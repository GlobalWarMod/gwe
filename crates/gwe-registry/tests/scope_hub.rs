use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, RwLock};

use gwe_registry::{
    AddonId, Ctx, EventBus, EventName, EventReply, EventSchema, HookFn, HookKind, HookOutcome,
    HookRegistry, HubError, Owner, Registry, RegistryHub, Scope, ScopeHandle, SubOptions,
};

fn owner(name: &str) -> Owner {
    Owner::addon(AddonId::parse(name).unwrap())
}

#[test]
fn scope_handle_releases_once_explicitly() {
    let calls = Arc::new(AtomicUsize::new(0));
    let calls2 = Arc::clone(&calls);
    let mut handle = ScopeHandle::new(move || {
        calls2.fetch_add(1, Ordering::SeqCst);
    });
    assert!(!handle.is_released());
    assert!(handle.id() > 0);
    handle.release();
    assert!(handle.is_released());
    handle.release();
    assert_eq!(calls.load(Ordering::SeqCst), 1);
}

#[test]
fn scope_handle_releases_on_drop() {
    let calls = Arc::new(AtomicUsize::new(0));
    let calls2 = Arc::clone(&calls);
    {
        let _handle = ScopeHandle::new(move || {
            calls2.fetch_add(1, Ordering::SeqCst);
        });
        assert_eq!(calls.load(Ordering::SeqCst), 0);
    }
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    let noop = ScopeHandle::noop();
    let debug = format!("{noop:?}");
    assert!(debug.contains("ScopeHandle"));
}

#[test]
fn scope_releases_handles_in_reverse_registration_order() {
    let log = Arc::new(Mutex::new(Vec::<u32>::new()));
    let mut scope = Scope::new(owner("demo"));
    assert_eq!(scope.owner(), &owner("demo"));
    assert!(scope.is_empty());
    for i in 0..4u32 {
        let log = Arc::clone(&log);
        scope.on_release(move || {
            log.lock().unwrap().push(i);
        });
    }
    assert_eq!(scope.len(), 4);
    assert!(!scope.is_released());
    scope.release();
    assert!(scope.is_released());
    assert_eq!(*log.lock().unwrap(), vec![3, 2, 1, 0]);
    scope.release();
    assert_eq!(*log.lock().unwrap(), vec![3, 2, 1, 0]);
}

#[test]
fn scope_attach_after_release_releases_immediately() {
    let calls = Arc::new(AtomicUsize::new(0));
    let mut scope = Scope::new(owner("demo"));
    scope.release();
    assert!(scope.is_released());
    assert_eq!(scope.len(), 0);
    let calls2 = Arc::clone(&calls);
    scope.attach(ScopeHandle::new(move || {
        calls2.fetch_add(1, Ordering::SeqCst);
    }));
    assert_eq!(calls.load(Ordering::SeqCst), 1);
}

#[test]
fn scope_drop_releases_remaining_handles() {
    let calls = Arc::new(AtomicUsize::new(0));
    {
        let mut scope = Scope::new(owner("demo"));
        let calls2 = Arc::clone(&calls);
        scope.on_release(move || {
            calls2.fetch_add(1, Ordering::SeqCst);
        });
        assert_eq!(calls.load(Ordering::SeqCst), 0);
    }
    assert_eq!(calls.load(Ordering::SeqCst), 1);
}

#[test]
fn hub_insert_get_and_names() {
    let hub = RegistryHub::new();
    assert!(hub.is_empty());
    assert_eq!(hub.len(), 0);
    let handle: gwe_registry::RegistryRef<Registry<String, i32>> = hub
        .insert("items", Registry::new("items"))
        .unwrap();
    assert_eq!(handle.name(), "items");
    let mut ctx = Ctx::addon(AddonId::parse("demo").unwrap());
    handle
        .write()
        .register("flask".to_string(), 50, &mut ctx)
        .unwrap();
    let again = hub.get::<Registry<String, i32>>().unwrap();
    assert_eq!(again.name(), "items");
    assert_eq!(again.read().get(&"flask".to_string()), Some(&50));
    assert!(hub.contains::<Registry<String, i32>>());
    assert!(!hub.contains::<Registry<String, String>>());
    assert_eq!(hub.len(), 1);
    assert_eq!(hub.names().len(), 1);
    assert_eq!(hub.names()[0].0, "items");
    assert!(hub.names()[0].1.contains("Registry"));
    assert!(hub.get::<Registry<String, String>>().is_none());
    let debug = format!("{again:?}");
    assert!(debug.contains("RegistryRef"));
    assert!(again.strong_count() >= 2);
}

#[test]
fn hub_rejects_duplicate_type_and_empty_name() {
    let hub = RegistryHub::new();
    let err = hub
        .insert("", Registry::<String, i32>::new("x"))
        .unwrap_err();
    assert_eq!(err, HubError::EmptyName);
    assert!(err.to_string().contains("empty"));
    hub.insert("first", Registry::<String, i32>::new("x")).unwrap();
    let err = hub.insert("second", Registry::<String, i32>::new("y")).unwrap_err();
    match &err {
        HubError::AlreadyRegistered { existing, incoming } => {
            assert_eq!(existing, "first");
            assert_eq!(incoming, "second");
        }
        other => panic!("unexpected: {other:?}"),
    }
    assert!(err.to_string().contains("first"));
    // A different Rust type is independent.
    hub.insert("strings", Registry::<String, String>::new("s")).unwrap();
    assert_eq!(hub.len(), 2);
    let default_hub = RegistryHub::default();
    assert!(default_hub.is_empty());
}

#[test]
fn scope_cleanup_removes_event_subscriptions_and_hooks() {
    let bus = Arc::new(EventBus::new());
    bus.declare(EventSchema::new(EventName::parse("demo.tick").unwrap())).unwrap();
    let sub = bus
        .subscribe_named(
            "demo.tick",
            owner("demo"),
            SubOptions::default(),
            Arc::new(|_| EventReply::Continue),
        )
        .unwrap();
    let hooks = Arc::new(HookRegistry::new());
    let hook = hooks
        .register(
            "on_tick",
            HookKind::Before,
            0,
            owner("demo"),
            0,
            HookFn::before(|_| HookOutcome::Continue),
        )
        .unwrap();
    let mut scope = Scope::new(owner("demo"));
    scope.attach(bus.subscription_handle(sub));
    scope.attach(hooks.hook_handle(hook));
    assert_eq!(bus.subscriber_count(), 1);
    assert_eq!(hooks.hook_count(), 1);
    scope.release();
    assert_eq!(bus.subscriber_count(), 0);
    assert_eq!(hooks.hook_count(), 0);
    assert!(!bus.has_subscribers("demo.tick"));
    assert!(!hooks.has_hooks("on_tick"));
    // Releasing the scope again is a no-op.
    scope.release();
    assert_eq!(bus.subscriber_count(), 0);
}

#[test]
fn scope_cleanup_removes_registry_and_list_entries_by_owner() {
    let registry = Arc::new(RwLock::new(Registry::<String, i32>::new("items")));
    let demo = owner("demo");
    {
        let mut reg = registry.write().unwrap();
        let mut ctx = Ctx::addon(AddonId::parse("demo").unwrap());
        reg.register("flask".to_string(), 1, &mut ctx).unwrap();
        reg.register("bandage".to_string(), 2, &mut ctx).unwrap();
    }
    let mut scope = Scope::new(demo.clone());
    let registry2 = Arc::clone(&registry);
    let owner2 = demo.clone();
    scope.on_release(move || {
        registry2.write().unwrap().remove_owner(&owner2);
    });
    assert_eq!(registry.read().unwrap().len(), 2);
    scope.release();
    assert!(registry.read().unwrap().is_empty());
}
