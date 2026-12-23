//! Micro-benchmarks for the Lua adapter (spike S10): RustÃ¢â€ â€™LuaÃ¢â€ â€™Rust call
//! latency, batched event delivery, parallel VMs, userdata cost, hot reload
//! and per-call budget hook overhead.
//!
//! Run: `cargo run --release -p gwe-script-lua --bin script_bench`

use std::sync::{Arc, Barrier};
use std::time::{Duration, Instant};

use gwe_script::{
    DrainBudget, EventBatch, NativeFn, ScriptEngine, ScriptHost, ScriptResult, ScriptValue,
    VmConfig, VmLimits,
};
use gwe_script_lua::LuaEngine;

const CALLS: u64 = 100_000;
const EVENTS_PER_TICK: u64 = 10_000;
const TICKS: u64 = 100;
const LUA_LOOP_ITERS: u64 = 10_000_000;
const USERDATA_ITERS: u64 = 1_000_000;
const RELOADS: u32 = 200;

fn native<F>(function: F) -> NativeFn
where
    F: Fn(&[ScriptValue]) -> ScriptResult<ScriptValue> + Send + Sync + 'static,
{
    Arc::new(function)
}

fn register_add(host: &Arc<dyn ScriptHost>) {
    host.register_fn(
        "native_add",
        native(|args| {
            let a = args.first().and_then(ScriptValue::as_f64).unwrap_or(0.0);
            let b = args.get(1).and_then(ScriptValue::as_f64).unwrap_or(0.0);
            Ok(ScriptValue::Number(a + b))
        }),
    )
    .unwrap();
}

fn scripted_add_vm(engine: &LuaEngine, name: &str) -> Arc<dyn ScriptHost> {
    let host = engine.spawn_vm(VmConfig::new(name)).unwrap();
    register_add(&host);
    host.eval(
        r#"
        function add_rust(a, b) return native_add(a, b) end
        function add_lua(a, b) return a + b end
        function add_loop(n) local s = 0 for i = 1, n do s = s + i end return s end
        function native_loop(n)
            local f = native_add
            local s = 0
            for i = 1, n do s = s + f(1, 2) end
            return s
        end
        function lua_call_loop(n)
            local f = add_lua
            local s = 0
            for i = 1, n do s = s + f(1, 2) end
            return s
        end
        "#,
    )
    .unwrap();
    host
}

fn per_sec(count: u64, elapsed: Duration) -> f64 {
    count as f64 / elapsed.as_secs_f64()
}

fn ns_each(count: u64, elapsed: Duration) -> f64 {
    elapsed.as_nanos() as f64 / count as f64
}

fn call_bench(host: &Arc<dyn ScriptHost>, function: &str, args: &[ScriptValue], calls: u64) -> Duration {
    for _ in 0..2_000 {
        host.call(function, args).unwrap();
    }
    let start = Instant::now();
    let mut checksum = 0.0;
    for _ in 0..calls {
        checksum += host.call(function, args).unwrap().as_f64().unwrap();
    }
    let elapsed = start.elapsed();
    assert!(checksum.is_finite());
    elapsed
}

fn main() {
    let engine = LuaEngine::new();
    let capabilities = engine.capabilities();
    let threads = std::thread::available_parallelism().map(|n| n.get()).unwrap_or(0);
    println!("== gwe-script-lua bench (spike S10) ==");
    println!(
        "runtime: {} | backend={} jit={} | cpu threads={} ",
        capabilities.version, capabilities.backend, capabilities.jit, threads
    );

    // ---- 1. calls ----------------------------------------------------------
    println!("\n-- 1. Rust->Lua->Rust calls ({CALLS} calls each) --");
    let host = scripted_add_vm(&engine, "bench-calls");
    let jit_state = host
        .eval("local s, v = jit.status(); return tostring(s) .. ' (' .. tostring(v) .. ')'")
        .unwrap();
    println!("jit.status: {}", jit_state.as_str().unwrap_or("?"));
    let args = [ScriptValue::Number(1.0), ScriptValue::Number(2.0)];

    let elapsed = call_bench(&host, "add_rust", &args, CALLS);
    println!(
        "add_rust (Lua fn -> Rust native) : {:>8.2} ns/call | {:>12.0} calls/sec | total {:.2?}",
        ns_each(CALLS, elapsed),
        per_sec(CALLS, elapsed),
        elapsed
    );
    let elapsed = call_bench(&host, "add_lua", &args, CALLS);
    println!(
        "add_lua  (pure Lua fn)          : {:>8.2} ns/call | {:>12.0} calls/sec | total {:.2?}",
        ns_each(CALLS, elapsed),
        per_sec(CALLS, elapsed),
        elapsed
    );
    let elapsed = call_bench(&host, "native_add", &args, CALLS);
    println!(
        "native_add (direct Rust fn)     : {:>8.2} ns/call | {:>12.0} calls/sec | total {:.2?}",
        ns_each(CALLS, elapsed),
        per_sec(CALLS, elapsed),
        elapsed
    );

    // In-Lua throughput: one call doing 10M loop iterations.
    host.call("add_loop", &[ScriptValue::Int(1000)]).unwrap();
    let start = Instant::now();
    let value = host.call("add_loop", &[ScriptValue::Int(LUA_LOOP_ITERS as i64)]).unwrap();
    let elapsed = start.elapsed();
    assert_eq!(
        value.as_i64(),
        Some((LUA_LOOP_ITERS * (LUA_LOOP_ITERS + 1) / 2) as i64)
    );
    println!(
        "add_loop ({LUA_LOOP_ITERS} iters, single call): {:.2} ns/iter | {:.1} Miter/sec | total {:.2?}",
        ns_each(LUA_LOOP_ITERS, elapsed),
        per_sec(LUA_LOOP_ITERS, elapsed) / 1e6,
        elapsed
    );

    // In-VM boundary cost (measured as one host call doing a 1M-iteration loop).
    const IN_VM_ITERS: u64 = 1_000_000;
    for (function, label, expected) in [
        ("native_loop", "Lua -> Rust native (in-VM loop)", 3 * IN_VM_ITERS as i64),
        ("lua_call_loop", "Lua -> Lua call (in-VM loop)", 3 * IN_VM_ITERS as i64),
    ] {
        host.call(function, &[ScriptValue::Int(1_000)]).unwrap();
        let start = Instant::now();
        let value = host
            .call(function, &[ScriptValue::Int(IN_VM_ITERS as i64)])
            .unwrap();
        let elapsed = start.elapsed();
        assert_eq!(value.as_i64(), Some(expected));
        println!(
            "{label:<32}: {:>7.2} ns/call | {:>7.1} Mcalls/sec (single host call, in-VM loop)",
            ns_each(IN_VM_ITERS, elapsed),
            per_sec(IN_VM_ITERS, elapsed) / 1e6
        );
    }

    // ---- 2. events ---------------------------------------------------------
    println!("\n-- 2. events: {EVENTS_PER_TICK} events/tick x {TICKS} ticks (batched) --");
    let host = engine.spawn_vm(VmConfig::new("bench-events")).unwrap();
    host.eval(
        r#"
        total = 0
        count = 0
        function on_damage(ev)
            total = total + ev.number
            count = count + 1
        end
        on("damage", on_damage)
        "#,
    )
    .unwrap();
    let mut build_time = Duration::ZERO;
    let mut drain_time = Duration::ZERO;
    let mut deliveries = 0u64;
    let mut events = 0u64;
    for _ in 0..TICKS {
        let mut batch = EventBatch::with_capacity(EVENTS_PER_TICK as usize);
        let damage = batch.symbols.intern("damage");
        let hit = batch.symbols.intern("hit");
        let start = Instant::now();
        for i in 0..EVENTS_PER_TICK {
            batch.push_named(damage, i, i as i64, 1.5, hit);
        }
        host.emit(batch).unwrap();
        build_time += start.elapsed();

        let start = Instant::now();
        let stats = host.drain_events(DrainBudget::UNLIMITED).unwrap();
        drain_time += start.elapsed();
        deliveries += stats.deliveries;
        events += stats.events;
    }
    let total = events;
    assert_eq!(deliveries, total);
    assert_eq!(
        host.eval("return total").unwrap().as_f64(),
        Some(total as f64 * 1.5)
    );
    assert_eq!(host.eval("return count").unwrap().as_i64(), Some(total as i64));
    println!(
        "build+emit batch : {:.2} us/tick | {:.1} ns/event | {:.1} M events/sec",
        build_time.as_secs_f64() * 1e6 / TICKS as f64,
        ns_each(total, build_time),
        per_sec(total, build_time) / 1e6
    );
    println!(
        "drain (deliver)  : {:.2} us/tick | {:.1} ns/event | {:.1} M events/sec (Lua handler)",
        drain_time.as_secs_f64() * 1e6 / TICKS as f64,
        ns_each(total, drain_time),
        per_sec(total, drain_time) / 1e6
    );
    println!(
        "totals: {events} events, {deliveries} deliveries, {:.2?} build+emit, {:.2?} drain",
        build_time, drain_time
    );

    // ---- 3. userdata -------------------------------------------------------
    println!("\n-- 3. userdata calls ({USERDATA_ITERS} iterations inside Lua) --");
    let host = engine.spawn_vm(VmConfig::new("bench-userdata")).unwrap();
    host.eval(
        r#"
        ent = Entity.new(1, "bench", 0, 0, 0)
        vec = Vector.new(3, 4, 0)
        function ud_fields(n)
            local v = vec
            local s = 0
            for i = 1, n do s = s + v.x * v.x + v.y * v.y + v.z * v.z end
            return s
        end
        function ud_methods(n)
            local v = vec
            local s = 0
            for i = 1, n do s = s + v:length() end
            return s
        end
        function ud_entity_method(n)
            local e = ent
            for i = 1, n do e:translate(1, 0, 1) end
            return e.position.x
        end
        function ud_entity_field(n)
            local e = ent
            local s = 0
            for i = 1, n do s = s + e.position.x end
            return s
        end
        "#,
    )
    .unwrap();
    for (function, label) in [
        ("ud_fields", "Vector field reads (v.x/y/z)"),
        ("ud_methods", "Vector method call (v:length())"),
        ("ud_entity_method", "Entity method call (e:translate)"),
        ("ud_entity_field", "Entity field chain (e.position.x)"),
    ] {
        host.call(function, &[ScriptValue::Int(1_000)]).unwrap();
        let start = Instant::now();
        host.call(function, &[ScriptValue::Int(USERDATA_ITERS as i64)]).unwrap();
        let elapsed = start.elapsed();
        println!(
            "{label:<36}: {:>7.2} ns/op | {:>7.1} Mops/sec",
            ns_each(USERDATA_ITERS, elapsed),
            per_sec(USERDATA_ITERS, elapsed) / 1e6
        );
    }

    // ---- 4. parallel VMs ---------------------------------------------------
    println!("\n-- 4. parallel VMs: {CALLS} Rust->Lua->Rust calls per VM --");
    let mut single_throughput = 0.0;
    for vm_count in [1usize, 2, 4, 8] {
        let barrier = Arc::new(Barrier::new(vm_count + 1));
        let mut handles = Vec::new();
        for i in 0..vm_count {
            let host = scripted_add_vm(&engine, &format!("par{vm_count}-{i}"));
            let barrier = barrier.clone();
            handles.push(std::thread::spawn(move || {
                for _ in 0..2_000 {
                    host.call("add_rust", &[1.into(), 2.into()]).unwrap();
                }
                barrier.wait();
                let start = Instant::now();
                let mut sum = 0.0;
                for _ in 0..CALLS {
                    sum += host
                        .call("add_rust", &[ScriptValue::Number(1.0), ScriptValue::Number(2.0)])
                        .unwrap()
                        .as_f64()
                        .unwrap();
                }
                (start.elapsed(), sum)
            }));
        }
        barrier.wait();
        let wall = Instant::now();
        let mut max_thread = Duration::ZERO;
        let mut checksum = 0.0;
        for handle in handles {
            let (elapsed, sum) = handle.join().unwrap();
            max_thread = max_thread.max(elapsed);
            checksum += sum;
        }
        let wall = wall.elapsed();
        assert!((checksum - vm_count as f64 * CALLS as f64 * 3.0).abs() < 1e-3);
        let total_calls = CALLS * vm_count as u64;
        let throughput = per_sec(total_calls, wall);
        if vm_count == 1 {
            single_throughput = throughput;
        }
        println!(
            "{vm_count} VM(s): wall {:.2?} | max vm thread {:.2?} | {:>12.0} calls/sec total | {:>12.0} calls/sec per VM | speedup x{:.2}",
            wall,
            max_thread,
            throughput,
            per_sec(CALLS, max_thread),
            throughput / single_throughput
        );
    }

    // ---- 5. hot reload -----------------------------------------------------
    println!("\n-- 5. hot reload ({RELOADS} reloads of a module with hooks + subscription) --");
    let host = engine.spawn_vm(VmConfig::new("bench-reload")).unwrap();
    let module_source = |version: u32| -> String {
        format!(
            r#"
            local M = {{}}
            function M.on_load() on("bench_evt", M.handle) end
            function M.on_unload() end
            function M.handle(ev) return ev.int + {version} end
            function M.version() return {version} end
            function M.work(a, b)
                local s = 0
                for i = 1, 16 do s = s + a * i + b end
                return s
            end
            return M
            "#
        )
    };
    host.load_module("benchmod", &module_source(0)).unwrap();
    for v in 1..=10 {
        host.reload_module("benchmod", &module_source(v)).unwrap();
    }
    let start = Instant::now();
    for v in 1..=RELOADS {
        host.reload_module("benchmod", &module_source(v)).unwrap();
    }
    let elapsed = start.elapsed();
    assert_eq!(
        host.call("benchmod.version", &[]).unwrap().as_i64(),
        Some(i64::from(RELOADS))
    );
    println!(
        "reload_module: {:.1} us/reload | {:.1} reloads/sec | total {:.2?} (source {} bytes)",
        elapsed.as_secs_f64() * 1e6 / RELOADS as f64,
        per_sec(RELOADS as u64, elapsed),
        elapsed,
        module_source(0).len()
    );

    // ---- 6. per-call budget hook overhead -----------------------------------
    println!("\n-- 6. budget hook cost (limits configured => LuaJIT JIT off) --");
    let limited = engine
        .spawn_vm(
            VmConfig::new("bench-limited")
                .with_limits(VmLimits::UNLIMITED.with_max_instructions(50_000_000)),
        )
        .unwrap();
    register_add(&limited);
    limited
        .eval(
            r#"
            function add_rust(a, b) return native_add(a, b) end
            function add_loop(n) local s = 0 for i = 1, n do s = s + i end return s end
            "#,
        )
        .unwrap();
    let jit_state = limited
        .eval("return (rawget(_G, 'jit') and jit.status()) and 'on' or 'off'")
        .unwrap();
    let elapsed = call_bench(&limited, "add_rust", &args, CALLS);
    println!(
        "limited add_rust : {:>8.2} ns/call | {:>12.0} calls/sec | jit={}",
        ns_each(CALLS, elapsed),
        per_sec(CALLS, elapsed),
        jit_state.as_str().unwrap_or("?")
    );
    limited.call("add_loop", &[ScriptValue::Int(1000)]).unwrap();
    let start = Instant::now();
    limited
        .call("add_loop", &[ScriptValue::Int(LUA_LOOP_ITERS as i64)])
        .unwrap();
    let elapsed = start.elapsed();
    println!(
        "limited add_loop : {:>8.2} ns/iter | {:>7.2} Miter/sec (vs JIT above)",
        ns_each(LUA_LOOP_ITERS, elapsed),
        per_sec(LUA_LOOP_ITERS, elapsed) / 1e6
    );
}