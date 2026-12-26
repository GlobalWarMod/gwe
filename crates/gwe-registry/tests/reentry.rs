//! Plan 62 §7 Q3.1: a removal must not run handler destructors while the
//! registry write lock is held — a destructor may re-enter the same registry
//! (register/unregister, release the last `ScopeHandle` of another
//! subscription, or panic).

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use gwe_registry::{
    AddonId, EventBus, EventName, EventReply, EventSchema, HookFn, HookKind, HookOutcome,
    HookRegistry, NamedHandler, Owner, Scope, SubOptions, SubscriptionId,
};

fn owner(name: &str) -> Owner {
    Owner::addon(AddonId::parse(name).unwrap())
}

fn bus_with(event: &str) -> Arc<EventBus> {
    let bus = Arc::new(EventBus::new());
    bus.declare(EventSchema::new(EventName::parse(event).unwrap()))
        .unwrap();
    bus
}

fn handler(f: impl Fn(&gwe_registry::EventCall) -> EventReply + Send + Sync + 'static) -> NamedHandler {
    Arc::new(f)
}

/// A handler payload whose destructor re-registers on the same event bus.
struct ReenterBus {
    bus: Arc<EventBus>,
    owner: Owner,
    registered: Arc<AtomicUsize>,
}

impl Drop for ReenterBus {
    fn drop(&mut self) {
        let id = self
            .bus
            .subscribe_named(
                "demo.tick",
                self.owner.clone(),
                SubOptions::new(),
                handler(|_| EventReply::Continue),
            )
            .expect("re-registration from a destructor");
        let _ = id;
        self.registered.fetch_add(1, Ordering::SeqCst);
    }
}

/// A handler payload whose destructor panics.
struct PanicOnDrop;

impl Drop for PanicOnDrop {
    fn drop(&mut self) {
        panic!("payload destructor panic (isolated)");
    }
}

#[test]
fn removal_by_id_runs_destructor_outside_the_lock() {
    let bus = bus_with("demo.tick");
    let registered = Arc::new(AtomicUsize::new(0));
    let id = bus
        .subscribe_named(
            "demo.tick",
            owner("addon_a"),
            SubOptions::new(),
            {
                let reenter = ReenterBus {
                    bus: Arc::clone(&bus),
                    owner: owner("addon_a"),
                    registered: Arc::clone(&registered),
                };
                handler(move |_| {
                    let _ = &reenter;
                    EventReply::Continue
                })
            },
        )
        .unwrap();
    assert_eq!(bus.subscriber_count(), 1);
    // Without the fix the destructor of `ReenterBus` runs under the write lock
    // and `subscribe_named` deadlocks on this same thread.
    assert!(bus.unsubscribe(id));
    assert_eq!(registered.load(Ordering::SeqCst), 1);
    assert_eq!(
        bus.subscriber_count(),
        1,
        "the nested registration from the destructor must survive"
    );
    assert!(!bus.unsubscribe(id), "second removal is a no-op");
}

#[test]
fn removal_by_owner_runs_destructor_outside_the_lock() {
    let bus = bus_with("demo.tick");
    let registered = Arc::new(AtomicUsize::new(0));
    let doomed = owner("addon_a");
    bus.subscribe_named(
        "demo.tick",
        doomed.clone(),
        SubOptions::new(),
        {
            let reenter = ReenterBus {
                bus: Arc::clone(&bus),
                owner: owner("addon_b"),
                registered: Arc::clone(&registered),
            };
            handler(move |_| {
                let _ = &reenter;
                EventReply::Continue
            })
        },
    )
    .unwrap();
    let kept = bus
        .subscribe_named(
            "demo.tick",
            owner("addon_c"),
            SubOptions::new(),
            handler(|_| EventReply::Continue),
        )
        .unwrap();
    assert_eq!(bus.unsubscribe_owner(&doomed), 1);
    assert_eq!(registered.load(Ordering::SeqCst), 1);
    // The nested registration of `addon_b` plus the untouched `addon_c` remain.
    assert_eq!(bus.subscriber_count(), 2);
    assert!(bus.unsubscribe(kept));
    assert_eq!(bus.subscriber_count(), 1);
}

#[test]
fn last_scope_handle_of_another_subscription_releases_from_destructor() {
    // "A holds the last ScopeHandle of subscription B on the same bus": dropping
    // A's handler releases B, which re-enters the bus write lock.
    let bus = bus_with("demo.tick");
    let id_b = bus.subscribe_named(
        "demo.tick",
        owner("addon_b"),
        SubOptions::new(),
        handler(|_| EventReply::Continue),
    )
    .unwrap();
    let handle_b = bus.subscription_handle(id_b);
    let id_a = bus
        .subscribe_named(
            "demo.tick",
            owner("addon_a"),
            SubOptions::new(),
            {
                handler(move |_| {
                    let _ = handle_b.is_released();
                    EventReply::Continue
                })
            },
        )
        .unwrap();
    assert_eq!(bus.subscriber_count(), 2);
    assert!(bus.unsubscribe(id_a), "A is removed");
    assert_eq!(
        bus.subscriber_count(),
        0,
        "B was released by the last ScopeHandle dropped with A's handler"
    );
    assert!(!bus.unsubscribe(id_b), "B is already gone");
    assert!(!bus.unsubscribe(id_a));
}

#[test]
fn owner_removal_releases_chained_scope_handles() {
    let bus = bus_with("demo.tick");
    let owner_a = owner("addon_a");
    let mut handles: Vec<SubscriptionId> = Vec::new();
    // Chain of subscriptions of one owner: each handler holds the ScopeHandle
    // of the next one, so removing the owner drops them one after another.
    let last = bus
        .subscribe_named(
            "demo.tick",
            owner_a.clone(),
            SubOptions::new(),
            handler(|_| EventReply::Continue),
        )
        .unwrap();
    let mut next_handle = bus.subscription_handle(last);
    for _ in 0..8 {
        let id = bus
            .subscribe_named(
                "demo.tick",
                owner_a.clone(),
                SubOptions::new(),
                handler(move |_| {
                    let _ = next_handle.is_released();
                    EventReply::Continue
                }),
            )
            .unwrap();
        handles.push(id);
        next_handle = bus.subscription_handle(id);
    }
    assert_eq!(bus.subscriber_count(), 9);
    assert_eq!(bus.unsubscribe_owner(&owner_a), 9);
    assert_eq!(bus.subscriber_count(), 0);
}

#[test]
fn panicking_handler_is_isolated_and_does_not_block_removal() {
    let bus = bus_with("demo.tick");
    let ran = Arc::new(Mutex::new(Vec::<&'static str>::new()));
    bus.subscribe_named(
        "demo.tick",
        owner("addon_a"),
        SubOptions::new().with_priority(10),
        handler(|_| panic!("handler panic (isolated)")),
    )
    .unwrap();
    bus.subscribe_named(
        "demo.tick",
        owner("addon_a"),
        SubOptions::new(),
        {
            let ran = Arc::clone(&ran);
            handler(move |_| {
                ran.lock().unwrap().push("second");
                EventReply::Continue
            })
        },
    )
    .unwrap();
    let reply = bus.emit_named("demo.tick", Vec::new()).unwrap();
    assert_eq!(reply, EventReply::Continue);
    assert_eq!(bus.error_count(), 1, "the panic is counted");
    assert_eq!(*ran.lock().unwrap(), vec!["second"]);

    // Removing the panicking subscription afterwards still works and the lock
    // is not poisoned.
    assert_eq!(bus.unsubscribe_owner(&owner("addon_a")), 2);
    assert_eq!(bus.subscriber_count(), 0);
}

#[test]
fn panicking_payload_destructor_is_isolated_and_catalogued() {
    let bus = bus_with("demo.tick");
    let owned = owner("addon_a");
    bus.subscribe_named(
        "demo.tick",
        owned.clone(),
        SubOptions::new(),
        {
            let payload = PanicOnDrop;
            handler(move |_| {
                let _ = &payload;
                EventReply::Continue
            })
        },
    )
    .unwrap();
    let survivor = Arc::new(AtomicUsize::new(0));
    bus.subscribe_named(
        "demo.tick",
        owned.clone(),
        SubOptions::new(),
        {
            let survivor = Arc::clone(&survivor);
            handler(move |_| {
                survivor.fetch_add(1, Ordering::SeqCst);
                EventReply::Continue
            })
        },
    )
    .unwrap();
    // Both entries are removed; the panicking destructor of the first one is
    // isolated, counted and the second one is still destroyed.
    assert_eq!(bus.unsubscribe_owner(&owned), 2);
    assert_eq!(bus.subscriber_count(), 0);
    assert_eq!(bus.error_count(), 1);
    // The bus stays fully usable after the panicking destructor.
    let id = bus
        .subscribe_named(
            "demo.tick",
            owner("addon_b"),
            SubOptions::new(),
            handler(|_| EventReply::Continue),
        )
        .unwrap();
    assert_eq!(bus.subscriber_count(), 1);
    assert!(bus.unsubscribe(id));
}

#[test]
fn once_subscription_removal_also_drops_outside_the_lock() {
    let bus = bus_with("demo.tick");
    let registered = Arc::new(AtomicUsize::new(0));
    bus.subscribe_named(
        "demo.tick",
        owner("addon_a"),
        SubOptions::new().once(),
        {
            let reenter = ReenterBus {
                bus: Arc::clone(&bus),
                owner: owner("addon_b"),
                registered: Arc::clone(&registered),
            };
            handler(move |_| {
                let _ = &reenter;
                EventReply::Continue
            })
        },
    )
    .unwrap();
    bus.emit_named("demo.tick", Vec::new()).unwrap();
    assert_eq!(registered.load(Ordering::SeqCst), 1);
    assert_eq!(bus.subscriber_count(), 1, "the nested registration remains");
}

#[test]
fn hook_removal_runs_destructor_outside_the_lock() {
    let reg = Arc::new(HookRegistry::new());
    let registered = Arc::new(AtomicUsize::new(0));
    let id = reg
        .register(
            "on_damage_calc",
            HookKind::Before,
            0,
            owner("addon_a"),
            0,
            {
                let reg = Arc::clone(&reg);
                let payload = ReenterHooks {
                    reg,
                    registered: Arc::clone(&registered),
                };
                HookFn::before(move |_| {
                    let _ = &payload;
                    HookOutcome::Continue
                })
            },
        )
        .unwrap();
    assert_eq!(reg.hook_count(), 1);
    assert!(reg.unregister(id));
    assert_eq!(registered.load(Ordering::SeqCst), 1);
    assert_eq!(reg.hook_count(), 1, "nested hook registration remains");
    assert!(!reg.unregister(id));
}

/// A hook payload whose destructor registers another hook on the same registry.
struct ReenterHooks {
    reg: Arc<HookRegistry>,
    registered: Arc<AtomicUsize>,
}

impl Drop for ReenterHooks {
    fn drop(&mut self) {
        let _ = self
            .reg
            .register(
                "on_damage_calc",
                HookKind::After,
                0,
                owner("addon_b"),
                0,
                HookFn::after(|_, _| HookOutcome::Continue),
            )
            .expect("hook re-registration from a destructor");
        self.registered.fetch_add(1, Ordering::SeqCst);
    }
}

#[test]
fn hook_last_scope_handle_unregisters_another_hook_from_destructor() {
    let reg = Arc::new(HookRegistry::new());
    let id_b = reg
        .register(
            "on_damage_calc",
            HookKind::Before,
            0,
            owner("addon_b"),
            0,
            HookFn::before(|_| HookOutcome::Continue),
        )
        .unwrap();
    let handle_b = reg.hook_handle(id_b);
    let id_a = reg
        .register(
            "on_damage_calc",
            HookKind::After,
            0,
            owner("addon_a"),
            0,
            {
                HookFn::after(move |_, _| {
                    let _ = handle_b.is_released();
                    HookOutcome::Continue
                })
            },
        )
        .unwrap();
    assert_eq!(reg.hook_count(), 2);
    assert!(reg.unregister(id_a));
    assert_eq!(reg.hook_count(), 0, "B released through the last handle");
    assert!(!reg.unregister(id_b));
}

#[test]
fn hook_owner_removal_isolates_panicking_destructor() {
    let reg = Arc::new(HookRegistry::new());
    let owned = owner("addon_a");
    reg.register(
        "on_damage_calc",
        HookKind::Before,
        0,
        owned.clone(),
        0,
        {
            let payload = PanicOnDrop;
            HookFn::before(move |_| {
                let _ = &payload;
                HookOutcome::Continue
            })
        },
    )
    .unwrap();
    reg.register(
        "on_damage_calc",
        HookKind::Before,
        0,
        owned.clone(),
        0,
        HookFn::before(|_| HookOutcome::Continue),
    )
    .unwrap();
    assert_eq!(reg.unregister_owner(&owned), 2);
    assert_eq!(reg.hook_count(), 0);
    assert_eq!(reg.error_count(), 1);
    // Still usable.
    let id = reg
        .register(
            "on_damage_calc",
            HookKind::Before,
            0,
            owner("addon_b"),
            0,
            HookFn::before(|_| HookOutcome::Continue),
        )
        .unwrap();
    assert_eq!(reg.hook_count(), 1);
    assert!(reg.unregister(id));
}

#[test]
fn scope_release_finishes_remaining_handles_after_a_panic() {
    let calls = Arc::new(AtomicUsize::new(0));
    let mut scope = Scope::new(owner("addon_a"));
    for index in 0..3 {
        let calls = Arc::clone(&calls);
        scope.on_release(move || {
            calls.fetch_add(1, Ordering::SeqCst);
            if index == 1 {
                panic!("release closure panic (isolated)");
            }
        });
    }
    let panicked = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| scope.release()));
    assert!(panicked.is_err(), "the first panic is resumed");
    assert_eq!(
        calls.load(Ordering::SeqCst),
        3,
        "every handle is released even though one closure panicked"
    );
    // Idempotent after the panicking release.
    scope.release();
    assert_eq!(calls.load(Ordering::SeqCst), 3);
    assert!(scope.is_released());
}
