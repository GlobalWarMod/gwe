//! Integration tests for the `gwe-script-lua` adapter, driven only through the
//! `gwe-script` contract (`ScriptEngine` / `ScriptHost`).

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use gwe_script::{
    DrainBudget, EventBatch, NativeFn, SandboxLevel, ScriptEngine, ScriptError, ScriptHost,
    ScriptResult, ScriptValue, VmConfig, VmLimits,
};
use gwe_script_lua::{LuaEngine, Vector, VectorObject};

fn native<F>(function: F) -> NativeFn
where
    F: Fn(&[ScriptValue]) -> ScriptResult<ScriptValue> + Send + Sync + 'static,
{
    Arc::new(function)
}

fn vm(name: &str) -> Arc<dyn ScriptHost> {
    LuaEngine::new()
        .spawn_vm(VmConfig::new(name))
        .expect("spawn vm")
}

#[test]
fn runtime_is_luajit_and_capabilities_report_it() {
    let engine = LuaEngine::new();
    let capabilities = engine.capabilities();
    let host = vm("caps");
    let jit_version = host
        .eval("return (rawget(_G, 'jit') and jit.version) or _VERSION")
        .unwrap();
    let reported = jit_version.as_str().expect("version string").to_owned();
    println!(
        "runtime: {} | backend={} jit={}",
        reported, capabilities.backend, capabilities.jit
    );
    assert!(
        reported.starts_with("LuaJIT 2.1"),
        "expected LuaJIT 2.1, got {reported}"
    );
    assert_eq!(capabilities.version, reported);
    assert!(capabilities.jit);
    assert!(capabilities.parallel_vms);
    assert!(capabilities.hot_reload);
    assert!(capabilities.event_batches);
    assert!(capabilities.userdata);
    assert!(capabilities.sandbox);
    assert!(capabilities.instruction_limit);
    assert!(capabilities.time_limit);
}

#[test]
fn eval_and_value_conversion() {
    let host = vm("eval");
    assert_eq!(host.eval("return 1 + 1").unwrap().as_i64(), Some(2));
    assert_eq!(host.eval("return 0.5 * 3").unwrap(), ScriptValue::Number(1.5));
    assert_eq!(host.eval("return 'hi'").unwrap(), ScriptValue::Str("hi".into()));
    assert_eq!(host.eval("return true").unwrap(), ScriptValue::Bool(true));
    assert_eq!(host.eval("return nil").unwrap(), ScriptValue::Nil);
    assert_eq!(host.eval("local x = 5").unwrap(), ScriptValue::Nil);

    let table = host.eval("return {a = 7, b = 'x'}").unwrap();
    assert_eq!(table.table_get("a").and_then(ScriptValue::as_i64), Some(7));
    assert_eq!(table.table_get("b").and_then(ScriptValue::as_str), Some("x"));

    host.eval("counter = 10").unwrap();
    host.eval("function bump(n) counter = counter + n return counter end")
        .unwrap();
    let value = host.call("bump", &[ScriptValue::Int(5)]).unwrap();
    assert_eq!(value.as_i64(), Some(15));
}

#[test]
fn native_functions_host_and_lua_interop() {
    let host = vm("native");
    let logged: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let sink = logged.clone();
    host.register_fn(
        "log",
        native(move |args| {
            let message = args
                .first()
                .and_then(ScriptValue::as_str)
                .unwrap_or("<non-string>");
            sink.lock().unwrap().push(message.to_owned());
            Ok(ScriptValue::Nil)
        }),
    )
    .unwrap();
    host.register_fn(
        "native_add",
        native(|args| {
            let a = args.first().and_then(ScriptValue::as_f64).unwrap_or(0.0);
            let b = args.get(1).and_then(ScriptValue::as_f64).unwrap_or(0.0);
            Ok(ScriptValue::Number(a + b))
        }),
    )
    .unwrap();
    host.register_fn(
        "fail_native",
        native(|_| Err(ScriptError::native("native failure"))),
    )
    .unwrap();
    // Native returning a host object (generic bridge, not a concrete userdata).
    struct Counter(Mutex<i64>);
    impl gwe_script::ScriptObject for Counter {
        fn type_name(&self) -> &str {
            "Counter"
        }
        fn get_field(&self, name: &str) -> Option<ScriptValue> {
            (name == "value").then(|| ScriptValue::Int(*self.0.lock().unwrap()))
        }
        fn call_method(&self, name: &str, args: &[ScriptValue]) -> ScriptResult<ScriptValue> {
            match name {
                "add" => {
                    let delta = args.first().and_then(ScriptValue::as_i64).unwrap_or(0);
                    let mut value = self.0.lock().unwrap();
                    *value += delta;
                    Ok(ScriptValue::Int(*value))
                }
                other => Err(ScriptError::native(format!("no method {other}"))),
            }
        }
    }
    host.register_fn(
        "make_counter",
        native(|_| Ok(ScriptValue::Object(Arc::new(Counter(Mutex::new(0)))))),
    )
    .unwrap();
    host.register_fn(
        "vector_new",
        native(|args| {
            let x = args.first().and_then(ScriptValue::as_f64).unwrap_or(0.0) as f32;
            let y = args.get(1).and_then(ScriptValue::as_f64).unwrap_or(0.0) as f32;
            let z = args.get(2).and_then(ScriptValue::as_f64).unwrap_or(0.0) as f32;
            Ok(ScriptValue::Object(Arc::new(VectorObject(Vector::new(x, y, z)))))
        }),
    )
    .unwrap();

    let sum = host
        .call(
            "native_add",
            &[ScriptValue::Number(2.0), ScriptValue::Number(3.5)],
        )
        .unwrap();
    assert_eq!(sum.as_f64(), Some(5.5));

    // Lua calls Rust, Rust value comes back, Lua -> Rust -> Lua round trips.
    host.eval("function add_via_native(a, b) return native_add(a, b) end")
        .unwrap();
    assert_eq!(
        host.call("add_via_native", &[4.into(), 6.into()])
            .unwrap()
            .as_i64(),
        Some(10)
    );

    host.eval("log('hello from lua'); log('second');")
        .unwrap();
    assert_eq!(*logged.lock().unwrap(), vec!["hello from lua", "second"]);

    // Host object bridge: fields and methods via generic userdata.
    let counter_result = host
        .eval("local c = make_counter(); c:add(5); c:add(2); return c.value * 10 + c:add(1)")
        .unwrap();
    assert_eq!(counter_result.as_i64(), Some(78));

    // Native returning VectorObject crosses into Lua as userdata with fields.
    let vsq = host
        .eval("local v = vector_new(3, 4, 0); return v.x * 100 + v:length()")
        .unwrap();
    assert_eq!(vsq.as_i64(), Some(305));

    // Native errors surface with their message.
    let error = host.eval("return fail_native()").unwrap_err();
    let text = error.to_string();
    assert!(text.contains("native failure"), "unexpected: {text}");
}

#[test]
fn userdata_vector_and_entity() {
    let host = vm("userdata");
    let metrics = host
        .eval(
            r#"
            local a = Vector.new(3, 4, 0)
            local b = vector(1, 2, 3)
            local c = a + b
            local n = a:normalize()
            local dot = a:dot(b)
            local scale = b * 2
            return {
                len = a:length(),
                nx = n.x,
                ny = n.y,
                cx = c.x,
                cy = c.y,
                cz = c.z,
                dot = dot,
                scale_x = scale.x,
                eq = (Vector.new(1, 2, 3) == b) and 1 or 0,
                tostr = tostring(a),
            }
            "#,
        )
        .unwrap();
    assert_eq!(metrics.table_get("len").and_then(ScriptValue::as_f64), Some(5.0));
    assert!((metrics.table_get("nx").and_then(ScriptValue::as_f64).unwrap() - 0.6).abs() < 1e-5);
    assert!((metrics.table_get("ny").and_then(ScriptValue::as_f64).unwrap() - 0.8).abs() < 1e-5);
    assert_eq!(metrics.table_get("cx").and_then(ScriptValue::as_i64), Some(4));
    assert_eq!(metrics.table_get("cz").and_then(ScriptValue::as_i64), Some(3));
    assert_eq!(metrics.table_get("dot").and_then(ScriptValue::as_i64), Some(11));
    assert_eq!(metrics.table_get("scale_x").and_then(ScriptValue::as_i64), Some(2));
    assert_eq!(metrics.table_get("eq").and_then(ScriptValue::as_i64), Some(1));
    assert_eq!(
        metrics.table_get("tostr").and_then(ScriptValue::as_str),
        Some("Vector(3, 4, 0)")
    );

    // Vector field writes mutate the userdata in place.
    let mutated = host
        .eval("local v = Vector.new(0, 0, 0); v.x = 2; v.z = 9; return v.x + v.z")
        .unwrap();
    assert_eq!(mutated.as_i64(), Some(11));

    // Entity userdata: fields, methods and shared state with Rust.
    let entity = gwe_script_lua::Entity::new(77, "stalker", Vector::new(0.0, 0.0, 0.0));
    let shared = entity.clone();
    host.register_fn(
        "teleport_home",
        native(move |args| {
            // Touch the Lua-provided entity through the generic object bridge.
            let object = args
                .first()
                .and_then(ScriptValue::as_object)
                .ok_or_else(|| ScriptError::native("expected entity"))?;
            assert_eq!(object.type_name(), "Entity");
            object.call_method(
                "set_position",
                &[ScriptValue::Object(Arc::new(VectorObject(Vector::new(1.0, 2.0, 3.0))))],
            )?;
            // And mutate the captured handle directly.
            shared.translate(Vector::new(0.0, 0.0, 10.0));
            Ok(ScriptValue::Nil)
        }),
    )
    .unwrap();

    let result = host
        .eval(
            r#"
            local e = Entity.new(42, "npc", 1, 2, 3)
            local id = e.id
            local name = e.name
            local px = e.position.x
            e.name = "merc"
            e.position = Vector.new(5, 5, 5)
            local moved = e:translate(1, 0, 0)
            local dist = e:distance_to(Entity.new(43, "other", 7, 5, 5))
            local before = e:get_position().x
            return {
                id = id, name = name, px = px,
                new_name = e.name,
                moved_x = moved.x,
                dist = dist,
                before = before,
                tostr = tostring(e),
            }
            "#,
        )
        .unwrap();
    assert_eq!(result.table_get("id").and_then(ScriptValue::as_i64), Some(42));
    assert_eq!(result.table_get("name").and_then(ScriptValue::as_str), Some("npc"));
    assert_eq!(result.table_get("px").and_then(ScriptValue::as_i64), Some(1));
    assert_eq!(
        result.table_get("new_name").and_then(ScriptValue::as_str),
        Some("merc")
    );
    assert_eq!(result.table_get("moved_x").and_then(ScriptValue::as_i64), Some(6));
    assert_eq!(result.table_get("dist").and_then(ScriptValue::as_i64), Some(1));
    assert!(result
        .table_get("tostr")
        .and_then(ScriptValue::as_str)
        .unwrap()
        .starts_with("Entity#42"));

    // Entity passed from Lua into a native function shares state with the captured handle.
    let sleep = host
        .eval("local e = Entity.new(9, 'holder', 0, 0, 0); teleport_home(e); return e.position.x * 100 + e.position.y * 10 + e.position.z")
        .unwrap();
    assert_eq!(sleep.as_i64(), Some(123));
    assert_eq!(entity.id(), 77);
    assert_eq!(entity.position(), Vector::new(0.0, 0.0, 10.0));
}

#[test]
fn lua_side_classes_with_inheritance() {
    let host = vm("classes");
    let result = host
        .eval(
            r#"
            Animal = class()
            function Animal:init(name) self.name = name end
            function Animal:speak() return self.name .. " makes a sound" end

            Dog = class(Animal)
            function Dog:init(name, breed)
                Animal.init(self, name)
                self.breed = breed
            end
            function Dog:speak() return Animal.speak(self) .. " (woof)" end
            function Dog:describe() return self.breed .. ": " .. self:speak() end

            local dog = Dog.new("Rex", "shepherd")
            local cat = Animal.new("Tom")
            return {
                dog = dog:describe(),
                cat = cat:speak(),
                is_dog = (getmetatable(dog) == Dog) and 1 or 0,
                inherits = (Dog.super == Animal) and 1 or 0,
            }
            "#,
        )
        .unwrap();
    assert_eq!(
        result.table_get("dog").and_then(ScriptValue::as_str),
        Some("shepherd: Rex makes a sound (woof)")
    );
    assert_eq!(
        result.table_get("cat").and_then(ScriptValue::as_str),
        Some("Tom makes a sound")
    );
    assert_eq!(result.table_get("is_dog").and_then(ScriptValue::as_i64), Some(1));
    assert_eq!(result.table_get("inherits").and_then(ScriptValue::as_i64), Some(1));

    // A Lua class wrapping a userdata: methods call into Entity.
    let wrapped = host
        .eval(
            r#"
            Unit = class()
            function Unit:init(entity) self.entity = entity end
            function Unit:move(dx) self.entity:translate(dx, 0, 0); return self end
            function Unit:pos() return self.entity.position end

            local u = Unit.new(Entity.new(5, "unit", 0, 0, 0))
            u:move(3):move(4)
            return u:pos().x
            "#,
        )
        .unwrap();
    assert_eq!(wrapped.as_i64(), Some(7));
}
#[test]
fn events_are_delivered_in_batches() {
    let host = vm("events");
    host.eval(
        r#"
        received = {}
        total = 0
        function on_damage(ev)
            total = total + ev.number
            received[#received + 1] = ev
        end
        function on_spawn(ev)
            total = total + ev.int
        end
        on("damage", on_damage)
        on("spawn", on_spawn)
        "#,
    )
    .unwrap();
    assert_eq!(host.subscriber_count("damage").unwrap(), 1);
    assert_eq!(host.subscriber_count("spawn").unwrap(), 1);
    assert_eq!(host.subscriber_count("unknown").unwrap(), 0);

    let mut batch = EventBatch::with_capacity(3);
    batch.push("damage", 10, 1, 2.5, "hit");
    batch.push("spawn", 11, 4, 0.0, "");
    batch.push("damage", 10, 2, 3.5, "crit");
    host.emit(batch).unwrap();

    // Events are queued, not delivered until drain on the VM thread.
    assert_eq!(host.eval("return total").unwrap().as_i64(), Some(0));
    let stats = host.drain_events(DrainBudget::UNLIMITED).unwrap();
    assert_eq!(stats.events, 3);
    assert_eq!(stats.deliveries, 3);
    assert_eq!(stats.skipped, 0);
    assert_eq!(stats.failed, 0);
    assert!(!stats.budget_exhausted);

    assert_eq!(host.eval("return total").unwrap().as_f64(), Some(10.0));
    let fields = host
        .eval(
            r#"
            local ev = received[1]
            return { name = ev.name, subject = ev.subject, int = ev.int, number = ev.number, text = ev.text }
            "#,
        )
        .unwrap();
    assert_eq!(fields.table_get("name").and_then(ScriptValue::as_str), Some("damage"));
    assert_eq!(fields.table_get("subject").and_then(ScriptValue::as_i64), Some(10));
    assert_eq!(fields.table_get("int").and_then(ScriptValue::as_i64), Some(1));
    assert_eq!(fields.table_get("number").and_then(ScriptValue::as_f64), Some(2.5));
    assert_eq!(fields.table_get("text").and_then(ScriptValue::as_str), Some("hit"));

    // Unsubscribed event names are counted as skipped.
    let mut batch = EventBatch::new();
    batch.push("nobody_listens", 1, 0, 0.0, "");
    host.emit(batch).unwrap();
    let stats = host.drain_events(DrainBudget::UNLIMITED).unwrap();
    assert_eq!(stats.events, 1);
    assert_eq!(stats.skipped, 1);
    assert_eq!(stats.deliveries, 0);

    // `off` removes handlers.
    host.eval("off('spawn')").unwrap();
    assert_eq!(host.subscriber_count("spawn").unwrap(), 0);

    // Rust can subscribe a Lua function by path too.
    host.eval("function external_handler(ev) total = total + 100 end")
        .unwrap();
    host.subscribe("external", "external_handler").unwrap();
    assert_eq!(host.subscriber_count("external").unwrap(), 1);
    let mut batch = EventBatch::new();
    batch.push("external", 0, 0, 0.0, "");
    host.emit(batch).unwrap();
    host.drain_events(DrainBudget::UNLIMITED).unwrap();
    assert_eq!(host.eval("return total").unwrap().as_f64(), Some(110.0));
}

#[test]
fn event_drain_respects_budget_and_resumes() {
    let host = vm("budget");
    host.eval(
        r#"
        seen = {}
        function on_tick(ev) seen[#seen + 1] = ev.subject end
        on("tick", on_tick)
        "#,
    )
    .unwrap();
    let mut batch = EventBatch::with_capacity(10);
    for i in 0..10u64 {
        batch.push("tick", i, 0, 0.0, "");
    }
    host.emit(batch).unwrap();

    let first = host
        .drain_events(DrainBudget::UNLIMITED.with_max_events(4))
        .unwrap();
    assert_eq!(first.events, 4);
    assert!(first.budget_exhausted);
    assert_eq!(host.eval("return #seen").unwrap().as_i64(), Some(4));

    let rest = host.drain_events(DrainBudget::UNLIMITED).unwrap();
    assert_eq!(rest.events, 6);
    assert!(!rest.budget_exhausted);
    assert_eq!(
        host.eval("return table.concat(seen, ',')").unwrap().as_str(),
        Some("0,1,2,3,4,5,6,7,8,9")
    );
}

#[test]
fn failing_event_handler_does_not_abort_drain() {
    let host = vm("handler-error");
    host.eval(
        r#"
        count = 0
        function bad(ev) count = count + 1; if ev.int == 2 then error("handler exploded") end end
        on("ping", bad)
        "#,
    )
    .unwrap();
    let mut batch = EventBatch::new();
    for i in 1..=4 {
        batch.push("ping", 0, i, 0.0, "");
    }
    host.emit(batch).unwrap();
    let stats = host.drain_events(DrainBudget::UNLIMITED).unwrap();
    assert_eq!(stats.events, 4);
    assert_eq!(stats.deliveries, 3);
    assert_eq!(stats.failed, 1);
    assert_eq!(host.eval("return count").unwrap().as_i64(), Some(4));
}

#[test]
fn errors_carry_kind_and_traceback() {
    let host = vm("errors");

    let compile = host.eval("return 1 +").unwrap_err();
    assert!(matches!(compile, ScriptError::Compile { .. }), "got {compile:?}");

    let runtime = host
        .eval(
            r#"
            local function level2() error("deep failure") end
            local function level1() level2() end
            level1()
            "#,
        )
        .unwrap_err();
    match &runtime {
        ScriptError::Runtime { message, traceback } => {
            assert!(message.contains("deep failure"), "message: {message}");
            let traceback = traceback.as_ref().expect("traceback must be captured");
            assert!(traceback.contains("stack traceback:"), "traceback: {traceback}");
            assert!(traceback.contains("level2"), "traceback: {traceback}");
            assert!(traceback.contains("level1"), "traceback: {traceback}");
        }
        other => panic!("expected runtime error, got {other:?}"),
    }
    assert!(runtime.to_string().contains("deep failure"));

    let missing = host.call("no_such_function", &[]).unwrap_err();
    assert!(matches!(missing, ScriptError::NotFound(_)), "got {missing:?}");

    // The VM stays usable after errors.
    assert_eq!(host.eval("return 2 * 21").unwrap().as_i64(), Some(42));

    host.shutdown().unwrap();
    let closed = host.eval("return 1").unwrap_err();
    assert!(matches!(closed, ScriptError::Closed(_)), "got {closed:?}");
    assert!(host.shutdown().is_err());
}

#[test]
fn hot_reload_module_with_hooks_and_rollback() {
    let host = vm("reload");
    let v1 = r#"
        local M = {}
        _G.events = _G.events or {}
        function M.on_load()
            _G.events[#_G.events + 1] = "load:v1"
            on("greet", M.greet)
        end
        function M.on_unload()
            _G.events[#_G.events + 1] = "unload:v1"
        end
        function M.greet(ev)
            local reply = "hi " .. ev.text
            _G.replies = _G.replies or {}
            _G.replies[#_G.replies + 1] = reply
            return reply
        end
        function M.version() return 1 end
        return M
    "#;
    host.load_module("greeter", v1).unwrap();
    assert_eq!(host.module_names().unwrap(), vec!["greeter".to_owned()]);
    assert_eq!(host.call("greeter.version", &[]).unwrap().as_i64(), Some(1));
    assert_eq!(host.subscriber_count("greet").unwrap(), 1);
    // Loading the same module twice is rejected.
    assert!(host.load_module("greeter", v1).is_err());

    host.eval("replies = {}").unwrap();
    let mut batch = EventBatch::new();
    batch.push("greet", 0, 0, 0.0, "bob");
    host.emit(batch).unwrap();
    host.drain_events(DrainBudget::UNLIMITED).unwrap();
    assert_eq!(
        host.eval("return replies[1]").unwrap().as_str(),
        Some("hi bob")
    );

    // Reload to v2: hooks run, old subscriptions are dropped, new ones active.
    let v2 = v1
        .replace("version() return 1", "version() return 2")
        .replace("hi ", "hello ")
        .replace("v1", "v2");
    let report = host.reload_module("greeter", &v2).unwrap();
    assert!(report.reloaded);
    assert!(report.unloaded);
    assert!(report.loaded);
    assert_eq!(host.call("greeter.version", &[]).unwrap().as_i64(), Some(2));
    assert_eq!(host.subscriber_count("greet").unwrap(), 1);
    host.emit({
        let mut b = EventBatch::new();
        b.push("greet", 0, 0, 0.0, "ann");
        b
    })
    .unwrap();
    host.drain_events(DrainBudget::UNLIMITED).unwrap();
    assert_eq!(
        host.eval("return replies[2]").unwrap().as_str(),
        Some("hello ann")
    );
    assert_eq!(
        host.eval("return table.concat(events, ',')").unwrap().as_str(),
        Some("load:v1,load:v2,unload:v1")
    );

    // Syntax error on reload: error is reported and v2 stays active.
    let broken = "local M = {} function M.version() return 3 end return (";
    let error = host.reload_module("greeter", broken).unwrap_err();
    assert!(matches!(error, ScriptError::Compile { .. }), "got {error:?}");
    assert_eq!(host.call("greeter.version", &[]).unwrap().as_i64(), Some(2));
    assert_eq!(host.subscriber_count("greet").unwrap(), 1);
    host.emit({
        let mut b = EventBatch::new();
        b.push("greet", 0, 0, 0.0, "zoe");
        b
    })
    .unwrap();
    host.drain_events(DrainBudget::UNLIMITED).unwrap();
    assert_eq!(
        host.eval("return replies[3]").unwrap().as_str(),
        Some("hello zoe")
    );

    // Runtime error inside on_load: also rolls back.
    let failing_load = r#"
        local M = {}
        function M.on_load() error("cannot init v3") end
        function M.version() return 3 end
        return M
    "#;
    let error = host.reload_module("greeter", failing_load).unwrap_err();
    match error {
        ScriptError::Runtime { message, .. } => assert!(message.contains("cannot init v3")),
        other => panic!("expected runtime error, got {other:?}"),
    }
    assert_eq!(host.call("greeter.version", &[]).unwrap().as_i64(), Some(2));
    assert_eq!(host.subscriber_count("greet").unwrap(), 1);

    // Unload removes the module and its subscriptions.
    host.unload_module("greeter").unwrap();
    assert!(host.module_names().unwrap().is_empty());
    assert_eq!(host.subscriber_count("greet").unwrap(), 0);
    assert_eq!(host.eval("return greeter == nil").unwrap(), ScriptValue::Bool(true));
    assert!(matches!(
        host.unload_module("greeter").unwrap_err(),
        ScriptError::NotFound(_)
    ));
    assert_eq!(
        host.eval("return table.concat(events, ',')").unwrap().as_str(),
        Some("load:v1,load:v2,unload:v1,unload:v2")
    );
}

#[test]
fn module_files_load_and_reload_from_disk() {
    let dir = std::env::temp_dir().join(format!("gwe-script-lua-test-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("hud.lua");
    let v1 = r#"
        local M = {}
        function M.on_load() loaded_flag = true end
        function M.was_loaded() return loaded_flag end
        function M.label() return "v1" end
        return M
    "#;
    std::fs::write(&path, v1).unwrap();

    let host = vm("files");
    let name = host.load_module_file(&path).unwrap();
    assert_eq!(name, "hud");
    assert_eq!(host.call("hud.label", &[]).unwrap().as_str(), Some("v1"));
    assert_eq!(host.call("hud.was_loaded", &[]).unwrap(), ScriptValue::Bool(true));

    std::fs::write(&path, v1.replace("\"v1\"", "\"v2\"")).unwrap();
    let report = host.reload_module_file(&path).unwrap();
    assert!(report.reloaded && report.loaded);
    assert_eq!(host.call("hud.label", &[]).unwrap().as_str(), Some("v2"));

    // Missing file / bad module names produce errors, not panics.
    assert!(host.load_module_file(&dir.join("absent.lua")).is_err());
    assert!(host.load_module("not-an-identifier", "return {}").is_err());
    assert!(host.load_module("bad_return", "return 5").is_err());
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn sandbox_levels_restrict_the_environment() {
    let engine = LuaEngine::new();

    let trusted = engine
        .spawn_vm(VmConfig::new("trusted").with_sandbox(SandboxLevel::Trusted))
        .unwrap();
    assert_eq!(trusted.eval("return io ~= nil").unwrap(), ScriptValue::Bool(true));
    assert_eq!(
        trusted.eval("return os.execute ~= nil and package ~= nil").unwrap(),
        ScriptValue::Bool(true)
    );
    assert_eq!(trusted.eval("return debug == nil and ffi == nil").unwrap(), ScriptValue::Bool(true));

    let standard = engine
        .spawn_vm(VmConfig::new("standard").with_sandbox(SandboxLevel::Standard))
        .unwrap();
    assert_eq!(standard.eval("return io == nil").unwrap(), ScriptValue::Bool(true));
    assert_eq!(standard.eval("return package == nil").unwrap(), ScriptValue::Bool(true));
    assert_eq!(
        standard.eval("return dofile == nil and loadfile == nil").unwrap(),
        ScriptValue::Bool(true)
    );
    assert_eq!(
        standard.eval("return os ~= nil and os.execute == nil and os.remove == nil").unwrap(),
        ScriptValue::Bool(true)
    );
    assert_eq!(standard.eval("return os.time ~= nil").unwrap(), ScriptValue::Bool(true));
    assert_eq!(standard.eval("return ffi == nil").unwrap(), ScriptValue::Bool(true));
    assert_eq!(standard.eval("return string.upper('a')").unwrap().as_str(), Some("A"));

    let strict = engine
        .spawn_vm(VmConfig::new("strict").with_sandbox(SandboxLevel::Strict))
        .unwrap();
    assert_eq!(
        strict.eval("return os == nil and io == nil and debug == nil").unwrap(),
        ScriptValue::Bool(true)
    );
    assert_eq!(strict.eval("return math.floor(2.5)").unwrap().as_i64(), Some(2));
    assert_eq!(strict.eval("return bit.band(7, 3)").unwrap().as_i64(), Some(3));
    assert_eq!(
        strict.eval("return type(class)").unwrap().as_str(),
        Some("function")
    );
}

#[test]
fn per_call_budgets_stop_runaway_scripts() {
    let engine = LuaEngine::new();

    let host = engine
        .spawn_vm(
            VmConfig::new("limits")
                .with_limits(VmLimits::UNLIMITED.with_max_instructions(100_000)),
        )
        .unwrap();
    let error = host.eval("while true do end").unwrap_err();
    assert!(
        matches!(&error, ScriptError::BudgetExceeded(_)),
        "expected budget error, got {error:?}"
    );
    assert_eq!(host.eval("return 1 + 1").unwrap().as_i64(), Some(2));

    // A call that stays within budget succeeds.
    let value = host
        .eval("local s = 0 for i = 1, 100 do s = s + i end return s")
        .unwrap();
    assert_eq!(value.as_i64(), Some(5050));

    // Time budget.
    let timed = engine
        .spawn_vm(
            VmConfig::new("time-limits")
                .with_limits(VmLimits::UNLIMITED.with_max_time(Duration::from_millis(20))),
        )
        .unwrap();
    let start = std::time::Instant::now();
    let error = timed.eval("while true do end").unwrap_err();
    assert!(matches!(error, ScriptError::BudgetExceeded(_)), "got {error:?}");
    assert!(start.elapsed() < Duration::from_secs(5));
    assert_eq!(timed.eval("return 'alive'").unwrap().as_str(), Some("alive"));
}

#[test]
fn shutdown_cancels_running_lua_and_joins_the_worker() {
    let host = LuaEngine::new()
        .spawn_vm(VmConfig::new("cancel").with_limits(
            VmLimits::UNLIMITED.with_max_time(Duration::from_secs(8)),
        ))
        .unwrap();
    assert!(!host.capabilities().jit);
    let (started, wait) = std::sync::mpsc::channel();
    host.register_fn("started", native(move |_| {
        started.send(()).unwrap();
        Ok(ScriptValue::Nil)
    })).unwrap();
    let running = host.clone();
    let call = std::thread::spawn(move || running.eval("started(); while true do end"));
    wait.recv_timeout(Duration::from_secs(3)).unwrap();
    let begin = std::time::Instant::now();
    host.shutdown().unwrap();
    assert!(begin.elapsed() < Duration::from_secs(4));
    assert!(call.join().unwrap().is_err());
    assert!(host.eval("return true").is_err());
}

#[test]
fn late_native_result_cannot_start_another_host_mutation() {
    let host = LuaEngine::new()
        .spawn_vm(VmConfig::new("late-native").with_limits(
            VmLimits::UNLIMITED.with_max_time(Duration::from_millis(25)),
        ))
        .unwrap();
    let writes = Arc::new(AtomicUsize::new(0));
    let observed = writes.clone();
    host.register_fn("slow", native(|_| {
        std::thread::sleep(Duration::from_millis(60));
        Ok(ScriptValue::Nil)
    })).unwrap();
    host.register_fn("write", native(move |_| {
        observed.fetch_add(1, Ordering::SeqCst);
        Ok(ScriptValue::Nil)
    })).unwrap();
    let error = host.eval("pcall(slow); pcall(write)").unwrap_err();
    assert!(matches!(error, ScriptError::BudgetExceeded(_)));
    assert_eq!(writes.load(Ordering::SeqCst), 0);
    host.eval("write()").unwrap();
    assert_eq!(writes.load(Ordering::SeqCst), 1);
    host.shutdown().unwrap();
}

#[test]
fn parallel_vms_run_on_independent_threads() {
    let engine = LuaEngine::new();
    let ids: Vec<_> = (0..6)
        .map(|i| engine.spawn_vm(VmConfig::new(format!("vm{i}"))).unwrap().id())
        .collect();
    let mut sorted = ids.clone();
    sorted.sort();
    sorted.dedup();
    assert_eq!(sorted.len(), ids.len(), "VM ids must be unique");

    let caller_thread = format!("{:?}", std::thread::current().id());
    let handles: Vec<_> = (0..6)
        .map(|i| {
            let host = engine.spawn_vm(VmConfig::new(format!("par{i}"))).unwrap();
            std::thread::spawn(move || {
                host.register_fn(
                    "whoami",
                    native(|_| {
                        Ok(ScriptValue::Str(format!(
                            "{:?}",
                            std::thread::current().id()
                        )))
                    }),
                )
                .unwrap();
                let who = host.eval("return whoami()").unwrap();
                host.eval("value = 0").unwrap();
                for _ in 0..500 {
                    host.eval("value = value + 1").unwrap();
                }
                let value = host.eval("return value").unwrap();
                (who.as_str().unwrap().to_owned(), value.as_i64().unwrap(), i)
            })
        })
        .collect();
    let mut results = Vec::new();
    for handle in handles {
        results.push(handle.join().unwrap());
    }
    for (who, value, i) in &results {
        assert_eq!(*value, 500, "vm {i} state must be independent");
        assert_ne!(who, &caller_thread, "Lua must run on its own thread");
    }
    let mut distinct: Vec<&String> = results.iter().map(|(who, _, _)| who).collect();
    distinct.sort();
    distinct.dedup();
    assert_eq!(distinct.len(), results.len(), "every VM has its own thread");
}

#[test]
fn shutdown_is_idempotent_and_drop_joins_thread() {
    let host = vm("shutdown");
    let host2: Arc<dyn ScriptHost> = vm("drop");
    assert_eq!(host2.eval("return 1").unwrap().as_i64(), Some(1));
    drop(host2);

    let alive = Arc::new(AtomicUsize::new(0));
    let counter = alive.clone();
    host.register_fn(
        "bump_counter",
        native(move |_| {
            counter.fetch_add(1, Ordering::Relaxed);
            Ok(ScriptValue::Nil)
        }),
    )
    .unwrap();
    host.eval("bump_counter()").unwrap();
    assert_eq!(alive.load(Ordering::Relaxed), 1);
    host.shutdown().unwrap();
    assert!(host.eval("return 1").is_err());
    assert!(host.drain_events(DrainBudget::UNLIMITED).is_err());
}

fn tick_batch(subjects: &[u64]) -> EventBatch {
    let mut batch = EventBatch::with_capacity(subjects.len());
    for &subject in subjects {
        batch.push("tick", subject, 0, 0.0, "");
    }
    batch
}

fn tick_host(name: &str) -> Arc<dyn ScriptHost> {
    let host = vm(name);
    host.eval(
        r#"
        seen = {}
        function on_tick(ev) seen[#seen + 1] = ev.subject end
        on("tick", on_tick)
        "#,
    )
    .unwrap();
    host
}

fn seen_subjects(host: &Arc<dyn ScriptHost>) -> String {
    host.eval("return table.concat(seen, ',')")
        .unwrap()
        .as_str()
        .unwrap_or("")
        .to_owned()
}

#[test]
fn event_drain_quota_zero_and_time_limit_deliver_nothing() {
    let host = tick_host("drain-zero");

    // An empty queue is never "exhausted", even with a zero budget.
    let empty = host
        .drain_events(DrainBudget::UNLIMITED.with_max_events(0))
        .unwrap();
    assert_eq!(empty.events, 0);
    assert_eq!(empty.batches, 0);
    assert!(!empty.budget_exhausted);
    let empty_time = host
        .drain_events(DrainBudget::UNLIMITED.with_max_time(Duration::ZERO))
        .unwrap();
    assert_eq!(empty_time.events, 0);
    assert!(!empty_time.budget_exhausted);

    // Empty batches are accepted as no-ops: no events, no batches counted.
    host.emit(EventBatch::new()).unwrap();
    let after_empty = host.drain_events(DrainBudget::UNLIMITED).unwrap();
    assert_eq!(after_empty.events, 0);
    assert_eq!(after_empty.batches, 0);
    assert!(!after_empty.budget_exhausted);

    host.emit(tick_batch(&[1, 2, 3])).unwrap();

    // Quota 0 delivers nothing and keeps every event queued.
    let zero = host
        .drain_events(DrainBudget::UNLIMITED.with_max_events(0))
        .unwrap();
    assert_eq!(zero.events, 0);
    assert_eq!(zero.deliveries, 0);
    assert_eq!(zero.batches, 0);
    assert!(zero.budget_exhausted);
    assert_eq!(host.eval("return #seen").unwrap().as_i64(), Some(0));

    // An expired time budget also delivers nothing and keeps the rest.
    let timed = host
        .drain_events(DrainBudget::UNLIMITED.with_max_time(Duration::ZERO))
        .unwrap();
    assert_eq!(timed.events, 0);
    assert!(timed.budget_exhausted);
    assert_eq!(host.eval("return #seen").unwrap().as_i64(), Some(0));

    let all = host.drain_events(DrainBudget::UNLIMITED).unwrap();
    assert_eq!(all.events, 3);
    assert_eq!(all.batches, 1);
    assert!(!all.budget_exhausted);
    assert_eq!(seen_subjects(&host), "1,2,3");
}

#[test]
fn event_drain_resumes_two_prefetched_batches_in_order() {
    let host = tick_host("drain-prefetched");
    host.emit(tick_batch(&[1, 2])).unwrap();
    host.emit(tick_batch(&[3, 4])).unwrap();

    let mut expected = vec![
        (1, 0, true), // A of [A, B]
        (0, 0, true), // B finishes the batch, [C, D] remains
        (1, 0, true), // C of [C, D]
        (0, 0, false), // D finishes everything
    ];
    let mut calls = Vec::new();
    for _ in 0..4 {
        let stats = host
            .drain_events(DrainBudget::UNLIMITED.with_max_events(1))
            .unwrap();
        assert_eq!(stats.events, 1, "one event per call");
        assert_eq!(stats.deliveries, 1);
        calls.push((stats.batches, stats.failed, stats.budget_exhausted));
    }
    let calls_drained: Vec<_> = calls.drain(..).collect();
    assert_eq!(calls_drained, expected.drain(..).collect::<Vec<_>>());

    let done = host.drain_events(DrainBudget::UNLIMITED).unwrap();
    assert_eq!(done.events, 0);
    assert!(!done.budget_exhausted);
    assert_eq!(seen_subjects(&host), "1,2,3,4");
    assert_eq!(host.eval("return #seen").unwrap().as_i64(), Some(4));
}

#[test]
fn event_drain_quota_preserves_order_like_unlimited() {
    for quota in [1usize, 2, 3, 5] {
        let limited = tick_host(&format!("drain-quota-{quota}"));
        let unlimited = tick_host(&format!("drain-unlimited-{quota}"));
        for host in [&limited, &unlimited] {
            host.emit(tick_batch(&[1, 2, 3])).unwrap();
            host.emit(tick_batch(&[4, 5, 6, 7])).unwrap();
        }

        let base = unlimited.drain_events(DrainBudget::UNLIMITED).unwrap();
        assert_eq!(base.events, 7);
        assert!(!base.budget_exhausted);

        let mut total = 0u64;
        let mut calls = 0;
        loop {
            let stats = limited
                .drain_events(DrainBudget::UNLIMITED.with_max_events(quota))
                .unwrap();
            calls += 1;
            assert!(calls <= 10, "quota {quota} did not finish");
            assert!(stats.events <= quota as u64, "quota {quota} exceeded");
            total += stats.events;
            if !stats.budget_exhausted {
                break;
            }
            assert!(stats.events > 0, "quota {quota} made no progress");
        }
        assert_eq!(total, base.events);
        assert_eq!(seen_subjects(&limited), seen_subjects(&unlimited));
        assert_eq!(seen_subjects(&limited), "1,2,3,4,5,6,7");
    }
}

#[test]
fn event_drain_exact_boundary_is_not_exhausted() {
    let host = tick_host("drain-boundary");
    host.emit(tick_batch(&[10, 20, 30])).unwrap();
    let stats = host
        .drain_events(DrainBudget::UNLIMITED.with_max_events(3))
        .unwrap();
    assert_eq!(stats.events, 3);
    assert_eq!(stats.deliveries, 3);
    assert_eq!(stats.skipped, 0);
    assert!(!stats.budget_exhausted);
    assert_eq!(seen_subjects(&host), "10,20,30");
}

#[test]
fn event_drain_handler_error_with_quota_continues_in_order() {
    let host = vm("drain-handler-error");
    host.eval(
        r#"
        seen = {}
        function on_ping(ev)
            seen[#seen + 1] = ev.int
            if ev.int == 2 then error("handler exploded") end
        end
        on("ping", on_ping)
        "#,
    )
    .unwrap();
    let mut batch = EventBatch::with_capacity(4);
    for i in 1..=4 {
        batch.push("ping", 0, i, 0.0, "");
    }
    host.emit(batch).unwrap();

    let mut failed = 0;
    let mut exhausted = Vec::new();
    for _ in 0..4 {
        let stats = host
            .drain_events(DrainBudget::UNLIMITED.with_max_events(1))
            .unwrap();
        assert_eq!(stats.events, 1);
        failed += stats.failed;
        exhausted.push(stats.budget_exhausted);
    }
    assert_eq!(exhausted, vec![true, true, true, false]);
    assert_eq!(failed, 1);

    let done = host.drain_events(DrainBudget::UNLIMITED).unwrap();
    assert_eq!(done.events, 0);
    assert!(!done.budget_exhausted);
    assert_eq!(seen_subjects(&host), "1,2,3,4");
}

#[test]
fn failed_first_load_and_empty_replacement_are_atomic() {
    let host = vm("registration");
    host.eval("counter = 23").unwrap();
    let failure = r#"
        on("bad", function() end)
        return {on_load = function()
            assert(type(counter) == 'table')
            on("bad", function() end)
            error("fail after registration")
        end}
    "#;
    assert!(host.load_module("counter", failure).is_err());
    assert_eq!(host.eval("return counter").unwrap().as_i64(), Some(23));
    assert!(host.module_names().unwrap().is_empty());
    assert_eq!(host.subscriber_count("bad").unwrap(), 0);

    let body = r#"
        on("tick", function()
            on("child", function() end)
            _G.n = (_G.n or 0) + 1
        end)
        return {}
    "#;
    host.load_module("counter", body).unwrap();
    let tick = || {
        let mut batch = EventBatch::new();
        batch.push("tick", 0, 0, 0.0, "");
        host.emit(batch).unwrap();
    };
    tick();
    host.drain_events(DrainBudget::UNLIMITED).unwrap();
    assert_eq!(host.subscriber_count("child").unwrap(), 1);
    tick();
    host.reload_module("counter", "return {}").unwrap();
    let stats = host.drain_events(DrainBudget::UNLIMITED).unwrap();
    assert_eq!((stats.deliveries, stats.skipped), (0, 1));
    assert_eq!(host.subscriber_count("child").unwrap(), 0);
    assert_eq!(host.eval("return n").unwrap().as_i64(), Some(1));
}

#[test]
fn repeated_reload_releases_retired_exports_and_subscriptions() {
    let host = vm("retention");
    host.eval("seen = setmetatable({}, {__mode='v'})").unwrap();
    let body = r#"
        local m = {}
        local function f() return m end
        on("tick", f)
        seen[#seen+1] = f
        return m
    "#;
    host.load_module("owner", body).unwrap();
    for _ in 0..1000 {
        host.reload_module("owner", body).unwrap();
    }
    assert_eq!(host.subscriber_count("tick").unwrap(), 1);
    host.unload_module("owner").unwrap();
    assert_eq!(host.subscriber_count("tick").unwrap(), 0);
    assert_eq!(
        host.eval("collectgarbage(); collectgarbage(); return next(seen) == nil").unwrap(),
        ScriptValue::Bool(true)
    );
}
