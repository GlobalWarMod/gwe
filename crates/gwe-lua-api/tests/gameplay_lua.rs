//! Gameplay Lua API tests: `gwe.items.*`, `gwe.inventory.*`, `gwe.actor.*`
//! and `gwe.events.*` (waves 15B/15C).

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use gwe_items::{ItemRegistry, Inventory};
use gwe_lua_api::{
    ActorState, EventValue, LuaApi, LuaApiConfig, SharedActor, SharedInventory, SharedItems,
};

const ROOT: &str = r"D:\Games\GlobalWarRust";
static SEQ: AtomicU64 = AtomicU64::new(0);

/// Minimal gamedata tree with the scripts dir (no localization needed).
fn temp_root(tag: &str) -> PathBuf {
    let id = SEQ.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!(
        "gwe-lua-gameplay-{tag}-{}-{id}",
        std::process::id()
    ));
    std::fs::create_dir_all(dir.join("gamedata").join("scripts")).expect("mkdir");
    dir
}

fn write_mod(root: &Path, name: &str, source: &str) {
    let dir = root.join("gamedata").join("scripts").join(name);
    std::fs::create_dir_all(&dir).expect("mkdir mod");
    std::fs::write(dir.join("main.lua"), source).expect("write mod");
}

fn open_with(
    root: &Path,
    items: SharedItems,
    inventory: SharedInventory,
    actor: SharedActor,
) -> LuaApi {
    LuaApi::open(
        root,
        LuaApiConfig::new()
            .with_items(items)
            .with_inventory(inventory.clone())
            .with_actor(actor),
    )
    .expect("open LuaApi")
}

fn eval_int(api: &LuaApi, source: &str) -> i64 {
    api.eval(source)
        .unwrap_or_else(|e| panic!("eval `{source}`: {e}"))
        .as_i64()
        .unwrap_or_else(|| panic!("eval `{source}` did not return an integer"))
}

fn eval_str(api: &LuaApi, source: &str) -> String {
    api.eval(source)
        .unwrap_or_else(|e| panic!("eval `{source}`: {e}"))
        .as_str()
        .unwrap_or_default()
        .to_owned()
}

#[test]
fn events_on_emit_off_and_handler_isolation() {
    let root = temp_root("events");
    write_mod(
        &root,
        "ev_mod",
        r#"
local mod = { got = {}, calls = 0, bad = 0 }
function mod.on_load()
    gwe.events.on("ping", function(payload)
        mod.calls = mod.calls + 1
        mod.got[#mod.got + 1] = tostring(payload.n) .. ":" .. tostring(payload.tag)
    end)
    -- A failing handler must not abort the dispatch.
    gwe.events.on("ping", function(payload)
        mod.bad = mod.bad + 1
        error("boom")
    end)
end
function mod.summary()
    return table.concat(mod.got, ",") .. "|calls=" .. tostring(mod.calls) .. "|bad=" .. tostring(mod.bad)
end
return mod
"#,
    );
    let api = open_with(
        &root,
        SharedItems::empty(),
        SharedInventory::empty(),
        SharedActor::default(),
    );
    api.load_module_vfs("ev_mod", "scripts/ev_mod/main.lua")
        .expect("load module");
    // Lua -> Lua dispatch through `gwe.events.emit`.
    let called = eval_int(
        &api,
        r#"gwe.events.emit("ping", { n = 7, tag = "lua" })"#,
    );
    assert_eq!(called, 2, "both handlers invoked");
    assert_eq!(
        eval_str(&api, "return ev_mod.summary()"),
        "7:lua|calls=1|bad=1"
    );
    // Rust -> Lua dispatch through `LuaApi::emit_named`.
    let called = api
        .emit_named(
            "ping",
            &[("n", EventValue::Num(42.0)), ("tag", EventValue::Str("rust".into()))],
        )
        .expect("emit_named");
    assert_eq!(called, 2);
    assert_eq!(
        eval_str(&api, "return ev_mod.summary()"),
        "7:lua,42:rust|calls=2|bad=2"
    );
    // Unknown event: zero handlers, no error.
    assert_eq!(api.emit_named("nobody", &[]).expect("emit"), 0);
    // Unsubscribe: `off` called outside any module does not touch a module's
    // subscriptions; the host drop hook (used on unload / reload) removes
    // exactly that module's handlers.
    assert_eq!(eval_int(&api, r#"return gwe.events.handlers("ping")"#), 2);
    assert_eq!(
        eval_int(&api, r#"if gwe.events.off("ping") then return 1 else return 0 end"#),
        0
    );
    assert_eq!(eval_int(&api, r#"return gwe.events.handlers("ping")"#), 2);
    assert_eq!(
        eval_int(&api, r#"return gwe.events._drop_module("ev_mod")"#),
        2
    );
    assert_eq!(eval_int(&api, r#"return gwe.events.handlers("ping")"#), 0);
    assert_eq!(
        eval_int(&api, r#"return gwe.events.emit("ping", { n = 1 })"#),
        0
    );
    // Bad arguments raise catchable Lua errors.
    assert_eq!(
        eval_int(&api, r#"local ok = pcall(gwe.events.on, 5, function() end) return ok and 1 or 0"#),
        0
    );
    assert_eq!(
        eval_int(&api, r#"local ok = pcall(gwe.events.emit, "x", 5) return ok and 1 or 0"#),
        0
    );
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn items_and_inventory_bindings_share_live_state() {
    if !Path::new(ROOT).join("gamedata/configs").is_dir() {
        eprintln!("skip: no test root {ROOT}");
        return;
    }
    let root = temp_root("inv");
    let registry = ItemRegistry::load(Path::new(ROOT));
    let items = SharedItems::new(registry);
    let inventory = SharedInventory::new(Inventory::new());
    let actor = SharedActor::new(
        ActorState {
            ammo: 8,
            max_ammo: 30,
            ..ActorState::default()
        },
        inventory.clone(),
    );
    let api = open_with(&root, items.clone(), inventory.clone(), actor.clone());
    api.eval(
        r#"
inv_events = 0
last_money = -1
gwe.events.on("money_changed", function(p) inv_events = inv_events + 1; last_money = p.money end)
"#,
    )
    .expect("eval");

    // gwe.items
    assert!(eval_int(&api, "return #gwe.items.list()") > 500);
    let kind = eval_str(&api, r#"return gwe.items.get("wpn_pm_bas").kind"#);
    assert_eq!(kind, "weapon");
    assert_eq!(eval_str(&api, r#"return gwe.items.get("bread").name"#), "st_bread");
    assert_eq!(
        eval_int(&api, r#"local ok = pcall(function() return gwe.items.get(5) end) return ok and 1 or 0"#),
        0
    );
    assert_eq!(
        eval_int(&api, r#"return gwe.items.get("__missing__") == nil and 1 or 0"#),
        1
    );

    // gwe.inventory add / count / weight / remove
    assert_eq!(
        eval_int(&api, r#"local ok = gwe.inventory.add("bread", 2) return ok and 1 or 0"#),
        1
    );
    assert_eq!(eval_int(&api, r#"return gwe.inventory.count("bread")"#), 2);
    let weight = api.eval("return gwe.inventory.weight()").expect("weight");
    let weight = weight.as_f64().unwrap_or(0.0);
    assert!((weight - 0.6).abs() < 1e-3, "2 x 0.3 kg = {weight}");
    // Rust sees the live state.
    assert_eq!(inventory.count("bread"), 2);
    assert_eq!(
        eval_int(&api, r#"return #gwe.inventory.list()"#),
        1
    );
    assert_eq!(
        eval_str(&api, r#"return gwe.inventory.list()[1].section"#),
        "bread"
    );
    // Error results are returned as `nil, err` (no Lua panic).
    let err = eval_str(
        &api,
        r#"local ok, e = gwe.inventory.add(5, 1) return tostring(ok) .. "|" .. tostring(e ~= nil)"#,
    );
    assert_eq!(err, "nil|true");
    let err = eval_str(
        &api,
        r#"local ok, e = gwe.inventory.add("bread", -1) return tostring(ok) .. "|" .. tostring(e ~= nil)"#,
    );
    assert_eq!(err, "nil|true");
    let err = eval_str(
        &api,
        r#"local ok, e = gwe.inventory.remove("bread", 99) return tostring(ok) .. "|" .. tostring(e ~= nil)"#,
    );
    assert_eq!(err, "nil|true");
    assert_eq!(
        eval_int(&api, r#"local ok = gwe.inventory.remove("bread", 1) return ok and 1 or 0"#),
        1
    );
    assert_eq!(inventory.count("bread"), 1);

    // Money changes dispatch `money_changed { money }`.
    assert_eq!(eval_int(&api, r#"return gwe.inventory.add_money(500)"#), 500);
    assert_eq!(eval_int(&api, "return inv_events"), 1);
    assert_eq!(eval_int(&api, "return last_money"), 500);
    assert_eq!(inventory.money(), 500);
    assert_eq!(inventory.add_money(250), 750);
    assert_eq!(eval_int(&api, r#"return gwe.inventory.money()"#), 750);
    assert_eq!(
        eval_int(&api, r#"local ok = gwe.inventory.spend_money(1000) return ok and 1 or 0"#),
        0,
        "insufficient funds"
    );
    assert_eq!(inventory.money(), 750);
    assert_eq!(
        eval_int(&api, r#"local ok = gwe.inventory.spend_money(250) return ok and 1 or 0"#),
        1
    );
    assert_eq!(inventory.money(), 500);
    // Two Lua wallet mutations succeeded (`add_money` + `spend_money`); the
    // direct Rust `inventory.add_money` does not enter Lua, so it emits no
    // `money_changed` (the host emits it itself when it changes the wallet).
    assert_eq!(eval_int(&api, "return inv_events"), 2);

    // gwe.actor.state() mirrors the shared actor + wallet.
    assert_eq!(eval_int(&api, r#"return gwe.actor.state().money"#), 500);
    assert_eq!(eval_int(&api, r#"return gwe.actor.state().ammo"#), 8);
    assert_eq!(eval_int(&api, r#"return gwe.actor.state().max_ammo"#), 30);
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn actor_damage_heal_stamina_ammo_and_events() {
    let root = temp_root("actor");
    let inventory = SharedInventory::empty();
    inventory.set_money(120);
    let actor = SharedActor::new(ActorState::default(), inventory.clone());
    let api = open_with(&root, SharedItems::empty(), inventory.clone(), actor.clone());
    api.eval(
        r#"
damaged = {}
money_events = {}
gwe.events.on("player_damaged", function(p)
    damaged[#damaged + 1] = string.format("%s|%s|%s", tostring(p.damage), tostring(p.hp), tostring(p.max_hp))
end)
gwe.events.on("money_changed", function(p) money_events[#money_events + 1] = p.money end)
"#,
    )
    .expect("eval");

    let hp = api.eval(r#"return gwe.actor.apply_damage(25).hp"#).expect("hp");
    assert!((hp.as_f64().unwrap_or(0.0) - 75.0).abs() < 1e-4, "{hp:?}");
    assert_eq!(
        eval_str(&api, "return table.concat(damaged, ';')"),
        "25|75|100"
    );
    // Rust-side damage is seen by Lua.
    let (dealt, hp, max_hp) = actor.apply_damage(15.0);
    assert!((dealt - 15.0).abs() < 1e-4);
    assert!((hp - 60.0).abs() < 1e-4 && (max_hp - 100.0).abs() < 1e-4);
    let hp = api
        .eval("return gwe.actor.heal(10)")
        .expect("heal")
        .as_f64()
        .unwrap_or(0.0);
    assert!((hp - 70.0).abs() < 1e-4, "{hp}");
    let hp = api
        .eval("return gwe.actor.set_hp(500)")
        .expect("set_hp")
        .as_f64()
        .unwrap_or(0.0);
    assert!((hp - 100.0).abs() < 1e-4, "clamped to max_hp: {hp}");
    let st = api
        .eval("return gwe.actor.set_stamina(42)")
        .expect("stamina")
        .as_f64()
        .unwrap_or(0.0);
    assert!((st - 42.0).abs() < 1e-4);
    assert_eq!(eval_int(&api, "return gwe.actor.set_ammo(7)"), 7);
    assert_eq!(eval_int(&api, "return gwe.actor.set_ammo(999)"), 30);
    assert_eq!(eval_int(&api, "return gwe.actor.reload_ammo()"), 30);
    assert_eq!(eval_int(&api, "return gwe.actor.state().stamina"), 42);

    // set_money goes through the shared wallet and emits money_changed.
    assert_eq!(eval_int(&api, "return gwe.actor.set_money(900)"), 900);
    assert_eq!(inventory.money(), 900);
    assert_eq!(eval_int(&api, "return #money_events"), 1);
    assert_eq!(eval_int(&api, "return money_events[1]"), 900);
    assert_eq!(eval_int(&api, "return gwe.actor.state().money"), 900);
    // Bad arguments raise catchable errors (never panic the host).
    assert_eq!(
        eval_int(&api, r#"local ok = pcall(gwe.actor.apply_damage, "x") return ok and 1 or 0"#),
        0
    );
    assert_eq!(
        eval_int(&api, r#"local ok = pcall(gwe.actor.set_ammo, -3) return ok and 1 or 0"#),
        0
    );
    assert_eq!(actor.snapshot().money, 900);
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn events_are_module_scoped_and_zero_damage_is_silent() {
    let root = temp_root("events-scope");
    let inventory = SharedInventory::empty();
    let actor = SharedActor::default();
    let api = open_with(&root, SharedItems::empty(), inventory.clone(), actor);

    // Two modules (A and B) subscribe to the same event via `__gwe_module`
    // (the host sets it while a module's chunk / hooks run).
    assert_eq!(
        eval_int(
            &api,
            r#"
            _G.calls = { a = 0, b = 0 }
            local function mk(tag) return function() calls[tag] = calls[tag] + 1 end end
            _G.__gwe_module = "mod_a"
            gwe.events.on("money_changed", mk("a"))
            _G.__gwe_module = "mod_b"
            gwe.events.on("money_changed", mk("b"))
            _G.__gwe_module = nil
            return gwe.events.handlers("money_changed")
            "#
        ),
        2
    );
    // Dropping module A (unload/reload hook) keeps module B's handler.
    assert_eq!(eval_int(&api, r#"return gwe.events._drop_module("mod_a")"#), 1);
    assert_eq!(eval_int(&api, r#"return gwe.events.handlers("money_changed")"#), 1);
    // `off(name)` without a handler drops only the calling module's own.
    assert_eq!(
        eval_int(
            &api,
            r#"
            _G.__gwe_module = "mod_c"
            gwe.events.on("money_changed", function() calls.c = (calls.c or 0) + 1 end)
            _G.__gwe_module = "mod_b"
            local off = gwe.events.off("money_changed")
            _G.__gwe_module = nil
            return (off and gwe.events.handlers("money_changed") == 1) and 1 or 0
            "#
        ),
        1
    );
    assert_eq!(eval_int(&api, r#"gwe.actor.set_money(50) return 1"#), 1);
    assert_eq!(
        eval_int(&api, r#"return (calls.b == 0 and calls.c == 1) and 1 or 0"#),
        1
    );
    // Zero / negative damage (or a hit while hp == 0) dispatches nothing.
    assert_eq!(
        eval_int(
            &api,
            r#"
            _G.pd = 0
            _G.__gwe_module = "mod_d"
            gwe.events.on("player_damaged", function() pd = pd + 1 end)
            _G.__gwe_module = nil
            gwe.actor.apply_damage(0)
            gwe.actor.apply_damage(-5)
            local silent = pd
            gwe.actor.apply_damage(10)
            return silent * 10 + pd
            "#
        ),
        1
    );
    let _ = std::fs::remove_dir_all(&root);
}
