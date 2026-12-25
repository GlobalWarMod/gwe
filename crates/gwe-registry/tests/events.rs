use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use gwe_registry::{
    validate_event_name, AddonId, EventBus, EventError, EventFlags, EventName, EventReply,
    EventSchema, EventType, Owner, SubOptions, Value, MAX_EMIT_DEPTH,
};

fn owner(name: &str) -> Owner {
    Owner::addon(AddonId::parse(name).unwrap())
}

fn named_bus(event: &str, args: &[EventType], flags: EventFlags) -> EventBus {
    let bus = EventBus::new();
    let mut schema = EventSchema::new(EventName::parse(event).unwrap()).with_flags(flags);
    for ty in args {
        schema = schema.with_arg(*ty);
    }
    bus.declare(schema).unwrap();
    bus
}

#[test]
fn event_name_validation() {
    assert!(EventName::parse("actor.on_before_hit").is_ok());
    assert!(EventName::parse("addon:demo_addon.tick").is_ok());
    assert!(EventName::parse("a.b_c.d1").is_ok());
    assert_eq!(EventName::parse("nodot"), Err(EventError::InvalidName("nodot".into())));
    assert!(EventName::parse("").is_err());
    assert!(EventName::parse(".leading").is_err());
    assert!(EventName::parse("trailing.").is_err());
    assert!(EventName::parse("double..dot").is_err());
    assert!(EventName::parse("bad space.ev").is_err());
    assert!(EventName::parse("bad/char.ev").is_err());
    let longest = format!("a.{}", "b".repeat(126));
    assert!(EventName::parse(&longest).is_ok());
    assert!(EventName::parse(&format!("a.{}", "b".repeat(127))).is_err());
    assert!(validate_event_name("ok.name").is_ok());
    assert_eq!(EventName::parse("x.y").unwrap().to_string(), "x.y");
    assert_eq!(EventName::parse("x.y").unwrap().as_str(), "x.y");
}

#[test]
fn event_type_parse_and_matches() {
    for (name, ty) in [
        ("bool", EventType::Bool),
        ("int", EventType::Int),
        ("float", EventType::Float),
        ("str", EventType::Str),
        ("entity", EventType::Entity),
        ("object", EventType::Object),
        ("vec3", EventType::Vec3),
        ("table", EventType::Table),
        ("any", EventType::Any),
    ] {
        assert_eq!(EventType::parse(name), Some(ty));
        assert_eq!(ty.name(), name);
    }
    assert_eq!(EventType::parse("bogus"), None);
    assert!(EventType::Bool.matches(&Value::Bool(true)));
    assert!(!EventType::Bool.matches(&Value::Int(1)));
    assert!(EventType::Int.matches(&Value::Int(1)));
    assert!(EventType::Float.matches(&Value::Float(0.5)));
    assert!(EventType::Float.matches(&Value::Int(1)));
    assert!(EventType::Str.matches(&Value::Str("s".into())));
    assert!(EventType::Entity.matches(&Value::Int(7)));
    assert!(EventType::Object.matches(&Value::Int(7)));
    assert!(EventType::Vec3.matches(&Value::List(vec![Value::Float(0.0); 3])));
    assert!(!EventType::Vec3.matches(&Value::List(vec![Value::Float(0.0); 2])));
    assert!(EventType::Table.matches(&Value::Map(vec![])));
    assert!(EventType::Any.matches(&Value::Null));
}

#[test]
fn event_flags_combine_and_inspect() {
    let flags = EventFlags::HAS_RESULT.union(EventFlags::BATCH);
    assert_eq!(flags.bits(), 0b11);
    assert!(flags.has_result());
    assert!(flags.is_batched());
    assert!(!flags.is_critical());
    assert!(flags.contains(EventFlags::HAS_RESULT));
    assert_eq!(EventFlags::from_bits(0b100), EventFlags::CRITICAL);
    assert!(EventFlags::default().bits() == 0);
}

#[test]
fn declare_schema_and_query() {
    let bus = EventBus::new();
    let name = EventName::parse("actor.on_damage").unwrap();
    assert!(bus.schema("actor.on_damage").is_none());
    bus.declare(EventSchema::new(name.clone()).with_arg(EventType::Entity).with_arg(EventType::Float).with_result())
        .unwrap();
    let schema = bus.schema("actor.on_damage").unwrap();
    assert_eq!(schema.name, name);
    assert_eq!(schema.args, vec![EventType::Entity, EventType::Float]);
    assert!(schema.has_result());
    assert_eq!(bus.event_names(), vec!["actor.on_damage".to_string()]);
    assert!(bus.has_subscribers("actor.on_damage") == false);
}

#[test]
fn declare_same_schema_twice_ok_different_schema_errors() {
    let bus = EventBus::new();
    let schema = EventSchema::new(EventName::parse("a.b").unwrap()).with_arg(EventType::Int);
    bus.declare(schema.clone()).unwrap();
    bus.declare(schema.clone()).unwrap();
    let other = EventSchema::new(EventName::parse("a.b").unwrap()).with_arg(EventType::Str);
    let err = bus.declare(other).unwrap_err();
    assert!(matches!(err, EventError::AlreadyDeclared { .. }));
    assert!(err.to_string().contains("already declared"));
}

#[test]
fn subscribe_requires_declared_event() {
    let bus = EventBus::new();
    let err = bus
        .subscribe_named(
            "missing.event",
            owner("demo"),
            SubOptions::default(),
            Arc::new(|_| EventReply::Continue),
        )
        .unwrap_err();
    assert_eq!(err, EventError::NotDeclared("missing.event".into()));
}

#[test]
fn emit_validates_arg_count_and_type() {
    let bus = named_bus("actor.hit", &[EventType::Entity, EventType::Float], EventFlags::EMPTY);
    let err = bus.emit_named("actor.hit", vec![Value::Int(1)]).unwrap_err();
    assert_eq!(
        err,
        EventError::ArgCount {
            name: "actor.hit".into(),
            expected: 2,
            found: 1
        }
    );
    let err = bus
        .emit_named("actor.hit", vec![Value::Str("x".into()), Value::Float(1.0)])
        .unwrap_err();
    assert_eq!(
        err,
        EventError::ArgType {
            name: "actor.hit".into(),
            index: 0,
            expected: "entity",
            found: "string"
        }
    );
    assert!(bus.emit_named("actor.hit", vec![Value::Int(1), Value::Float(2.5)]).is_ok());
    assert_eq!(
        bus.emit_named("not.declared", vec![]).unwrap_err(),
        EventError::NotDeclared("not.declared".into())
    );
}

#[test]
fn delivery_order_is_priority_rank_then_seq() {
    let bus = named_bus("test.order", &[], EventFlags::EMPTY);
    let log = Arc::new(Mutex::new(Vec::<&'static str>::new()));
    let mut subs = Vec::new();
    let mut add = |name: &'static str, opts: SubOptions| {
        let log = Arc::clone(&log);
        subs.push(
            bus.subscribe_named(
                "test.order",
                owner("demo"),
                opts,
                Arc::new(move |_| {
                    log.lock().unwrap().push(name);
                    EventReply::Continue
                }),
            )
            .unwrap(),
        );
    };
    add("low", SubOptions::new().with_priority(0));
    add("high", SubOptions::new().with_priority(10));
    add("ranked", SubOptions::new().with_priority(10).with_rank(5));
    add("first", SubOptions::new().with_priority(10).with_rank(5));
    let reply = bus.emit_named("test.order", vec![]).unwrap();
    assert_eq!(reply, EventReply::Continue);
    assert_eq!(
        *log.lock().unwrap(),
        vec!["ranked", "first", "high", "low"]
    );
    assert_eq!(bus.subscriber_count(), 4);
    assert!(subs.len() == 4);
    assert!(bus.has_subscribers("test.order"));
}

#[test]
fn cancel_stops_delivery() {
    let bus = named_bus("test.cancel", &[], EventFlags::EMPTY);
    let log = Arc::new(Mutex::new(Vec::<&'static str>::new()));
    let log1 = Arc::clone(&log);
    bus.subscribe_named(
        "test.cancel",
        owner("demo"),
        SubOptions::new().with_priority(10),
        Arc::new(move |_| {
            log1.lock().unwrap().push("canceller");
            EventReply::Cancel
        }),
    )
    .unwrap();
    let log2 = Arc::clone(&log);
    bus.subscribe_named(
        "test.cancel",
        owner("demo"),
        SubOptions::new().with_priority(0),
        Arc::new(move |_| {
            log2.lock().unwrap().push("never");
            EventReply::Continue
        }),
    )
    .unwrap();
    assert_eq!(bus.emit_named("test.cancel", vec![]).unwrap(), EventReply::Cancel);
    assert_eq!(*log.lock().unwrap(), vec!["canceller"]);
}

#[test]
fn first_replace_wins_and_delivery_continues() {
    let bus = named_bus("test.result", &[], EventFlags::HAS_RESULT);
    let called = Arc::new(AtomicUsize::new(0));
    let called2 = Arc::clone(&called);
    bus.subscribe_named(
        "test.result",
        owner("demo"),
        SubOptions::new().with_priority(10),
        Arc::new(move |_| {
            called2.fetch_add(1, Ordering::SeqCst);
            EventReply::Replace(Value::Int(1))
        }),
    )
    .unwrap();
    let called3 = Arc::clone(&called);
    bus.subscribe_named(
        "test.result",
        owner("demo"),
        SubOptions::new().with_priority(0),
        Arc::new(move |_| {
            called3.fetch_add(1, Ordering::SeqCst);
            EventReply::Replace(Value::Int(2))
        }),
    )
    .unwrap();
    let reply = bus.emit_named("test.result", vec![]).unwrap();
    assert_eq!(reply, EventReply::Replace(Value::Int(1)));
    assert_eq!(called.load(Ordering::SeqCst), 2);
}

#[test]
fn handler_panic_is_isolated_and_counted() {
    let bus = named_bus("test.panic", &[], EventFlags::EMPTY);
    bus.subscribe_named(
        "test.panic",
        owner("bad"),
        SubOptions::new().with_priority(10),
        Arc::new(|_| panic!("boom")),
    )
    .unwrap();
    let ok = Arc::new(AtomicUsize::new(0));
    let ok2 = Arc::clone(&ok);
    bus.subscribe_named(
        "test.panic",
        owner("good"),
        SubOptions::new().with_priority(0),
        Arc::new(move |_| {
            ok2.fetch_add(1, Ordering::SeqCst);
            EventReply::Continue
        }),
    )
    .unwrap();
    let reply = bus.emit_named("test.panic", vec![]).unwrap();
    assert_eq!(reply, EventReply::Continue);
    assert_eq!(ok.load(Ordering::SeqCst), 1);
    assert_eq!(bus.error_count(), 1);
    assert_eq!(bus.subscriber_count(), 2);
}

#[test]
fn once_subscription_is_removed_after_emit() {
    let bus = named_bus("test.once", &[], EventFlags::EMPTY);
    let count = Arc::new(AtomicUsize::new(0));
    let count2 = Arc::clone(&count);
    bus.subscribe_named(
        "test.once",
        owner("demo"),
        SubOptions::new().once(),
        Arc::new(move |_| {
            count2.fetch_add(1, Ordering::SeqCst);
            EventReply::Continue
        }),
    )
    .unwrap();
    bus.emit_named("test.once", vec![]).unwrap();
    bus.emit_named("test.once", vec![]).unwrap();
    assert_eq!(count.load(Ordering::SeqCst), 1);
    assert_eq!(bus.subscriber_count(), 0);
    assert!(!bus.has_subscribers("test.once"));
}

#[test]
fn unsubscribe_by_id_is_idempotent_and_owner_cleanup_works() {
    let bus = named_bus("test.sub", &[], EventFlags::EMPTY);
    let id_a = bus
        .subscribe_named(
            "test.sub",
            owner("alpha"),
            SubOptions::default(),
            Arc::new(|_| EventReply::Continue),
        )
        .unwrap();
    let _id_b = bus
        .subscribe_named(
            "test.sub",
            owner("beta"),
            SubOptions::default(),
            Arc::new(|_| EventReply::Continue),
        )
        .unwrap();
    let _id_a2 = bus
        .subscribe_named(
            "test.sub",
            owner("alpha"),
            SubOptions::default(),
            Arc::new(|_| EventReply::Continue),
        )
        .unwrap();
    assert!(bus.unsubscribe(id_a));
    assert!(!bus.unsubscribe(id_a));
    assert_eq!(bus.subscriber_count(), 2);
    assert_eq!(bus.unsubscribe_owner(&owner("alpha")), 1);
    assert_eq!(bus.unsubscribe_owner(&owner("alpha")), 0);
    assert_eq!(bus.subscriber_count(), 1);
}

#[derive(Clone, Debug, PartialEq)]
struct DamageEvent {
    amount: f64,
}

#[test]
fn typed_events_deliver_and_fast_path_is_empty() {
    let bus = EventBus::new();
    assert_eq!(bus.emit_typed(&DamageEvent { amount: 1.0 }).unwrap(), EventReply::Continue);
    assert!(!bus.has_typed_subscribers::<DamageEvent>());
    let seen = Arc::new(Mutex::new(Vec::<f64>::new()));
    let seen2 = Arc::clone(&seen);
    let sub = bus.subscribe_typed::<DamageEvent>(
        owner("demo"),
        SubOptions::default(),
        Arc::new(move |ev| {
            seen2.lock().unwrap().push(ev.amount);
            EventReply::Continue
        }),
    );
    assert!(bus.has_typed_subscribers::<DamageEvent>());
    assert_eq!(bus.subscriber_count(), 1);
    bus.emit_typed(&DamageEvent { amount: 2.5 }).unwrap();
    assert_eq!(*seen.lock().unwrap(), vec![2.5]);
    assert!(bus.unsubscribe(sub));
    assert!(!bus.has_typed_subscribers::<DamageEvent>());
    bus.emit_typed(&DamageEvent { amount: 9.0 }).unwrap();
    assert_eq!(*seen.lock().unwrap(), vec![2.5]);
}

#[test]
fn typed_event_order_cancel_and_once() {
    let bus = EventBus::new();
    let log = Arc::new(Mutex::new(Vec::<&'static str>::new()));
    let log1 = Arc::clone(&log);
    bus.subscribe_typed::<DamageEvent>(
        owner("demo"),
        SubOptions::new().with_priority(1),
        Arc::new(move |ev| {
            log1.lock().unwrap().push("high");
            if ev.amount == 1.0 {
                EventReply::Cancel
            } else {
                EventReply::Continue
            }
        }),
    );
    let log2 = Arc::clone(&log);
    bus.subscribe_typed::<DamageEvent>(
        owner("demo"),
        SubOptions::new().with_priority(0).once(),
        Arc::new(move |_| {
            log2.lock().unwrap().push("low");
            EventReply::Continue
        }),
    );
    assert_eq!(bus.emit_typed(&DamageEvent { amount: 1.0 }).unwrap(), EventReply::Cancel);
    assert_eq!(*log.lock().unwrap(), vec!["high"]);
    // The once subscriber was not delivered (cancel stopped before it) and is
    // still registered.
    assert_eq!(bus.subscriber_count(), 2);
    assert_eq!(bus.emit_typed(&DamageEvent { amount: 2.0 }).unwrap(), EventReply::Continue);
    assert_eq!(*log.lock().unwrap(), vec!["high", "high", "low"]);
    // Now the once subscriber has been delivered and removed.
    assert_eq!(bus.subscriber_count(), 1);
    bus.emit_typed(&DamageEvent { amount: 3.0 }).unwrap();
    assert_eq!(*log.lock().unwrap(), vec!["high", "high", "low", "high"]);
}

#[test]
fn typed_handler_panic_isolated() {
    let bus = EventBus::new();
    bus.subscribe_typed::<DamageEvent>(
        owner("bad"),
        SubOptions::new().with_priority(10),
        Arc::new(|_| panic!("typed boom")),
    );
    let ok = Arc::new(AtomicUsize::new(0));
    let ok2 = Arc::clone(&ok);
    bus.subscribe_typed::<DamageEvent>(
        owner("good"),
        SubOptions::new(),
        Arc::new(move |_| {
            ok2.fetch_add(1, Ordering::SeqCst);
            EventReply::Continue
        }),
    );
    let reply = bus.emit_typed(&DamageEvent { amount: 1.0 }).unwrap();
    assert_eq!(reply, EventReply::Continue);
    assert_eq!(ok.load(Ordering::SeqCst), 1);
    assert_eq!(bus.error_count(), 1);
}

#[test]
fn nested_emit_works_and_deep_recursion_is_limited() {
    let bus = Arc::new(EventBus::new());
    bus.declare(EventSchema::new(EventName::parse("test.a").unwrap())).unwrap();
    bus.declare(EventSchema::new(EventName::parse("test.b").unwrap())).unwrap();
    let ok = Arc::new(AtomicUsize::new(0));
    let ok2 = Arc::clone(&ok);
    bus.subscribe_named(
        "test.b",
        owner("demo"),
        SubOptions::default(),
        Arc::new(move |_| {
            ok2.fetch_add(1, Ordering::SeqCst);
            EventReply::Continue
        }),
    )
    .unwrap();
    let bus2 = Arc::clone(&bus);
    bus.subscribe_named(
        "test.a",
        owner("demo"),
        SubOptions::default(),
        Arc::new(move |_| {
            bus2.emit_named("test.b", vec![]).unwrap();
            EventReply::Continue
        }),
    )
    .unwrap();
    bus.emit_named("test.a", vec![]).unwrap();
    assert_eq!(ok.load(Ordering::SeqCst), 1);

    // Recursion limit: 8 nested emits are allowed, the 9th fails.
    let bus = Arc::new(EventBus::new());
    bus.declare(EventSchema::new(EventName::parse("test.loop").unwrap())).unwrap();
    let last_error = Arc::new(Mutex::new(None::<EventError>));
    let last_error2 = Arc::clone(&last_error);
    let bus2 = Arc::clone(&bus);
    bus.subscribe_named(
        "test.loop",
        owner("demo"),
        SubOptions::default(),
        Arc::new(move |_| {
            if let Err(err) = bus2.emit_named("test.loop", vec![]) {
                *last_error2.lock().unwrap() = Some(err);
            }
            EventReply::Continue
        }),
    )
    .unwrap();
    bus.emit_named("test.loop", vec![]).unwrap();
    assert_eq!(
        *last_error.lock().unwrap(),
        Some(EventError::RecursionLimit {
            limit: MAX_EMIT_DEPTH
        })
    );
}

#[test]
fn empty_bus_emit_named_returns_continue() {
    let bus = named_bus("test.empty", &[EventType::Int], EventFlags::EMPTY);
    assert!(!bus.has_subscribers("test.empty"));
    assert_eq!(bus.subscriber_count(), 0);
    let reply = bus.emit_named("test.empty", vec![Value::Int(1)]).unwrap();
    assert_eq!(reply, EventReply::Continue);
    let names = bus.event_names();
    assert_eq!(names, vec!["test.empty".to_string()]);
    let default: EventBus = EventBus::default();
    assert!(default.event_names().is_empty());
    assert_eq!(default.emit_typed(&7u32).unwrap(), EventReply::Continue);
}