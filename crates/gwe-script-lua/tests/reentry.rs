//! Plan 62 §7 Q3.2: a native callback that reaches back into its own host
//! synchronously must get a diagnosable refusal instead of waiting for the VM
//! command queue it is running inside (and closing a cross-VM cycle).

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, Weak};

use gwe_script::{
    DrainBudget, EventBatch, NativeFn, ScriptEngine, ScriptHost, ScriptResult, ScriptValue,
    VmConfig,
};
use gwe_script_lua::LuaEngine;

fn native<F>(function: F) -> NativeFn
where
    F: Fn(&[ScriptValue]) -> ScriptResult<ScriptValue> + Send + Sync + 'static,
{
    Arc::new(function)
}

fn host(name: &str) -> Arc<dyn ScriptHost> {
    LuaEngine::new()
        .spawn_vm(VmConfig::new(name))
        .expect("spawn vm")
}

/// Registers a native that calls `host.call` synchronously and records the
/// error text (or `"<ok>"`) in the returned slot.
fn register_call_back(
    host: &Arc<dyn ScriptHost>,
    function: &str,
) -> Arc<Mutex<Option<String>>> {
    let slot = Arc::new(Mutex::new(None));
    let weak: Weak<dyn ScriptHost> = Arc::downgrade(host);
    let recorded = Arc::clone(&slot);
    let target = function.to_owned();
    host.register_fn(
        "reenter_call",
        native(move |_| {
            let outcome = match weak.upgrade() {
                Some(host) => match host.call(&target, &[]) {
                    Ok(value) => format!("<ok:{}>", value.as_i64().unwrap_or(-1)),
                    Err(error) => error.to_string(),
                },
                None => "host is gone".to_owned(),
            };
            *recorded.lock().unwrap() = Some(outcome);
            Ok(ScriptValue::Nil)
        }),
    )
    .expect("register reenter_call");
    slot
}

#[test]
fn native_callback_calling_its_own_host_is_refused_and_vm_stays_alive() {
    let host = host("reentry-call");
    host.eval("counter = 0\nfunction target() counter = counter + 1 return 11 end")
        .unwrap();
    let recorded = register_call_back(&host, "target");
    // The script calls the native, which synchronously calls `host.call`.
    host.eval("reenter_call()").unwrap();
    let outcome = recorded.lock().unwrap().clone().expect("outcome recorded");
    assert!(
        outcome.contains("re-entrant") && outcome.contains("call"),
        "unexpected refusal text: {outcome}"
    );
    // The VM state after the refusal: the refused call never ran, the VM still
    // serves commands and its script state is untouched.
    assert_eq!(
        host.eval("return counter").unwrap().as_i64(),
        Some(0),
        "the refused nested call must not have run"
    );
    assert_eq!(
        host.call("target", &[]).unwrap().as_i64(),
        Some(11),
        "the VM answers host commands after the refusal"
    );
    assert_eq!(host.eval("return counter").unwrap().as_i64(), Some(1));
    // A second nested attempt is refused the same way (no poisoned state).
    host.eval("reenter_call()").unwrap();
    let again = recorded.lock().unwrap().clone().unwrap();
    assert!(again.contains("re-entrant"), "unexpected: {again}");
}

#[test]
fn native_callback_calling_own_shutdown_is_refused_before_the_flag() {
    let host = host("reentry-shutdown");
    let recorded: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
    let weak: Weak<dyn ScriptHost> = Arc::downgrade(&host);
    let slot = Arc::clone(&recorded);
    host.register_fn(
        "reenter_shutdown",
        native(move |_| {
            let text = match weak.upgrade() {
                Some(host) => match host.shutdown() {
                    Ok(()) => "<ok>".to_owned(),
                    Err(error) => error.to_string(),
                },
                None => "host is gone".to_owned(),
            };
            *slot.lock().unwrap() = Some(text);
            Ok(ScriptValue::Nil)
        }),
    )
    .unwrap();
    host.eval("reenter_shutdown()").unwrap();
    let outcome = recorded.lock().unwrap().clone().expect("outcome recorded");
    assert!(
        outcome.contains("re-entrant") && outcome.contains("shutdown"),
        "unexpected refusal text: {outcome}"
    );
    // The shutdown flag was not flipped by the refused call: the VM is alive.
    assert_eq!(
        host.eval("return 1 + 1").unwrap().as_i64(),
        Some(2),
        "a refused nested shutdown must leave the VM running"
    );
    assert_eq!(host.call("reenter_shutdown", &[]).unwrap(), ScriptValue::Nil);
    // A normal host-side shutdown still works.
    host.shutdown().unwrap();
    assert!(host.eval("return 1").is_err());
}

#[test]
fn cross_vm_synchronous_call_is_refused_in_both_directions() {
    // A -> B -> A: a synchronous host call issued from any VM thread is refused,
    // so neither hop can close the cycle.
    let a = host("cycle-a");
    let b = host("cycle-b");
    a.eval("value = 'a' function ping() return 1 end").unwrap();
    b.eval("value = 'b' function ping() return 2 end").unwrap();

    let to_b = register_call_back(&a, "ping");
    let to_a = register_call_back(&b, "ping");

    // A's VM thread calls B synchronously: refused at the first edge.
    a.eval("reenter_call()").unwrap();
    let from_a = to_b.lock().unwrap().clone().expect("recorded");
    assert!(
        from_a.contains("re-entrant"),
        "A -> B must be refused: {from_a}"
    );
    // B's VM thread calls A synchronously: refused as well, so the cycle can
    // never be closed from the other side either.
    b.eval("reenter_call()").unwrap();
    let from_b = to_a.lock().unwrap().clone().expect("recorded");
    assert!(
        from_b.contains("re-entrant"),
        "B -> A must be refused: {from_b}"
    );
    // Both VMs are healthy and independent after the refusals.
    assert_eq!(a.eval("return value").unwrap().as_str(), Some("a"));
    assert_eq!(b.eval("return value").unwrap().as_str(), Some("b"));
    assert_eq!(a.call("ping", &[]).unwrap().as_i64(), Some(1));
    assert_eq!(b.call("ping", &[]).unwrap().as_i64(), Some(2));
    a.shutdown().unwrap();
    b.shutdown().unwrap();
}

#[test]
fn native_callback_emit_still_queues_without_waiting() {
    // Non-blocking host paths stay available from a native callback: `emit`
    // only queues the batch and never waits for a reply.
    let host = host("reentry-emit");
    let emitted = Arc::new(AtomicUsize::new(0));
    let weak: Weak<dyn ScriptHost> = Arc::downgrade(&host);
    let counter = Arc::clone(&emitted);
    host.register_fn(
        "reenter_emit",
        native(move |_| {
            let mut batch = EventBatch::with_capacity(1);
            batch.push("tick", 7, 0, 0.0, "");
            if let Some(host) = weak.upgrade() {
                host.emit(batch).map_err(|error| {
                    gwe_script::ScriptError::native(format!("emit failed: {error}"))
                })?;
                counter.fetch_add(1, Ordering::SeqCst);
            }
            Ok(ScriptValue::Nil)
        }),
    )
    .unwrap();
    host.eval(
        r#"
        seen = 0
        on("tick", function(ev) seen = seen + ev.subject end)
        reenter_emit()
        "#,
    )
    .unwrap();
    assert_eq!(emitted.load(Ordering::SeqCst), 1);
    host.drain_events(DrainBudget::UNLIMITED).unwrap();
    assert_eq!(host.eval("return seen").unwrap().as_i64(), Some(7));
}
