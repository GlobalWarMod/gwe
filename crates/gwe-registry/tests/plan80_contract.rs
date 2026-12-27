//! Plan 80A (P0): observable facts of the `EventBus` delivery contract.
//!
//! These tests do not fix the defects of plan 80 (B1/B2) — they pin the
//! behaviour of the current code so the 80C changes become visible:
//!
//! * B1 — `once` is detached by `remove_once` *after* the delivery loop, so a
//!   nested emit inside the handler still calls it (the `once` handler fires
//!   twice).
//! * B2 — the listener list is a snapshot cloned before the loop: a listener
//!   removed by an earlier one still receives the emit in flight, and a
//!   listener's last `Arc` can drop inside the loop, where a panicking `Drop`
//!   escapes the per-handler `catch_unwind` and stops the remaining listeners.
//!
//! When 80C lands, the assertions marked `plan 80 B1/B2` flip.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use gwe_registry::{
    AddonId, EventBus, EventFlags, EventName, EventReply, EventSchema, Owner, SubOptions,
    SubscriptionId,
};

const EVENT: &str = "plan80.contract";

fn owner(name: &str) -> Owner {
    Owner::addon(AddonId::parse(name).unwrap())
}

fn bus() -> Arc<EventBus> {
    let bus = Arc::new(EventBus::new());
    bus.declare(EventSchema::new(EventName::parse(EVENT).unwrap()).with_flags(EventFlags::EMPTY))
        .unwrap();
    bus
}

#[test]
fn plan80a_once_is_detached_after_the_loop_so_a_nested_emit_calls_it_twice() {
    let bus = bus();
    let calls = Arc::new(AtomicUsize::new(0));
    let calls2 = Arc::clone(&calls);
    let weak = Arc::downgrade(&bus);
    bus.subscribe_named(
        EVENT,
        owner("demo"),
        SubOptions::default().once(),
        Arc::new(move |_| {
            if calls2.fetch_add(1, Ordering::SeqCst) == 0 {
                // Nested emit from inside the `once` handler: the subscription
                // is still registered (`remove_once` runs after the loop).
                weak.upgrade().unwrap().emit_named(EVENT, vec![]).unwrap();
            }
            EventReply::Continue
        }),
    )
    .unwrap();
    bus.emit_named(EVENT, vec![]).unwrap();
    // plan 80 B1: the `once` handler ran twice (80C takes the call right
    // before the listener runs).
    assert_eq!(
        calls.load(Ordering::SeqCst),
        2,
        "once fires twice on a nested emit today"
    );
    // The subscription itself is gone after the outer emit.
    assert_eq!(bus.subscriber_count(), 0);
}

#[test]
fn plan80a_listener_snapshot_calls_a_listener_removed_by_an_earlier_one() {
    let bus = bus();
    let log = Arc::new(Mutex::new(Vec::<&'static str>::new()));
    let log_victim = Arc::clone(&log);
    let victim = bus
        .subscribe_named(
            EVENT,
            owner("victim"),
            SubOptions::new().with_priority(0),
            Arc::new(move |_| {
                log_victim.lock().unwrap().push("victim");
                EventReply::Continue
            }),
        )
        .unwrap();
    let removed = Arc::new(AtomicUsize::new(0));
    let removed2 = Arc::clone(&removed);
    let log_remover = Arc::clone(&log);
    let bus2 = Arc::clone(&bus);
    bus.subscribe_named(
        EVENT,
        owner("remover"),
        SubOptions::new().with_priority(10),
        Arc::new(move |_| {
            if bus2.unsubscribe(victim) {
                removed2.fetch_add(1, Ordering::SeqCst);
            }
            log_remover.lock().unwrap().push("remover");
            EventReply::Continue
        }),
    )
    .unwrap();
    assert_eq!(bus.subscriber_count(), 2);
    bus.emit_named(EVENT, vec![]).unwrap();
    assert_eq!(removed.load(Ordering::SeqCst), 1, "the victim was removed");
    // plan 80 B2: the snapshot cloned before the loop still delivers to the
    // listener that was just removed.
    assert_eq!(*log.lock().unwrap(), vec!["remover", "victim"]);
    assert_eq!(
        bus.subscriber_count(),
        1,
        "the removal is visible in the registry immediately"
    );
    log.lock().unwrap().clear();
    bus.emit_named(EVENT, vec![]).unwrap();
    assert_eq!(*log.lock().unwrap(), vec!["remover"]);
}

/// Listener payload whose destructor panics (plan 80 B2).
struct PanicOnDrop;

impl Drop for PanicOnDrop {
    fn drop(&mut self) {
        panic!("plan80a test destructor");
    }
}

#[test]
fn plan80a_last_listener_arc_drop_inside_the_loop_escapes_the_handler_guard() {
    let bus = bus();
    let weak = Arc::downgrade(&bus);
    let slot = Arc::new(Mutex::new(None::<SubscriptionId>));
    let slot2 = Arc::clone(&slot);
    let bomb = PanicOnDrop;
    let id = bus
        .subscribe_named(
            EVENT,
            owner("dropper"),
            SubOptions::new().with_priority(10),
            Arc::new(move |_| {
                // keep the payload alive inside the handler
                std::hint::black_box(&bomb);
                let id = slot2.lock().unwrap().take().unwrap();
                // Self-unsubscribe: the bus detaches and discards the listener,
                // but the snapshot of this emit still owns one `Arc`, and this
                // loop iteration owns the last one.
                weak.upgrade().unwrap().unsubscribe(id);
                EventReply::Continue
            }),
        )
        .unwrap();
    *slot.lock().unwrap() = Some(id);
    let tail = Arc::new(AtomicUsize::new(0));
    let tail2 = Arc::clone(&tail);
    bus.subscribe_named(
        EVENT,
        owner("tail"),
        SubOptions::new().with_priority(0),
        Arc::new(move |_| {
            tail2.fetch_add(1, Ordering::SeqCst);
            EventReply::Continue
        }),
    )
    .unwrap();

    let panicked = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let _ = bus.emit_named(EVENT, vec![]);
    }))
    .is_err();
    // plan 80 B2: the destructor runs when the loop iteration ends — outside
    // the `catch_unwind` around the handler body.
    assert!(panicked, "the destructor panic escapes emit_named");
    assert_eq!(
        bus.error_count(),
        0,
        "the bus did not isolate the destructor panic"
    );
    assert_eq!(
        tail.load(Ordering::SeqCst),
        0,
        "the remaining listener of the same emit is never called"
    );
}
