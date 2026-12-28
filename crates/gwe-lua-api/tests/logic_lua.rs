//! Integration tests for the scheme/selector Lua layer (`gwe.logic.*`,
//! `gwe.ai.*`, wave 18A) over a real VM (`LuaApi`).

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use gwe_lua_api::{
    AgentLogicView, EventValue, LogicCommand, LogicSnapshot, LuaApi, LuaApiConfig,
};

static SEQ: AtomicU64 = AtomicU64::new(0);

fn temp_root(tag: &str) -> PathBuf {
    let id = SEQ.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!(
        "gwe-lua-logic-{tag}-{}-{id}",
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

fn sample_snapshot() -> LogicSnapshot {
    LogicSnapshot {
        tick: 42,
        switches: 7,
        arrivals: 11,
        evaluated: 300,
        agents: vec![
            AgentLogicView {
                id: 0,
                scheme: "walker",
                section: 0,
                switches: 2,
            },
            AgentLogicView {
                id: 1,
                scheme: "camper",
                section: 2,
                switches: 5,
            },
        ],
        sections: vec![
            "walker@default".to_owned(),
            "walker@patrol".to_owned(),
            "camper@guard".to_owned(),
        ],
    }
}

#[test]
fn logic_reads_published_snapshot_and_stats() {
    let root = temp_root("snapshot");
    let api = LuaApi::open(&root, LuaApiConfig::new()).expect("open LuaApi");

    // Empty snapshot: get_logic returns nil, list is empty.
    assert_eq!(eval_int(&api, "return gwe.logic.list() == nil and 0 or #gwe.logic.list()"), 0);
    assert_eq!(eval_int(&api, "if gwe.logic.get_logic(0) == nil then return 1 else return 0 end"), 1);
    let stats = api.eval("local s = gwe.logic.stats() return s.agents * 1000 + s.switches").unwrap();
    assert_eq!(stats.as_i64(), Some(0));

    api.logic().publish(sample_snapshot());

    assert_eq!(
        eval_str(&api, "local l = gwe.logic.get_logic(1) return l.scheme"),
        "camper"
    );
    assert_eq!(
        eval_int(&api, "local l = gwe.logic.get_logic(1) return l.section * 10 + l.switches"),
        25
    );
    assert_eq!(
        eval_int(&api, "if gwe.logic.get_logic(99) == nil then return 1 else return 0 end"),
        1
    );
    assert_eq!(eval_int(&api, "return #gwe.logic.list()"), 2);
    assert_eq!(
        eval_str(&api, "return gwe.logic.list()[1].scheme"),
        "walker"
    );
    assert_eq!(
        eval_int(
            &api,
            "local s = gwe.logic.stats() return s.tick + s.arrivals + s.evaluated + s.agents"
        ),
        42 + 11 + 300 + 2
    );
    assert_eq!(eval_str(&api, "return gwe.logic.stats().sections[3]"), "camper@guard");
    assert_eq!(eval_int(&api, "return gwe.logic.stats().selectors"), 0);
    assert_eq!(eval_int(&api, "return gwe.logic.stats().rules"), 0);

    // Non-integer ids return nil instead of raising.
    assert_eq!(eval_int(&api, "if gwe.logic.get_logic(1.5) == nil then return 1 else return 0 end"), 1);
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn logic_commands_are_queued_for_the_host() {
    let root = temp_root("commands");
    let api = LuaApi::open(&root, LuaApiConfig::new()).expect("open LuaApi");

    assert_eq!(
        eval_int(&api, r#"if gwe.logic.set_scheme(3, "camper") then return 1 else return 0 end"#),
        1
    );
    assert_eq!(
        eval_int(&api, r#"if gwe.logic.set_scheme(4, "sleeper", "sleeper@wounded") then return 1 else return 0 end"#),
        1
    );
    assert_eq!(
        eval_int(&api, r#"if gwe.logic.switch_section(5, "camper@guard") then return 1 else return 0 end"#),
        1
    );
    let commands = api.logic().take_commands();
    assert_eq!(
        commands,
        vec![
            LogicCommand::SetScheme {
                entity: 3,
                scheme: "camper".to_owned(),
                section: String::new(),
            },
            LogicCommand::SetScheme {
                entity: 4,
                scheme: "sleeper".to_owned(),
                section: "sleeper@wounded".to_owned(),
            },
            LogicCommand::SwitchSection {
                entity: 5,
                section: "camper@guard".to_owned(),
            },
        ]
    );
    assert!(api.logic().take_commands().is_empty(), "queue drained");

    // Bad arguments raise catchable Lua errors and queue nothing.
    assert_eq!(
        eval_int(&api, r#"local ok = pcall(gwe.logic.set_scheme, 1, nil) return ok and 1 or 0"#),
        0
    );
    assert_eq!(
        eval_int(&api, r#"local ok = pcall(gwe.logic.switch_section, 1, "") return ok and 1 or 0"#),
        0
    );
    assert_eq!(
        eval_int(&api, r#"local ok = pcall(gwe.logic.set_scheme, "bad", "walker") return ok and 1 or 0"#),
        0
    );
    assert!(api.logic().take_commands().is_empty());
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn register_selector_invokes_predicate_and_binds_rules() {
    let root = temp_root("selectors");
    write_mod(
        &root,
        "logic_mod",
        r#"
local mod = { count = 0 }
function mod.on_load()
    mod.registered = gwe.ai.register_selector("low_health", function(input)
        mod.count = mod.count + 1
        return (input.hp_pct or 100) < 40
    end)
    mod.bound = gwe.ai.bind_selector("walker@default", "low_health", "sleeper@wounded")
    -- An erroring selector must evaluate to false (never abort the host call).
    gwe.ai.register_selector("broken", function() error("boom") end)
    gwe.ai.bind_selector("walker@patrol", "broken", "sleeper@wounded")
end
function mod.calls()
    return mod.count
end
return mod
"#,
    );
    let api = LuaApi::open(&root, LuaApiConfig::new()).expect("open LuaApi");
    api.load_module_vfs("logic_mod", "scripts/logic_mod/main.lua")
        .expect("load module");

    assert_eq!(api.logic().selectors(), vec!["low_health".to_owned(), "broken".to_owned()]);
    let rules = api.logic().rules();
    assert_eq!(rules.len(), 2);
    assert_eq!(rules[0].from_section, "walker@default");
    assert_eq!(rules[0].selector, "low_health");
    assert_eq!(rules[0].to_section, "sleeper@wounded");
    assert!(api.logic().version() > 0);
    assert_eq!(
        eval_int(&api, "return logic_mod.registered and 1 or 0"),
        1
    );
    assert_eq!(eval_int(&api, "return logic_mod.bound and 1 or 0"), 1);

    // Host-side invocation with a payload table.
    let low = api
        .call(
            "gwe.ai._invoke_selector",
            &[
                gwe_lua_api::ScriptValue::Str("low_health".to_owned()),
                gwe_lua_api::ScriptValue::Table(vec![
                    (
                        gwe_lua_api::ScriptValue::Str("hp_pct".to_owned()),
                        gwe_lua_api::ScriptValue::Number(25.0),
                    ),
                    (
                        gwe_lua_api::ScriptValue::Str("tick".to_owned()),
                        gwe_lua_api::ScriptValue::Number(9.0),
                    ),
                ]),
            ],
        )
        .expect("invoke selector");
    assert_eq!(low.as_bool(), Some(true), "hp 25 < 40 -> true");
    assert_eq!(eval_int(&api, "return logic_mod.calls()"), 1);

    let high = api
        .call(
            "gwe.ai._invoke_selector",
            &[
                gwe_lua_api::ScriptValue::Str("low_health".to_owned()),
                gwe_lua_api::ScriptValue::Table(vec![(
                    gwe_lua_api::ScriptValue::Str("hp_pct".to_owned()),
                    gwe_lua_api::ScriptValue::Number(80.0),
                )]),
            ],
        )
        .expect("invoke selector");
    assert_eq!(high.as_bool(), Some(false));

    // Failing selector and unknown name both evaluate to false.
    for name in ["broken", "nope"] {
        let result = api
            .call(
                "gwe.ai._invoke_selector",
                &[
                    gwe_lua_api::ScriptValue::Str(name.to_owned()),
                    gwe_lua_api::ScriptValue::Table(Vec::new()),
                ],
            )
            .expect("invoke selector");
        assert_eq!(result.as_bool(), Some(false), "selector `{name}`");
    }

    // Invalid registrations raise catchable errors / return false.
    assert_eq!(
        eval_int(&api, r#"local ok = pcall(gwe.ai.register_selector, "", function() end) return ok and 1 or 0"#),
        0
    );
    assert_eq!(
        eval_int(&api, r#"local ok = pcall(gwe.ai.register_selector, "x", 5) return ok and 1 or 0"#),
        0
    );
    assert_eq!(
        eval_int(&api, r#"local ok = pcall(gwe.ai.bind_selector, "", "low_health", "a@b") return ok and 1 or 0"#),
        0
    );
    // Binding a rule to an unknown selector returns false (no error).
    assert_eq!(
        eval_int(&api, r#"if gwe.ai.bind_selector("walker@default", "missing", "sleeper@wounded") then return 1 else return 0 end"#),
        0
    );
    // Bindings to sections without a `@` part also fail.
    assert_eq!(
        eval_int(&api, r#"if gwe.ai.bind_selector("walker@default", "low_health", "sleeper") then return 1 else return 0 end"#),
        0
    );
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn scheme_switched_event_reaches_lua_handlers() {
    let root = temp_root("event");
    write_mod(
        &root,
        "event_mod",
        r#"
local mod = { switches = 0, last = "" }
function mod.on_load()
    gwe.events.on("scheme_switched", function(payload)
        mod.switches = mod.switches + 1
        mod.last = tostring(payload.scheme) .. "@" .. tostring(payload.section) .. ":" .. tostring(payload.entity)
    end)
end
function mod.summary()
    return tostring(mod.switches) .. "|" .. mod.last
end
return mod
"#,
    );
    let api = LuaApi::open(&root, LuaApiConfig::new()).expect("open LuaApi");
    api.load_module_vfs("event_mod", "scripts/event_mod/main.lua")
        .expect("load module");

    let called = api
        .emit_named(
            "scheme_switched",
            &[
                ("entity", EventValue::Num(5.0)),
                ("scheme", EventValue::Str("camper".into())),
                ("section", EventValue::Str("camper@guard".into())),
            ],
        )
        .expect("emit_named");
    assert_eq!(called, 1);
    assert_eq!(eval_str(&api, "return event_mod.summary()"), "1|camper@camper@guard:5");

    let called = api
        .emit_named(
            "scheme_switched",
            &[
                ("entity", EventValue::Num(6.0)),
                ("scheme", EventValue::Str("walker".into())),
                ("section", EventValue::Str("walker@patrol".into())),
            ],
        )
        .expect("emit_named");
    assert_eq!(called, 1);
    assert_eq!(eval_int(&api, "return event_mod.switches"), 2);
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn unloading_a_module_drops_its_selectors_and_rules() {
    let root = temp_root("drop");
    write_mod(
        &root,
        "drop_mod",
        r#"
local mod = {}
function mod.on_load()
    gwe.ai.register_selector("drop_sel", function(input) return true end)
    gwe.ai.bind_selector("walker@default", "drop_sel", "sleeper@wounded")
end
return mod
"#,
    );
    let api = LuaApi::open(&root, LuaApiConfig::new()).expect("open LuaApi");
    api.load_module_vfs("drop_mod", "scripts/drop_mod/main.lua")
        .expect("load module");
    assert_eq!(api.logic().selectors(), vec!["drop_sel".to_owned()]);
    assert_eq!(api.logic().rules().len(), 1);
    let version = api.logic().version();
    api.unload_module("drop_mod").expect("unload module");
    assert!(
        api.logic().selectors().is_empty(),
        "the module's selector must be dropped with it: {:?}",
        api.logic().selectors()
    );
    assert!(
        api.logic().rules().is_empty(),
        "the module's rule must be dropped with it: {:?}",
        api.logic().rules()
    );
    assert!(api.logic().version() > version);
    assert_eq!(
        eval_int(&api, "return next(gwe.ai._selectors) == nil and 1 or 0"),
        1,
        "the Lua-side selector table must be cleaned up too"
    );
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn reloading_a_module_replaces_its_selectors_and_rules() {
    let root = temp_root("logic_reload");
    let source = |tag: &str| {
        format!(
            r#"
local mod = {{}}
function mod.on_load()
    gwe.ai.register_selector("sel_{tag}", function(input) return true end)
    gwe.ai.bind_selector("walker@default", "sel_{tag}", "sleeper@wounded")
end
return mod
"#
        )
    };
    write_mod(&root, "reload_mod", &source("v1"));
    let api = LuaApi::open(&root, LuaApiConfig::new()).expect("open LuaApi");
    api.load_module_vfs("reload_mod", "scripts/reload_mod/main.lua")
        .expect("load module");
    assert_eq!(api.logic().selectors(), vec!["sel_v1".to_owned()]);
    assert_eq!(api.logic().rules().len(), 1);

    write_mod(&root, "reload_mod", &source("v2"));
    api.reload_module_vfs("reload_mod", "scripts/reload_mod/main.lua")
        .expect("reload module");
    assert_eq!(
        api.logic().selectors(),
        vec!["sel_v2".to_owned()],
        "reload must keep the new selector and drop the old one"
    );
    assert_eq!(api.logic().rules().len(), 1);
    assert_eq!(api.logic().rules()[0].selector, "sel_v2");
    assert_eq!(
        eval_int(&api, r#"return gwe.ai._selectors["sel_v2"] ~= nil and 1 or 0"#),
        1
    );
    assert_eq!(
        eval_int(&api, r#"return gwe.ai._selectors["sel_v1"] == nil and 1 or 0"#),
        1
    );
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn registration_reserves_live_command_capacity_and_rollback_releases_it() {
    let root = temp_root("registration-capacity");
    let api = LuaApi::open(&root, LuaApiConfig::new()).unwrap();
    let command = LogicCommand::SwitchSection { entity: 0, section: "walker@a".to_owned() };
    for _ in 0..4095 {
        assert!(api.logic().push_command(command.clone()));
    }
    let failure = api.host().load_module("failed", r#"
        return { on_load = function()
            assert(gwe.logic.set_scheme(1, "walker"))
            error("reject")
        end }
    "#).unwrap_err();
    assert!(failure.to_string().contains("reject"), "{failure}");
    api.host().load_module("last", r#"
        return { on_load = function()
            assert(gwe.logic.set_scheme(2, "walker"))
            assert(not gwe.logic.switch_section(3, "walker@b"))
        end }
    "#).unwrap();
    api.host().load_module("full", r#"
        return { on_load = function() assert(not gwe.logic.set_scheme(4, "walker")) end }
    "#).unwrap();
    let commands = api.logic().take_commands();
    assert_eq!(commands.len(), 4096);
    assert!(matches!(commands.last(), Some(LogicCommand::SetScheme { entity: 2, .. })));
    assert!(api.logic().push_command(command));
    let _ = std::fs::remove_dir_all(&root);
}
