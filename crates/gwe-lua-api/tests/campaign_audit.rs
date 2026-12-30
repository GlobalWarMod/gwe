//! Opt-in execution audit. Each target receives a new VM so a partial
//! initialization cannot make the next target appear to work.
use gwe_lua_api::{LuaApi, LuaApiConfig, XrayCompat};
use std::{io::Write, path::PathBuf, time::Instant};

#[test]
#[ignore = "executes local campaign scripts, requires GWE_ROOT and GWE_AUDIT_OUT"]
fn campaign_execution_matrix() {
    let root = PathBuf::from(std::env::var_os("GWE_ROOT").expect("GWE_ROOT"));
    let manifest = std::fs::read_to_string(root.join("gamedata/scripts/gwe_layout.txt")).unwrap();
    let mut output =
        std::fs::File::create_new(std::env::var_os("GWE_AUDIT_OUT").expect("GWE_AUDIT_OUT"))
            .unwrap();
    writeln!(
        output,
        "module\tloader\tcached_before\tresult\telapsed_us\tdiagnostic"
    )
    .unwrap();
    let selected = std::env::var("GWE_AUDIT_MODULES").ok();
    let mut counts = [0usize; 4];
    for line in manifest
        .lines()
        .map(|line| line.split('#').next().unwrap_or("").trim())
        .filter(|s| !s.is_empty())
    {
        let (kind, name) = line.split_once(char::is_whitespace).unwrap();
        let name = name.trim();
        assert!(name
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || b"_/-".contains(&c)));
        if name == "lua_help" || name.starts_with("gw_zone_tactics/") {
            continue;
        }
        if selected.as_ref().is_some_and(|s| !s.split(',').any(|n| n == name)) {
            continue;
        }
        let api = LuaApi::open(
            &root,
            LuaApiConfig::new()
                .with_level_name("factory")
                .with_xray_compat(
                    XrayCompat::enabled()
                        .with_preload(["utils", "db"])
                        .with_actor_id(0),
                ),
        )
        .unwrap();
        let before = api.script_namespace_loaded(name).unwrap();
        let start = Instant::now();
        let (loader, result) = if kind == "global" {
            ("global", api.load_global_script(name))
        } else if name.contains('/') {
            (
                "require",
                api.require_script(&format!("scripts.{}", name.replace('/', "."))),
            )
        } else {
            ("namespace", api.load_script_namespace(name))
        };
        let elapsed = start.elapsed().as_micros();
        let errors = api.script_errors().unwrap();
        let (state, reason) = if let Err(e) = result {
            counts[2] += 1;
            ("failed", e.to_string())
        } else if !errors.is_empty() {
            counts[1] += 1;
            ("dependency_error", errors.join(" | "))
        } else {
            counts[0] += 1;
            ("loaded", String::new())
        };
        counts[3] += 1;
        let diagnostic = reason
            .lines()
            .take(6)
            .collect::<Vec<_>>()
            .join(" | ")
            .replace('\t', " ");
        writeln!(
            output,
            "{name}\t{loader}\t{before}\t{state}\t{elapsed}\t{diagnostic}"
        )
        .unwrap();
    }
    println!(
        "loaded={} dependency_error={} failed={} attempted={}",
        counts[0], counts[1], counts[2], counts[3]
    );
    assert!(counts[3] > 0);
    if let Some(selected) = selected {
        assert_eq!(counts[3], selected.split(',').count(), "missing audit target");
    }
    assert_eq!(counts[1] + counts[2], 0, "see GWE_AUDIT_OUT for failed modules");
}

#[test]
#[ignore = "requires installed GlobalWar scripts under GWE_ROOT"]
fn real_axr_main_uses_one_registry() {
    let root = PathBuf::from(std::env::var_os("GWE_ROOT").unwrap());
    let api = LuaApi::open(
        &root,
        LuaApiConfig::new()
            .with_level_name("factory")
            .with_xray_compat(
                XrayCompat::enabled()
                    .with_preload(["utils", "db"])
                    .with_actor_id(0),
            ),
    )
    .unwrap();
    api.eval(
        r#"
        local v = vector()
        assert(rawequal(v, v:set(1,2,3)))
        local copy = vector():set(v)
        v:set(v)
        assert(copy.x == 1 and copy.y == 2 and copy.z == 3)
        assert(GetARGB(255,235,219,203) == 0xffebdbcb)
        seen = 0
        function listener(delta) seen = seen + delta end
        RegisterScriptCallback("actor_statistic_changed", listener)
    "#,
    )
    .unwrap();
    api.load_script_namespace("axr_main").unwrap();
    api.load_script_namespace("axr_main").unwrap();
    api.require_script("scripts.gw_ui.kit").unwrap();
    api.eval(
        r#"
        assert(type(require("scripts.gw_ui.kit")) == "table")
        assert(event_bus.schema("actor_statistic_changed") == "sI")
        assert(not event_bus.declare("actor_statistic_changed", "conflict"))
        assert(not axr_main.engine_event_supported("actor_on_weapon_zoom_in"))
        event_bus.subscribe("actor_statistic_changed",listener)
        SendScriptCallback("actor_statistic_changed", 2)
        assert(seen == 2)
        event_bus.unsubscribe("actor_statistic_changed",listener)
        SendScriptCallback("actor_statistic_changed", 3)
        assert(seen == 2)
        local marker = {}
        _gw_internal.event_bus_set_lua_adapter("custom_test", function(n) return marker, n end)
        event_bus.subscribe("custom_test", function(obj,n) if obj==marker then seen=seen+n end end)
        _gw_internal.event_bus_dispatch_native("custom_test", 5)
        assert(seen == 7)
    "#,
    )
    .unwrap();
    assert!(api.script_errors().unwrap().is_empty());
    for name in ["bind_stalker", "task_manager"] {
        api.load_script_namespace(name).unwrap();
    }
    api.eval(
        r#"
        local state = {}
        task_manager.save_state(state)
        assert(type(state.task_info) == "table" and next(state.task_info) == nil)
        task_manager.load_state(state)
        task_manager.load_state(state)
        local restored = {}
        task_manager.save_state(restored)
        assert(next(restored.task_info) == nil and next(restored.task_objects) == nil)
    "#,
    )
    .unwrap();
    assert!(api.script_errors().unwrap().is_empty());
}
