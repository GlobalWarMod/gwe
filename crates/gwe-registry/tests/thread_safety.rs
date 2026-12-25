use std::sync::{Arc, RwLock};
use std::thread;

use gwe_registry::{
    AddonId, Ctx, EventBus, EventName, EventReply, EventSchema, HookFn, HookKind, HookOutcome,
    HookRegistry, ListRegistry, Owner, ProviderSlot, Registry, RegistryHub, Scope, ScopeHandle,
    SubOptions, Value,
};

fn assert_send_sync<T: Send + Sync>() {}
fn assert_send<T: Send>() {}

#[test]
fn core_types_are_send_and_sync() {
    assert_send_sync::<Registry<String, i32>>();
    assert_send_sync::<ListRegistry<i32>>();
    assert_send_sync::<ProviderSlot<i32>>();
    assert_send_sync::<EventBus>();
    assert_send_sync::<HookRegistry>();
    assert_send_sync::<RegistryHub>();
    assert_send_sync::<Scope>();
    assert_send_sync::<ScopeHandle>();
    assert_send_sync::<Owner>();
    assert_send_sync::<gwe_registry::AddonId>();
    assert_send::<Value>();
    assert_send_sync::<Value>();
}

#[test]
fn event_bus_is_shared_across_threads() {
    let bus = Arc::new(EventBus::new());
    bus.declare(EventSchema::new(EventName::parse("test.shared").unwrap())).unwrap();
    let mut handles = Vec::new();
    for i in 0..4 {
        let bus2 = Arc::clone(&bus);
        handles.push(thread::spawn(move || {
            let owner = Owner::addon(AddonId::parse(&format!("t{i}")).unwrap());
            bus2.subscribe_named(
                "test.shared",
                owner,
                SubOptions::default(),
                Arc::new(|_| EventReply::Continue),
            )
            .unwrap();
            bus2.emit_named("test.shared", vec![]).unwrap()
        }));
    }
    for handle in handles {
        assert!(handle.join().is_ok());
    }
    assert_eq!(bus.subscriber_count(), 4);
    assert_eq!(bus.emit_named("test.shared", vec![]).unwrap(), EventReply::Continue);
    let removed = bus.unsubscribe_owner(&Owner::addon(AddonId::parse("t0").unwrap()));
    assert_eq!(removed, 1);
    assert_eq!(bus.subscriber_count(), 3);
}

#[test]
fn hook_registry_is_shared_across_threads() {
    let hooks = Arc::new(HookRegistry::new());
    let mut handles = Vec::new();
    for t in 0..4 {
        let hooks2 = Arc::clone(&hooks);
        handles.push(thread::spawn(move || {
            let owner = Owner::addon(AddonId::parse(&format!("t{t}")).unwrap());
            for i in 0..10 {
                hooks2
                    .register(
                        "on_tick",
                        HookKind::Before,
                        i,
                        owner.clone(),
                        t as u16,
                        HookFn::before(|_| HookOutcome::Continue),
                    )
                    .unwrap();
            }
        }));
    }
    for handle in handles {
        assert!(handle.join().is_ok());
    }
    assert_eq!(hooks.hook_count(), 40);
    assert_eq!(hooks.point_count(), 1);
    let mut args = Value::Null;
    let mut original = |_a: &mut Value| Value::Int(1);
    let run = hooks.run("on_tick", &mut args, &mut original);
    assert_eq!(run.result, Value::Int(1));
    assert_eq!(run.ran, 40);
    assert_eq!(run.errors, 0);
}

#[test]
fn registry_hub_handles_are_shared_across_threads() {
    let hub = Arc::new(RegistryHub::new());
    let handle: gwe_registry::RegistryRef<Registry<String, i32>> =
        hub.insert("items", Registry::new("items")).unwrap();
    let mut threads = Vec::new();
    for t in 0..4u16 {
        let handle = handle.clone();
        threads.push(thread::spawn(move || {
            let mut ctx = Ctx::addon(AddonId::parse(&format!("t{t}")).unwrap()).with_rank(t);
            for i in 0..10 {
                let key = format!("t{t}_item{i}");
                handle
                    .write()
                    .register(key, (t as i32) * 100 + i, &mut ctx)
                    .unwrap();
            }
        }));
    }
    for thread in threads {
        assert!(thread.join().is_ok());
    }
    let read = handle.read();
    assert_eq!(read.len(), 40);
    let keys: Vec<&str> = read.iter().map(|(k, _)| k.as_str()).collect();
    assert_eq!(keys.len(), 40);
    let reg = hub.get::<Registry<String, i32>>().unwrap();
    assert_eq!(reg.read().len(), 40);
}

#[test]
fn registry_in_rwlock_is_updated_by_parallel_threads() {
    let registry = Arc::new(RwLock::new(Registry::<String, i32>::new("shared")));
    let mut threads = Vec::new();
    for t in 0..4u16 {
        let registry = Arc::clone(&registry);
        threads.push(thread::spawn(move || {
            let mut ctx = Ctx::addon(AddonId::parse(&format!("p{t}")).unwrap()).with_rank(t);
            for i in 0..25 {
                let mut reg = registry.write().unwrap();
                reg.register(format!("k{t}_{i}"), i, &mut ctx).unwrap();
            }
        }));
    }
    for thread in threads {
        assert!(thread.join().is_ok());
    }
    let reg = registry.read().unwrap();
    assert_eq!(reg.len(), 100);
    assert_eq!(reg.version(), 100);
    let rank_last = reg.entries_sorted().last().unwrap().order.rank;
    assert_eq!(rank_last, 3);
}

#[test]
fn scope_handles_released_from_threads() {
    let mut scope = Scope::new(Owner::Builtin(gwe_registry::BuiltinId::new("gw_core")));
    let mut handles = Vec::new();
    for _ in 0..4 {
        let handle = ScopeHandle::noop();
        handles.push(thread::spawn(move || {
            let mut handle = handle;
            handle.release();
            handle.is_released()
        }));
    }
    for handle in handles {
        assert!(handle.join().unwrap());
    }
    scope.release();
    assert!(scope.is_released());
}
