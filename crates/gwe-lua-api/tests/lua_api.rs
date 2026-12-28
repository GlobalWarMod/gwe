//! Integration tests for `gwe-lua-api`: VFS module loading, event delivery,
//! commands back to Rust, hot reload with rollback, world snapshot helpers and
//! the `Entity`/`Vector` Lua surface.
//!
//! Every test builds its own temporary VFS root (`temp_dir()/gwe-lua-api-test-*`)
//! containing `gamedata/scripts/...` and removes it on drop.

use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering as AtomicOrdering};
use std::sync::Arc;

use gwe_lua_api::{
    DrainBudget, GweCommand, GweEvent, LuaApi, LuaApiConfig, LuaApiError, ScriptError, ScriptValue,
    Vector, WorldView,
};

static NEXT_DIR: AtomicU64 = AtomicU64::new(0);

/// Temporary VFS root with `gamedata/` and automatic cleanup.
struct TempVfs {
    root: PathBuf,
}

impl TempVfs {
    fn new(tag: &str) -> Self {
        let dir = std::env::temp_dir().join(format!(
            "gwe-lua-api-test-{}-{}-{}",
            std::process::id(),
            tag,
            NEXT_DIR.fetch_add(1, AtomicOrdering::Relaxed)
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("gamedata").join("scripts").join("test_mod")).unwrap();
        Self { root: dir }
    }

    /// Writes a Lua source into `gamedata/<virtual_path>`.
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

    fn open_with(&self, config: LuaApiConfig) -> LuaApi {
        LuaApi::open(&self.root, config).expect("open LuaApi")
    }
}

impl Drop for TempVfs {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

const SCRIPT_PATH: &str = "scripts/test_mod/main.lua";

const COUNTER_MOD_V1: &str = r#"
local mod = { version = 1, ticks = 0, unloaded = false }

function mod.on_load()
    gwe.on("sim_tick", function(ev)
        mod.ticks = mod.ticks + 1
        mod.last_tick = ev.int
    end)
end

function mod.on_unload()
    mod.unloaded = true
end

return mod
"#;

#[test]
fn base_helpers_work() {
    let vfs = TempVfs::new("base");
    let api = vfs.open();

    assert_eq!(api.eval("return gwe.version").unwrap().as_str(), Some("v0"));

    // Tick context set from Rust is visible to gwe.tick().
    assert_eq!(api.eval("return gwe.tick()").unwrap().as_i64(), Some(0));
    api.set_tick(42);
    assert_eq!(api.current_tick(), 42);
    assert_eq!(api.eval("return gwe.tick()").unwrap().as_i64(), Some(42));

    // gwe.time() is a non-negative number of seconds since open.
    let elapsed = api.eval("return gwe.time()").unwrap().as_f64().unwrap();
    assert!(elapsed >= 0.0 && elapsed.is_finite());
    assert!(api.elapsed_seconds() >= 0.0);

    // gwe.vector returns real Vector userdata with operators and methods.
    let length = api
        .eval("local v = gwe.vector(3, 4, 0); return v:length()")
        .unwrap()
        .as_f64()
        .unwrap();
    assert!((length - 5.0).abs() < 1e-4, "length={length}");
    let sum_len = api
        .eval("local a = gwe.vector(1, 0, 0); local b = gwe.vector(0, 1, 0); return (a + b):length()")
        .unwrap()
        .as_f64()
        .unwrap();
    assert!((sum_len - 2.0_f64.sqrt()).abs() < 1e-4, "sum_len={sum_len}");
    assert_eq!(
        api.eval("return gwe.vector():length()").unwrap().as_f64(),
        Some(0.0)
    );
    assert_eq!(
        api.eval("return gwe.vector(1).z").unwrap().as_f64(),
        Some(0.0)
    );

    // gwe.log returns nil and accepts several argument types.
    assert_eq!(
        api.eval("return gwe.log('hello from test', 42, 1.5, true)")
            .unwrap(),
        ScriptValue::Nil
    );

    // Unknown entity: gwe.entity gives a zero snapshot, entity_pos gives nil.
    assert_eq!(
        api.eval("return gwe.entity(77).id").unwrap().as_i64(),
        Some(77)
    );
    assert_eq!(
        api.eval("return gwe.entity(77).name").unwrap().as_str(),
        Some("")
    );
    assert_eq!(
        api.eval("return gwe.entity_pos(77)").unwrap(),
        ScriptValue::Nil
    );
}

#[test]
fn module_from_vfs_subscribes_and_receives_events() {
    let vfs = TempVfs::new("events");
    vfs.write_script(
        SCRIPT_PATH,
        r#"
local mod = { goals = 0, damage = 0.0, ticks = 0, goal = "", subject = 0 }

function mod.on_load()
    gwe.on("goal_reached", function(ev)
        mod.goals = mod.goals + 1
        mod.goal = ev.text
        mod.subject = ev.subject
    end)
    gwe.on("damage", function(ev)
        mod.damage = mod.damage + ev.number
    end)
    gwe.on("sim_tick", function(ev)
        mod.ticks = mod.ticks + 1
        mod.last_tick = ev.int
    end)
end

return mod
"#,
    );
    let api = vfs.open();
    api.load_module_vfs("test_mod", SCRIPT_PATH).unwrap();
    assert_eq!(api.module_names().unwrap(), vec!["test_mod".to_owned()]);
    assert_eq!(api.host().subscriber_count("sim_tick").unwrap(), 1);

    let sent = api
        .emit_batch([
            GweEvent::GoalReached {
                entity: 7,
                goal: "patrol".into(),
                pos: Vector::new(1.0, 2.0, 3.0),
            },
            GweEvent::Damage {
                entity: 7,
                amount: 12.5,
            },
            GweEvent::SimTick { tick: 1 },
            GweEvent::EntityMoved {
                entity: 8,
                pos: Vector::new(4.0, 0.0, 0.0),
            },
        ])
        .unwrap();
    assert_eq!(sent, 4);

    let stats = api.dispatch(DrainBudget::UNLIMITED).unwrap();
    assert_eq!(stats.events, 4);
    assert_eq!(stats.deliveries, 3, "three events have subscribers");
    assert_eq!(stats.skipped, 1, "entity_moved has no subscriber");
    assert_eq!(stats.failed, 0);

    let value = api.eval("return test_mod.goals").unwrap();
    assert_eq!(value.as_i64(), Some(1));
    assert_eq!(
        api.eval("return test_mod.goal").unwrap().as_str(),
        Some("patrol")
    );
    assert_eq!(
        api.eval("return test_mod.subject").unwrap().as_i64(),
        Some(7)
    );
    assert_eq!(
        api.eval("return test_mod.damage").unwrap().as_f64(),
        Some(12.5)
    );
    assert_eq!(
        api.eval("return test_mod.ticks").unwrap().as_i64(),
        Some(1)
    );
    // Calling a non-function through call() is a native error, not a panic.
    let error = api.call("test_mod.ticks", &[]).unwrap_err();
    assert!(matches!(error, LuaApiError::Script(ScriptError::Native(_))));
}

#[test]
fn dispatch_budget_limits_delivery_and_resumes() {
    let vfs = TempVfs::new("budget");
    vfs.write_script(SCRIPT_PATH, COUNTER_MOD_V1);
    let api = vfs.open();
    api.load_module_vfs("test_mod", SCRIPT_PATH).unwrap();
    api.emit_batch((0..5).map(|tick| GweEvent::SimTick { tick }))
        .unwrap();

    let first = api.dispatch(DrainBudget::UNLIMITED.with_max_events(2)).unwrap();
    assert_eq!(first.events, 2);
    assert_eq!(first.deliveries, 2);
    assert!(first.budget_exhausted);
    assert_eq!(api.eval("return test_mod.ticks").unwrap().as_i64(), Some(2));

    let second = api.dispatch(DrainBudget::UNLIMITED.with_max_events(10)).unwrap();
    assert_eq!(second.events, 3);
    assert_eq!(second.deliveries, 3);
    assert!(!second.budget_exhausted);
    assert_eq!(api.eval("return test_mod.ticks").unwrap().as_i64(), Some(5));
    assert_eq!(
        api.eval("return test_mod.last_tick").unwrap().as_i64(),
        Some(4)
    );
}

#[test]
fn commands_from_lua_reach_rust_with_values() {
    let vfs = TempVfs::new("commands");
    vfs.write_script(
        SCRIPT_PATH,
        r#"
local mod = {}

function mod.on_load()
    gwe.on("damage", function(ev)
        local e = gwe.entity(ev.subject)
        local target = Vector.new(ev.subject * 0.5, 0.0, -2.0)
        mod.queued = gwe.command("move_to", e, target.x, target.y, target.z, 1.25)
        gwe.command("set_goal", e, "retreat")
        gwe.command("log", "entity " .. ev.subject .. " damaged")
        gwe.command("set_timer", "heal", 1.5, true)
        gwe.command("move_to", ev.subject, gwe.vector(1, 2, 3))
        gwe.command("move_to", 9, { x = 4, y = 5, z = 6 })
    end)
end

return mod
"#,
    );
    let api = vfs.open();
    api.load_module_vfs("test_mod", SCRIPT_PATH).unwrap();

    api.emit_event(GweEvent::Damage {
        entity: 7,
        amount: 3.0,
    })
    .unwrap();
    let stats = api.dispatch(DrainBudget::UNLIMITED).unwrap();
    assert_eq!(stats.failed, 0);
    assert_eq!(stats.deliveries, 1);
    assert_eq!(api.eval("return test_mod.queued").unwrap().as_bool(), Some(true));

    let commands = api.take_commands();
    assert_eq!(
        commands,
        vec![
            GweCommand::MoveTo {
                entity: 7,
                pos: Vector::new(3.5, 0.0, -2.0),
                speed: Some(1.25),
            },
            GweCommand::SetGoal {
                entity: 7,
                goal: "retreat".to_owned(),
            },
            GweCommand::Log {
                msg: "entity 7 damaged".to_owned(),
            },
            GweCommand::SetTimer {
                name: "heal".to_owned(),
                delay: 1.5,
                repeat: true,
            },
            GweCommand::MoveTo {
                entity: 7,
                pos: Vector::new(1.0, 2.0, 3.0),
                speed: None,
            },
            GweCommand::MoveTo {
                entity: 9,
                pos: Vector::new(4.0, 5.0, 6.0),
                speed: None,
            },
        ]
    );
    assert!(api.take_commands().is_empty(), "queue is emptied on take");

    // Direct call from eval also queues and returns a boolean.
    assert_eq!(
        api.eval("return gwe.command('log', 'direct')").unwrap(),
        ScriptValue::Bool(true)
    );
    assert_eq!(
        api.take_commands(),
        vec![GweCommand::Log {
            msg: "direct".to_owned()
        }]
    );
}

#[test]
fn tick_returns_commands_and_sets_tick_context() {
    let vfs = TempVfs::new("tick");
    vfs.write_script(
        SCRIPT_PATH,
        r#"
local mod = { seen_tick = 0, moves = 0 }

function mod.on_load()
    gwe.on("sim_tick", function(ev)
        mod.seen_tick = gwe.tick()
        mod.moves = mod.moves + 1
        gwe.command("set_goal", 1, "idle")
    end)
end

return mod
"#,
    );
    let api = vfs.open();
    api.load_module_vfs("test_mod", SCRIPT_PATH).unwrap();
    // SimTick is emitted by the host; tick() sets the tick context and collects.
    api.emit_event(GweEvent::SimTick { tick: 5 }).unwrap();
    let report = api.tick(5, DrainBudget::UNLIMITED).unwrap();
    assert_eq!(report.tick, 5);
    assert_eq!(report.drain.events, 1);
    assert_eq!(report.drain.deliveries, 1);
    assert_eq!(report.drain.failed, 0);
    assert_eq!(
        report.commands,
        vec![GweCommand::SetGoal {
            entity: 1,
            goal: "idle".to_owned()
        }]
    );
    assert_eq!(
        api.eval("return test_mod.seen_tick").unwrap().as_i64(),
        Some(5)
    );
    assert_eq!(api.eval("return test_mod.moves").unwrap().as_i64(), Some(1));
    assert_eq!(api.current_tick(), 5);
}

#[test]
fn hot_reload_changes_behaviour_and_drops_old_subscriptions() {
    let vfs = TempVfs::new("reload");
    vfs.write_script(SCRIPT_PATH, COUNTER_MOD_V1);
    let api = vfs.open();
    api.load_module_vfs("test_mod", SCRIPT_PATH).unwrap();

    api.emit_event(GweEvent::SimTick { tick: 1 }).unwrap();
    assert_eq!(api.tick(1, DrainBudget::UNLIMITED).unwrap().commands.len(), 0);
    assert_eq!(api.eval("return test_mod.ticks").unwrap().as_i64(), Some(1));

    let v2 = COUNTER_MOD_V1
        .replace("mod.ticks + 1", "mod.ticks + 10")
        .replace("version = 1", "version = 2");
    vfs.write_script(SCRIPT_PATH, &v2);
    let report = api
        .reload_module_vfs("test_mod", SCRIPT_PATH)
        .expect("reload");
    assert!(report.reloaded);
    assert!(report.unloaded, "old version had on_unload");
    assert!(report.loaded, "new version has on_load");
    assert_eq!(report.module, "test_mod");
    assert_eq!(api.eval("return test_mod.version").unwrap().as_i64(), Some(2));
    assert_eq!(api.eval("return test_mod.ticks").unwrap().as_i64(), Some(0));
    assert_eq!(api.module_names().unwrap(), vec!["test_mod".to_owned()]);

    api.emit_batch([GweEvent::SimTick { tick: 2 }, GweEvent::SimTick { tick: 3 }])
        .unwrap();
    let stats = api.dispatch(DrainBudget::UNLIMITED).unwrap();
    assert_eq!(stats.failed, 0);
    assert_eq!(
        stats.deliveries, 2,
        "old subscription is gone, so each event is delivered once"
    );
    assert_eq!(
        api.eval("return test_mod.ticks").unwrap().as_i64(),
        Some(20),
        "new handler adds 10 per event"
    );
}

#[test]
fn reload_compile_error_keeps_old_module() {
    let vfs = TempVfs::new("rollback_compile");
    vfs.write_script(SCRIPT_PATH, COUNTER_MOD_V1);
    let api = vfs.open();
    api.load_module_vfs("test_mod", SCRIPT_PATH).unwrap();

    vfs.write_script(SCRIPT_PATH, "module broken = (");
    let error = api.reload_module_vfs("test_mod", SCRIPT_PATH).unwrap_err();
    assert!(
        matches!(error, LuaApiError::Script(ScriptError::Compile { .. })),
        "expected compile error, got {error:?}"
    );
    assert!(error.is_compile_error());
    assert_eq!(api.eval("return test_mod.version").unwrap().as_i64(), Some(1));

    // The old version still handles events.
    api.emit_event(GweEvent::SimTick { tick: 1 }).unwrap();
    let stats = api.dispatch(DrainBudget::UNLIMITED).unwrap();
    assert_eq!(stats.deliveries, 1);
    assert_eq!(stats.failed, 0);
    assert_eq!(api.eval("return test_mod.ticks").unwrap().as_i64(), Some(1));
    assert_eq!(api.module_names().unwrap(), vec!["test_mod".to_owned()]);
}

#[test]
fn reload_runtime_error_keeps_old_module_and_reports_traceback() {
    let vfs = TempVfs::new("rollback_runtime");
    vfs.write_script(SCRIPT_PATH, COUNTER_MOD_V1);
    let api = vfs.open();
    api.load_module_vfs("test_mod", SCRIPT_PATH).unwrap();

    vfs.write_script(SCRIPT_PATH, "local x = nil\nerror('boom on load')\n");
    let error = api.reload_module_vfs("test_mod", SCRIPT_PATH).unwrap_err();
    match &error {
        LuaApiError::Script(ScriptError::Runtime { message, .. }) => {
            assert!(message.contains("boom on load"), "message={message}");
        }
        other => panic!("expected runtime error, got {other:?}"),
    }
    assert!(error.is_runtime_error());
    assert_eq!(api.eval("return test_mod.version").unwrap().as_i64(), Some(1));

    api.emit_event(GweEvent::SimTick { tick: 1 }).unwrap();
    let stats = api.dispatch(DrainBudget::UNLIMITED).unwrap();
    assert_eq!(stats.deliveries, 1);
    assert_eq!(stats.failed, 0);
    assert_eq!(api.eval("return test_mod.ticks").unwrap().as_i64(), Some(1));
}

#[test]
fn missing_vfs_module_is_an_asset_error() {
    let vfs = TempVfs::new("missing");
    let api = vfs.open();
    let error = api
        .load_module_vfs("nope", "scripts/nope/main.lua")
        .unwrap_err();
    assert!(matches!(error, LuaApiError::Asset(_)), "{error:?}");
    assert!(api.module_names().unwrap().is_empty());
}

#[test]
fn unload_module_drops_subscriptions_and_global() {
    let vfs = TempVfs::new("unload");
    vfs.write_script(SCRIPT_PATH, COUNTER_MOD_V1);
    let api = vfs.open();
    api.load_module_vfs("test_mod", SCRIPT_PATH).unwrap();
    api.unload_module("test_mod").unwrap();
    assert!(api.module_names().unwrap().is_empty());
    assert_eq!(api.eval("return test_mod").unwrap(), ScriptValue::Nil);
    assert_eq!(api.host().subscriber_count("sim_tick").unwrap(), 0);

    api.emit_event(GweEvent::SimTick { tick: 1 }).unwrap();
    let stats = api.dispatch(DrainBudget::UNLIMITED).unwrap();
    assert_eq!(stats.deliveries, 0);
    assert_eq!(stats.skipped, 1);
}

#[test]
fn world_view_snapshot_and_entity_helpers() {
    let vfs = TempVfs::new("world");
    let api = vfs.open();

    let view = Arc::new(WorldView::new());
    view.set(5, "stalker", Vector::new(10.0, 0.0, 0.0));
    api.set_world_view(view.clone());

    assert_eq!(
        api.eval("return gwe.entity(5).name").unwrap().as_str(),
        Some("stalker")
    );
    assert_eq!(
        api.eval("return gwe.entity(5).id").unwrap().as_i64(),
        Some(5)
    );
    let distance = api
        .eval("local e = gwe.entity(5); return e.position:distance(gwe.vector(13, 4, 0))")
        .unwrap()
        .as_f64()
        .unwrap();
    assert!((distance - 5.0).abs() < 1e-4, "distance={distance}");
    assert_eq!(
        api.eval("return gwe.entity_pos(5).x").unwrap().as_f64(),
        Some(10.0)
    );
    assert_eq!(
        api.eval("return gwe.entity_pos(99)").unwrap(),
        ScriptValue::Nil
    );

    // Emitting EntityMoved updates the shared snapshot (default config).
    api.emit_event(GweEvent::EntityMoved {
        entity: 5,
        pos: Vector::new(1.0, 2.0, 3.0),
    })
    .unwrap();
    assert_eq!(api.world().position(5), Some(Vector::new(1.0, 2.0, 3.0)));
    assert_eq!(
        api.eval("return gwe.entity_pos(5).z").unwrap().as_f64(),
        Some(3.0)
    );

    // Direct host updates are picked up on the next call.
    view.set_name(5, "mercenary");
    view.set_position(5, Vector::new(-1.0, 0.0, 0.0));
    assert_eq!(
        api.eval("return gwe.entity(5).name").unwrap().as_str(),
        Some("mercenary")
    );
    assert_eq!(
        api.eval("return gwe.entity_pos(5).x").unwrap().as_f64(),
        Some(-1.0)
    );
}

#[test]
fn sync_world_view_can_be_disabled() {
    let vfs = TempVfs::new("nosync");
    let api = vfs.open_with(LuaApiConfig::new().with_sync_world_view_from_events(false));
    api.emit_event(GweEvent::EntityMoved {
        entity: 5,
        pos: Vector::new(1.0, 2.0, 3.0),
    })
    .unwrap();
    assert_eq!(api.world().position(5), None);
}

#[test]
fn failing_handler_is_counted_and_drain_continues() {
    let vfs = TempVfs::new("failing");
    vfs.write_script(
        SCRIPT_PATH,
        r#"
local mod = { ticks = 0 }

function mod.on_load()
    gwe.on("damage", function(ev)
        gwe.command("bogus_command", ev.subject)
    end)
    gwe.on("sim_tick", function(ev)
        mod.ticks = mod.ticks + 1
    end)
end

return mod
"#,
    );
    let api = vfs.open();
    api.load_module_vfs("test_mod", SCRIPT_PATH).unwrap();

    api.emit_batch([
        GweEvent::Damage {
            entity: 3,
            amount: 1.0,
        },
        GweEvent::SimTick { tick: 1 },
    ])
    .unwrap();
    let stats = api.dispatch(DrainBudget::UNLIMITED).unwrap();
    assert_eq!(stats.events, 2);
    assert_eq!(stats.failed, 1, "unknown command raised in the damage handler");
    assert_eq!(stats.deliveries, 1, "sim_tick handler still ran");
    assert_eq!(
        api.eval("return test_mod.ticks").unwrap().as_i64(),
        Some(1)
    );
    assert!(api.take_commands().is_empty());

    // Calling an unknown command directly returns a native binding error.
    let error = api.eval("return gwe.command('bogus')").unwrap_err();
    assert!(
        matches!(error, LuaApiError::Script(ScriptError::Native(_))),
        "{error:?}"
    );
}

#[test]
fn command_queue_capacity_drops_overflow() {
    let vfs = TempVfs::new("capacity");
    let api = vfs.open_with(LuaApiConfig::new().with_max_pending_commands(2));

    let results = api
        .eval(
            r#"
            return {
                gwe.command("log", "one"),
                gwe.command("log", "two"),
                gwe.command("log", "three"),
            }
            "#,
        )
        .unwrap();
    let table = results.as_table().unwrap().to_vec();
    let flags: Vec<bool> = table
        .iter()
        .map(|(_, v)| v.as_bool().unwrap_or(false))
        .collect();
    assert_eq!(flags, vec![true, true, false]);
    assert_eq!(api.commands_dropped(), 1);
    assert_eq!(
        api.take_commands(),
        vec![
            GweCommand::Log {
                msg: "one".to_owned()
            },
            GweCommand::Log {
                msg: "two".to_owned()
            },
        ]
    );
    assert_eq!(api.commands_dropped(), 1);
}

#[test]
fn mod_uses_classes_and_entity_vectors_end_to_end() {
    let vfs = TempVfs::new("classes");
    vfs.write_script(
        SCRIPT_PATH,
        r#"
local Patrol = class()

function Patrol:init(id)
    self.id = id
    self.entity = gwe.entity(id)
    self.moves = 0
end

function Patrol:step(ev)
    self.moves = self.moves + 1
    local here = gwe.entity_pos(ev.subject) or Vector.new(0.0, 0.0, 0.0)
    local target = here + Vector.new(4.0, 0.0, 0.0)
    local dist = (target - here):length()
    gwe.command("move_to", self.entity, target.x, target.y, target.z, dist)
end

local mod = {}
local patrols = {}

function mod.on_load()
    gwe.on("goal_reached", function(ev)
        local p = patrols[ev.subject]
        if not p then
            p = Patrol.new(ev.subject)
            patrols[ev.subject] = p
        end
        p:step(ev)
    end)
end

function mod.moves(id)
    return patrols[id] and patrols[id].moves or 0
end

return mod
"#,
    );
    let api = vfs.open();
    let view = api.world();
    view.set(4, "npc", Vector::new(2.0, 0.0, 0.0));
    api.load_module_vfs("test_mod", SCRIPT_PATH).unwrap();

    api.emit_event(GweEvent::GoalReached {
        entity: 4,
        goal: "patrol".into(),
        pos: Vector::new(2.0, 0.0, 0.0),
    })
    .unwrap();
    let report = api.tick(1, DrainBudget::UNLIMITED).unwrap();
    assert_eq!(report.drain.failed, 0);
    assert_eq!(
        report.commands,
        vec![GweCommand::MoveTo {
            entity: 4,
            pos: Vector::new(6.0, 0.0, 0.0),
            speed: Some(4.0),
        }]
    );
    assert_eq!(
        api.call("test_mod.moves", &[ScriptValue::Int(4)])
            .unwrap()
            .as_i64(),
        Some(1)
    );
}

#[test]
fn ui_natives_do_not_keep_the_vm_alive() {
    let vfs = TempVfs::new("vm-lifetime");
    for i in 0..100 {
        let api = vfs.open();
        let host = Arc::downgrade(api.host());
        match i % 4 {
            0 => assert!(api.load_module_vfs("missing", "scripts/missing.lua").is_err()),
            1 => assert!(api.host().load_module("bad", "return {on_load=function() error('init') end}").is_err()),
            2 => api.shutdown().unwrap(),
            _ => {}
        }
        drop(api);
        assert!(host.upgrade().is_none(), "leaked VM on iteration {i}");
    }
}

#[test]
fn registrations_commit_together_and_restore_order_after_errors() {
    let vfs = TempVfs::new("module-transaction");
    let api = vfs.open();
    api.host().load_module("first", r#"
        gwe.net.on_rpc("r", function() _G.trace = trace .. "a" end)
        return {}
    "#).unwrap();
    let source = r#"
        local marker = "b"
        local function register()
            _G.__gwe_module = "first"
            gwe.on("tick", function() end)
            gwe.events.on("ping", function()
                gwe.events.on("child", function() end)
                gwe.on("nested", function() end)
                _G.trace = trace .. marker
            end)
            gwe.net.on_rpc("r", function() _G.trace = trace .. marker end)
            assert(gwe.ai.register_selector("sel", function() return marker end))
            assert(gwe.dialogs.register_predicate("pred", function() return marker end))
            assert(gwe.dialogs.register_action("act", function() return marker end))
            gwe.save.on_save(function() return marker end)
            gwe.ui.on("screen", "node", "click", function() _G.trace = trace .. marker end)
            assert(gwe.command("set_timer", marker, 1, true))
            gwe.logic.switch_section(0, "walker@test")
            if _G.fail_load then error("load failed") end
        end
        return {on_load = register, on_unload = function()
            gwe.events.off("ping")
            gwe.net.off_rpc("r")
            if _G.fail_unload then error("unload failed") end
        end}
    "#;
    vfs.write_script(SCRIPT_PATH, source);
    api.eval("fail_load=true").unwrap();
    assert!(api.load_module_vfs("test_mod", SCRIPT_PATH).is_err());
    assert!(api.take_commands().is_empty());
    assert!(api.logic().take_commands().is_empty());
    assert_eq!(api.logic().selector_count(), 0);
    assert!(api.dialogs().actions().is_empty());
    api.eval(r#"
        assert(test_mod == nil)
        assert(gwe.net.rpc_handlers("r") == 1 and gwe.events.handlers("ping") == 0)
        assert(gwe.save._hook_count("save") == 0)
        fail_load = false
    "#).unwrap();
    api.load_module_vfs("test_mod", SCRIPT_PATH).unwrap();
    assert!(api.load_module_vfs("test_mod", SCRIPT_PATH).is_err());
    let mut commands = api.take_scoped_commands();
    assert_eq!(commands.len(), 1);
    let lease = commands.pop().unwrap().1.unwrap();
    let version = api.logic().version();
    let verify = |marker: &str| {
        assert_eq!(api.host().subscriber_count("tick").unwrap(), 1);
        assert_eq!(api.eval(r#"
            trace=""
            assert(gwe.net._dispatch("r", 1, {}) == 2)
            assert(gwe.events.emit("ping", {}) == 1)
            assert(gwe.ui._dispatch("screen", "node", "on_click"))
            assert(gwe.save._hook_count("save") == 1)
            return trace .. gwe.ai._selectors.sel() .. gwe.dialogs._predicates.pred()
                 .. gwe.dialogs._actions.act() .. gwe.save._save_hooks[1].fn()
        "#).unwrap(), ScriptValue::Str(format!("a{}", marker.repeat(7))));
    };
    verify("b");
    vfs.write_script(SCRIPT_PATH, "return {");
    assert!(api.reload_module_vfs("test_mod", SCRIPT_PATH).is_err());
    verify("b");
    vfs.write_script(SCRIPT_PATH, &source.replace("\"b\"", "\"c\""));
    for flags in ["fail_load=true", "fail_load=false; fail_unload=true"] {
        api.eval(flags).unwrap();
        assert!(api.reload_module_vfs("test_mod", SCRIPT_PATH).is_err());
        assert_eq!(version, api.logic().version());
        assert!(api.take_commands().is_empty());
        assert!(lease.upgrade().is_some());
        verify("b");
    }
    assert!(api.unload_module("test_mod").is_err());
    verify("b");
    api.eval("fail_unload=false").unwrap();
    api.reload_module_vfs("test_mod", SCRIPT_PATH).unwrap();
    assert!(lease.upgrade().is_none());
    assert_eq!(api.host().subscriber_count("nested").unwrap(), 0);
    assert_eq!(api.emit_named("child", &[]).unwrap(), 0);
    verify("c");
    api.unload_module("test_mod").unwrap();
    assert!(api.take_commands().is_empty());
    assert_eq!(api.host().subscriber_count("nested").unwrap(), 0);
    assert_eq!(api.emit_named("child", &[]).unwrap(), 0);
    api.eval(r#"
        assert(gwe.net.rpc_handlers("r") == 1)
        assert(gwe.events.handlers("ping") == 0)
        assert(gwe.save._hook_count("save") == 0)
        assert(not gwe.ui._dispatch("screen", "node", "on_click"))
    "#).unwrap();
}
