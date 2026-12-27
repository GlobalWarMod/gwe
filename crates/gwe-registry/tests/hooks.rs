use std::sync::Arc;

use gwe_registry::{
    AddonId, HookError, HookFn, HookKind, HookOutcome, HookRegistry, Owner, Value,
};

fn owner(name: &str) -> Owner {
    Owner::addon(AddonId::parse(name).unwrap())
}

#[test]
fn empty_registry_calls_original_and_reports_zero() {
    let reg = HookRegistry::new();
    assert!(reg.is_empty());
    assert_eq!(reg.hook_count(), 0);
    let mut args = Value::Int(1);
    let mut original = |a: &mut Value| a.clone();
    let run = reg.run("on_damage_calc", &mut args, &mut original);
    assert_eq!(run.result, Value::Int(1));
    assert_eq!(run.ran, 0);
    assert_eq!(run.errors, 0);
    assert!(!run.cancelled);
    assert!(!run.used_replace);
    assert!(run.conflicts.is_empty());
    assert!(!reg.has_hooks("on_damage_calc"));
}

#[test]
fn before_hook_mutates_arguments() {
    let reg = HookRegistry::new();
    reg.register(
        "on_damage_calc",
        HookKind::Before,
        0,
        owner("demo"),
        0,
        HookFn::before(|args| {
            if let Value::Int(amount) = args {
                *amount *= 2;
            }
            HookOutcome::Continue
        }),
    )
    .unwrap();
    let mut args = Value::Int(5);
    let mut original = |a: &mut Value| a.clone();
    let run = reg.run("on_damage_calc", &mut args, &mut original);
    assert_eq!(run.result, Value::Int(10));
    assert_eq!(args, Value::Int(10));
    assert_eq!(run.ran, 1);
    assert!(reg.has_hooks("on_damage_calc"));
    assert!(!reg.has_hooks("other.point"));
}

#[test]
fn before_hooks_run_by_priority_rank_and_seq() {
    let reg = HookRegistry::new();
    let add = |name: &'static str, priority: i32, rank: u16, who: &str| {
        reg.register(
            "p",
            HookKind::Before,
            priority,
            owner(who),
            rank,
            HookFn::before(move |args| {
                if let Value::List(items) = args {
                    items.push(Value::Str(name.to_string()));
                }
                HookOutcome::Continue
            }),
        )
        .unwrap();
    };
    add("low", 0, 0, "demo");
    add("high", 10, 0, "demo");
    add("ranked", 10, 5, "demo");
    add("first", 10, 5, "demo");
    let mut args = Value::List(vec![]);
    let mut original = |a: &mut Value| a.clone();
    let run = reg.run("p", &mut args, &mut original);
    assert_eq!(
        run.result,
        Value::List(vec![
            Value::Str("ranked".into()),
            Value::Str("first".into()),
            Value::Str("high".into()),
            Value::Str("low".into()),
        ])
    );
    assert_eq!(run.ran, 4);
    let infos = reg.hooks("p");
    assert_eq!(infos.len(), 4);
    assert_eq!(infos[0].priority, 10);
    assert_eq!(infos[0].rank, 5);
}

#[test]
fn before_cancel_skips_base_and_after() {
    let reg = HookRegistry::new();
    reg.register(
        "p",
        HookKind::Before,
        10,
        owner("demo"),
        0,
        HookFn::before(|_| HookOutcome::Cancel),
    )
    .unwrap();
    reg.register(
        "p",
        HookKind::After,
        10,
        owner("demo"),
        0,
        HookFn::after(|_, _| HookOutcome::Value(Value::Int(777))),
    )
    .unwrap();
    let mut args = Value::Int(1);
    let mut base_called = false;
    let mut original = |_a: &mut Value| {
        base_called = true;
        Value::Int(42)
    };
    let run = reg.run("p", &mut args, &mut original);
    assert!(run.cancelled);
    assert!(!base_called);
    assert_eq!(run.result, Value::Null);
    assert_eq!(run.ran, 1);
}

#[test]
fn before_panic_is_isolated_and_restores_args() {
    let reg = HookRegistry::new();
    reg.register(
        "p",
        HookKind::Before,
        10,
        owner("bad"),
        0,
        HookFn::before(|args| {
            if let Value::Int(n) = args {
                *n = 999;
            }
            panic!("before boom");
        }),
    )
    .unwrap();
    reg.register(
        "p",
        HookKind::Before,
        0,
        owner("good"),
        0,
        HookFn::before(|args| {
            if let Value::Int(n) = args {
                *n += 1;
            }
            HookOutcome::Continue
        }),
    )
    .unwrap();
    let mut args = Value::Int(1);
    let mut original = |a: &mut Value| a.clone();
    let run = reg.run("p", &mut args, &mut original);
    assert_eq!(run.errors, 1);
    assert_eq!(run.ran, 1);
    assert_eq!(run.result, Value::Int(2));
    assert_eq!(reg.error_count(), 1);
}

#[test]
fn after_hook_rewrites_result_and_runs_in_order() {
    let reg = HookRegistry::new();
    reg.register(
        "p",
        HookKind::After,
        10,
        owner("demo"),
        0,
        HookFn::after(|_, result| {
            if let Value::Int(n) = result {
                *n *= 2;
            }
            HookOutcome::Continue
        }),
    )
    .unwrap();
    reg.register(
        "p",
        HookKind::After,
        0,
        owner("demo"),
        0,
        HookFn::after(|_, result| {
            if let Value::Int(n) = result {
                *n += 1;
            }
            HookOutcome::Continue
        }),
    )
    .unwrap();
    let mut args = Value::Null;
    let mut original = |_a: &mut Value| Value::Int(10);
    let run = reg.run("p", &mut args, &mut original);
    assert_eq!(run.result, Value::Int(21));
    assert_eq!(run.ran, 2);
}

#[test]
fn after_value_outcome_replaces_result() {
    let reg = HookRegistry::new();
    reg.register(
        "p",
        HookKind::After,
        0,
        owner("demo"),
        0,
        HookFn::after(|_, _| HookOutcome::Value(Value::Str("replaced".into()))),
    )
    .unwrap();
    let mut args = Value::Null;
    let mut original = |_a: &mut Value| Value::Int(1);
    let run = reg.run("p", &mut args, &mut original);
    assert_eq!(run.result, Value::Str("replaced".into()));
}

#[test]
fn after_cancel_keeps_result_and_stops_chain() {
    let reg = HookRegistry::new();
    reg.register(
        "p",
        HookKind::After,
        10,
        owner("demo"),
        0,
        HookFn::after(|_, _| HookOutcome::Cancel),
    )
    .unwrap();
    reg.register(
        "p",
        HookKind::After,
        0,
        owner("demo"),
        0,
        HookFn::after(|_, _| HookOutcome::Value(Value::Int(0))),
    )
    .unwrap();
    let mut args = Value::Null;
    let mut original = |_a: &mut Value| Value::Int(5);
    let run = reg.run("p", &mut args, &mut original);
    assert!(run.cancelled);
    assert_eq!(run.result, Value::Int(5));
    assert_eq!(run.ran, 1);
}

#[test]
fn after_panic_is_isolated_and_restores_result() {
    let reg = HookRegistry::new();
    reg.register(
        "p",
        HookKind::After,
        10,
        owner("bad"),
        0,
        HookFn::after(|_, result| {
            if let Value::Int(n) = result {
                *n = 100;
            }
            panic!("after boom");
        }),
    )
    .unwrap();
    reg.register(
        "p",
        HookKind::After,
        0,
        owner("good"),
        0,
        HookFn::after(|_, result| {
            if let Value::Int(n) = result {
                *n += 1;
            }
            HookOutcome::Continue
        }),
    )
    .unwrap();
    let mut args = Value::Null;
    let mut original = |_a: &mut Value| Value::Int(5);
    let run = reg.run("p", &mut args, &mut original);
    assert_eq!(run.errors, 1);
    assert_eq!(run.result, Value::Int(6));
    assert_eq!(run.ran, 1);
}

#[test]
fn around_hook_wraps_the_base_call() {
    let reg = HookRegistry::new();
    reg.register(
        "p",
        HookKind::Around,
        0,
        owner("demo"),
        0,
        HookFn::around(|args, next| {
            if let Value::Int(n) = args {
                *n += 1;
            }
            let value = next(args);
            match value {
                Value::Int(n) => HookOutcome::Value(Value::Int(n * 10)),
                other => HookOutcome::Value(other),
            }
        }),
    )
    .unwrap();
    let mut args = Value::Int(1);
    let mut original = |a: &mut Value| a.clone();
    let run = reg.run("p", &mut args, &mut original);
    assert_eq!(run.result, Value::Int(20));
    assert_eq!(run.ran, 1);
}

#[test]
fn around_hook_can_skip_next() {
    let reg = HookRegistry::new();
    reg.register(
        "p",
        HookKind::Around,
        10,
        owner("demo"),
        0,
        HookFn::around(|_args, _next| HookOutcome::Value(Value::Int(-1))),
    )
    .unwrap();
    reg.register(
        "p",
        HookKind::Around,
        0,
        owner("demo"),
        0,
        HookFn::around(|_args, next| HookOutcome::Value(next(&mut Value::Null))),
    )
    .unwrap();
    let mut args = Value::Null;
    let mut base_called = false;
    let mut original = |_a: &mut Value| {
        base_called = true;
        Value::Int(1)
    };
    let run = reg.run("p", &mut args, &mut original);
    assert_eq!(run.result, Value::Int(-1));
    assert!(!base_called);
}

#[test]
fn around_nested_order_and_panic_fallback() {
    let reg = HookRegistry::new();
    reg.register(
        "p",
        HookKind::Around,
        10,
        owner("bad"),
        0,
        HookFn::around(|_args, _next| panic!("around boom")),
    )
    .unwrap();
    reg.register(
        "p",
        HookKind::Around,
        0,
        owner("good"),
        0,
        HookFn::around(|args, next| {
            let v = next(args);
            match v {
                Value::Int(n) => HookOutcome::Value(Value::Int(n + 1)),
                other => HookOutcome::Value(other),
            }
        }),
    )
    .unwrap();
    let mut args = Value::Null;
    let mut original = |_a: &mut Value| Value::Int(41);
    let run = reg.run("p", &mut args, &mut original);
    assert_eq!(run.result, Value::Int(42));
    assert_eq!(run.errors, 1);
    assert_eq!(run.ran, 1);
}

#[test]
fn replace_hook_replaces_original_implementation() {
    let reg = HookRegistry::new();
    reg.register(
        "p",
        HookKind::Replace,
        0,
        owner("demo"),
        0,
        HookFn::replace(|args| {
            if let Value::Int(n) = args {
                HookOutcome::Value(Value::Int(*n + 100))
            } else {
                HookOutcome::Continue
            }
        }),
    )
    .unwrap();
    let mut args = Value::Int(1);
    let mut base_called = false;
    let mut original = |_a: &mut Value| {
        base_called = true;
        Value::Int(0)
    };
    let run = reg.run("p", &mut args, &mut original);
    assert!(run.used_replace);
    assert!(!base_called);
    assert_eq!(run.result, Value::Int(101));
    assert_eq!(run.ran, 1);
}

#[test]
fn replace_conflict_keeps_highest_priority_and_reports_loser() {
    let reg = HookRegistry::new();
    let winner = reg
        .register(
            "p",
            HookKind::Replace,
            10,
            owner("alpha"),
            0,
            HookFn::replace(|_| HookOutcome::Value(Value::Int(1))),
        )
        .unwrap();
    let loser = reg
        .register(
            "p",
            HookKind::Replace,
            0,
            owner("beta"),
            0,
            HookFn::replace(|_| HookOutcome::Value(Value::Int(2))),
        )
        .unwrap();
    let mut args = Value::Null;
    let mut original = |_a: &mut Value| Value::Int(0);
    let run = reg.run("p", &mut args, &mut original);
    assert_eq!(run.result, Value::Int(1));
    assert_eq!(run.conflicts.len(), 1);
    assert_eq!(run.conflicts[0].winner, winner);
    assert_eq!(run.conflicts[0].loser, loser);
    assert_eq!(run.conflicts[0].winner_owner, owner("alpha"));
    assert_eq!(run.conflicts[0].loser_owner, owner("beta"));
    assert_eq!(run.conflicts[0].point, "p");
}

#[test]
fn replace_panic_falls_back_to_original() {
    let reg = HookRegistry::new();
    reg.register(
        "p",
        HookKind::Replace,
        0,
        owner("bad"),
        0,
        HookFn::replace(|_| panic!("replace boom")),
    )
    .unwrap();
    let mut args = Value::Null;
    let mut base_called = false;
    let mut original = |_a: &mut Value| {
        base_called = true;
        Value::Int(7)
    };
    let run = reg.run("p", &mut args, &mut original);
    assert!(base_called);
    assert_eq!(run.result, Value::Int(7));
    assert_eq!(run.errors, 1);
    assert_eq!(run.ran, 0);
}

#[test]
fn replace_continue_falls_back_to_original() {
    let reg = HookRegistry::new();
    reg.register(
        "p",
        HookKind::Replace,
        0,
        owner("demo"),
        0,
        HookFn::replace(|_| HookOutcome::Continue),
    )
    .unwrap();
    let mut args = Value::Null;
    let mut original = |_a: &mut Value| Value::Int(3);
    let run = reg.run("p", &mut args, &mut original);
    assert_eq!(run.result, Value::Int(3));
    assert!(run.used_replace);
    assert_eq!(run.ran, 1);
}

#[test]
fn before_around_after_order_around_sees_before_mutation() {
    let reg = HookRegistry::new();
    reg.register(
        "p",
        HookKind::Before,
        0,
        owner("demo"),
        0,
        HookFn::before(|args| {
            if let Value::Int(n) = args {
                *n += 1;
            }
            HookOutcome::Continue
        }),
    )
    .unwrap();
    reg.register(
        "p",
        HookKind::Around,
        0,
        owner("demo"),
        0,
        HookFn::around(|args, next| {
            let seen = args.clone();
            let v = next(args);
            match (seen, v) {
                (Value::Int(s), Value::Int(r)) => HookOutcome::Value(Value::Int(s * 100 + r)),
                (_, other) => HookOutcome::Value(other),
            }
        }),
    )
    .unwrap();
    reg.register(
        "p",
        HookKind::After,
        0,
        owner("demo"),
        0,
        HookFn::after(|_, result| {
            if let Value::Int(n) = result {
                *n += 1;
            }
            HookOutcome::Continue
        }),
    )
    .unwrap();
    let mut args = Value::Int(1);
    let mut original = |a: &mut Value| a.clone();
    let run = reg.run("p", &mut args, &mut original);
    // before: 1 -> 2; around sees 2, base returns 2 -> 2*100+2 = 202; after: 203
    assert_eq!(run.result, Value::Int(203));
    assert_eq!(run.ran, 3);
}

#[test]
fn unregister_is_idempotent_and_owner_cleanup_works() {
    let reg = HookRegistry::new();
    let alpha = reg
        .register(
            "p",
            HookKind::Before,
            0,
            owner("alpha"),
            0,
            HookFn::before(|_| HookOutcome::Continue),
        )
        .unwrap();
    let beta = reg
        .register(
            "p",
            HookKind::Before,
            0,
            owner("beta"),
            0,
            HookFn::before(|_| HookOutcome::Continue),
        )
        .unwrap();
    assert_eq!(reg.hook_count(), 2);
    assert!(reg.unregister(alpha));
    assert!(!reg.unregister(alpha));
    assert_eq!(reg.hook_count(), 1);
    let _ = beta;
    assert_eq!(reg.unregister_owner(&owner("beta")), 1);
    assert_eq!(reg.hook_count(), 0);
    assert!(reg.is_empty());
    assert_eq!(reg.unregister_owner(&owner("beta")), 0);
}

#[test]
fn register_validates_point_and_kind() {
    let reg = HookRegistry::new();
    let err = reg
        .register("", HookKind::Before, 0, owner("demo"), 0, HookFn::before(|_| HookOutcome::Continue))
        .unwrap_err();
    assert_eq!(err, HookError::InvalidPoint(String::new()));
    let err = reg
        .register(
            "bad point",
            HookKind::Before,
            0,
            owner("demo"),
            0,
            HookFn::before(|_| HookOutcome::Continue),
        )
        .unwrap_err();
    assert!(matches!(err, HookError::InvalidPoint(_)));
    let err = reg
        .register(
            "p",
            HookKind::After,
            0,
            owner("demo"),
            0,
            HookFn::before(|_| HookOutcome::Continue),
        )
        .unwrap_err();
    assert_eq!(
        err,
        HookError::KindMismatch {
            function: "before",
            requested: "after"
        }
    );
    assert!(HookKind::parse("around") == Some(HookKind::Around));
    assert!(HookKind::parse("replace") == Some(HookKind::Replace));
    assert!(HookKind::parse("nope").is_none());
    assert_eq!(HookKind::Before.name(), "before");
    assert_eq!(HookKind::After.name(), "after");
    assert_eq!(HookKind::Around.name(), "around");
    assert_eq!(HookKind::Replace.name(), "replace");
    assert!(HookError::InvalidPoint("x".into()).to_string().contains("invalid hook point"));
}

#[test]
fn point_counters_and_names() {
    let reg = HookRegistry::new();
    reg.register(
        "b.point",
        HookKind::Before,
        0,
        owner("demo"),
        0,
        HookFn::before(|_| HookOutcome::Continue),
    )
    .unwrap();
    reg.register(
        "a.point",
        HookKind::After,
        0,
        owner("demo"),
        0,
        HookFn::after(|_, _| HookOutcome::Continue),
    )
    .unwrap();
    assert_eq!(reg.point_count(), 2);
    assert_eq!(reg.point_names(), vec!["a.point".to_string(), "b.point".to_string()]);
    assert_eq!(reg.hook_count(), 2);
    assert!(reg.has_hooks("a.point"));
    assert!(reg.hooks("missing").is_empty());
    let arc = Arc::new(reg);
    let handle = arc.hook_handle(reg_id(&arc, "a.point"));
    assert_eq!(handle.is_released(), false);
    drop(handle);
    assert_eq!(arc.hook_count(), 1);
}

fn reg_id(reg: &HookRegistry, point: &str) -> gwe_registry::HookId {
    reg.hooks(point)[0].id
}

// ---- Plan 82 R3: side-effect counter and one-shot `next` ----

/// Runs the hook point with an original that counts its calls (the side effect)
/// and returns its result plus the number of original calls.
fn count_original(
    reg: &HookRegistry,
    point: &str,
    args: Value,
    mut result_from: impl FnMut(&Value) -> Value,
) -> (gwe_registry::HookRun, usize) {
    let calls = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let counter = std::sync::Arc::clone(&calls);
    let mut args = args;
    let mut original = |a: &mut Value| {
        let n = counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1;
        *a = Value::Int(n as i64);
        result_from(a)
    };
    let run = reg.run(point, &mut args, &mut original);
    (run, calls.load(std::sync::atomic::Ordering::SeqCst))
}

#[test]
fn around_success_calls_original_once() {
    let reg = HookRegistry::new();
    reg.register(
        "p",
        HookKind::Around,
        0,
        owner("demo"),
        0,
        HookFn::around(|args, next| HookOutcome::Value(next(args))),
    )
    .unwrap();
    let (run, calls) = count_original(&reg, "p", Value::Int(0), |a| a.clone());
    assert_eq!(calls, 1);
    assert_eq!(run.errors, 0);
    assert_eq!(run.result, Value::Int(1));
    assert_eq!(run.ran, 1);
}

#[test]
fn nested_around_hooks_call_original_once() {
    let reg = HookRegistry::new();
    for (priority, name) in [(10, "outer"), (0, "inner")] {
        reg.register(
            "p",
            HookKind::Around,
            priority,
            owner("demo"),
            0,
            HookFn::around(move |args, next| {
                let value = next(args);
                match (name, value) {
                    ("outer", Value::Int(n)) => HookOutcome::Value(Value::Int(n + 100)),
                    (_, other) => HookOutcome::Value(other),
                }
            }),
        )
        .unwrap();
    }
    let (run, calls) = count_original(&reg, "p", Value::Int(0), |a| a.clone());
    assert_eq!(calls, 1);
    assert_eq!(run.errors, 0);
    assert_eq!(run.ran, 2);
    assert_eq!(run.result, Value::Int(101));
}

#[test]
fn around_continue_without_next_runs_original_once() {
    let reg = HookRegistry::new();
    reg.register(
        "p",
        HookKind::Around,
        0,
        owner("demo"),
        0,
        HookFn::around(|_args, _next| HookOutcome::Continue),
    )
    .unwrap();
    let (run, calls) = count_original(&reg, "p", Value::Int(0), |a| a.clone());
    assert_eq!(calls, 1);
    assert_eq!(run.errors, 0);
    assert_eq!(run.result, Value::Int(1));
}

#[test]
fn around_continue_after_next_returns_saved_result_and_keeps_passed_args() {
    let reg = HookRegistry::new();
    reg.register(
        "p",
        HookKind::Around,
        0,
        owner("demo"),
        0,
        HookFn::around(|args, next| {
            *args = Value::Int(5);
            let value = next(args);
            // After `next`, `args` holds the actually passed arguments and the
            // value is the one produced by the single continuation.
            match (args.clone(), value) {
                (Value::Int(seen), Value::Int(result)) if seen == 5 && result == 10 => {
                    HookOutcome::Continue
                }
                _ => HookOutcome::Value(Value::Null),
            }
        }),
    )
    .unwrap();
    let mut args = Value::Int(0);
    let mut original = |a: &mut Value| match a {
        Value::Int(n) => Value::Int(*n * 2),
        other => other.clone(),
    };
    let run = reg.run("p", &mut args, &mut original);
    assert_eq!(run.result, Value::Int(10));
    assert_eq!(run.errors, 0);
    assert_eq!(run.ran, 1);
}

#[test]
fn around_panic_before_next_runs_original_once() {
    let reg = HookRegistry::new();
    reg.register(
        "p",
        HookKind::Around,
        0,
        owner("bad"),
        0,
        HookFn::around(|_args, _next| panic!("before next")),
    )
    .unwrap();
    let (run, calls) = count_original(&reg, "p", Value::Int(0), |a| a.clone());
    assert_eq!(calls, 1);
    assert_eq!(run.errors, 1);
    assert_eq!(reg.error_count(), 1);
    assert_eq!(run.result, Value::Int(1));
}

#[test]
fn around_panic_after_next_does_not_repeat_original() {
    // Reproducer plan 82 §3: panic after a successful `next` used to call the
    // original implementation a second time.
    let reg = HookRegistry::new();
    reg.register(
        "p",
        HookKind::Around,
        0,
        owner("bad"),
        0,
        HookFn::around(|args, next| {
            let _ = next(args);
            panic!("after next")
        }),
    )
    .unwrap();
    let (run, calls) = count_original(&reg, "p", Value::Int(0), |a| a.clone());
    assert_eq!(calls, 1, "the side effect must run at most once");
    assert_eq!(run.errors, 1);
    assert_eq!(reg.error_count(), 1);
    assert_eq!(run.result, Value::Int(1), "the completed result is kept");
}

#[test]
fn around_second_next_is_rejected_and_original_runs_once() {
    // Reproducer plan 82 §3: an Around hook calling `next` twice used to run
    // the original implementation twice.
    let reg = HookRegistry::new();
    reg.register(
        "p",
        HookKind::Around,
        0,
        owner("demo"),
        0,
        HookFn::around(|args, next| {
            let _first = next(args);
            let second = next(args);
            HookOutcome::Value(second)
        }),
    )
    .unwrap();
    let (run, calls) = count_original(&reg, "p", Value::Int(0), |a| a.clone());
    assert_eq!(calls, 1, "the second next must not re-run the original");
    assert_eq!(run.errors, 1, "the repeated next is reported as an error");
    assert_eq!(reg.error_count(), 1);
    assert_eq!(run.result, Value::Int(1), "the first saved result is kept");
}

#[test]
fn original_panic_propagates_through_around_without_retry() {
    let calls = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let reg = HookRegistry::new();
    reg.register(
        "p",
        HookKind::Around,
        0,
        owner("demo"),
        0,
        HookFn::around(|args, next| HookOutcome::Value(next(args))),
    )
    .unwrap();
    let counter = std::sync::Arc::clone(&calls);
    let mut args = Value::Int(0);
    let mut original = |_a: &mut Value| -> Value {
        counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        panic!("original failure")
    };
    let panicked = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let _ = reg.run("p", &mut args, &mut original);
    }))
    .is_err();
    assert!(panicked, "the original panic must reach the caller");
    assert_eq!(
        calls.load(std::sync::atomic::Ordering::SeqCst),
        1,
        "the original is not retried"
    );
    assert_eq!(
        reg.error_count(),
        0,
        "the original panic is not counted as a hook error"
    );
}

#[test]
fn replace_cancel_marks_cancelled_and_skips_after() {
    let reg = HookRegistry::new();
    reg.register(
        "p",
        HookKind::Replace,
        0,
        owner("demo"),
        0,
        HookFn::replace(|_| HookOutcome::Cancel),
    )
    .unwrap();
    let after_calls = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let after_counter = std::sync::Arc::clone(&after_calls);
    reg.register(
        "p",
        HookKind::After,
        0,
        owner("demo"),
        0,
        HookFn::after(move |_, result| {
            after_counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            *result = Value::Int(999);
            HookOutcome::Continue
        }),
    )
    .unwrap();
    let (run, calls) = count_original(&reg, "p", Value::Int(0), |a| a.clone());
    assert_eq!(calls, 0, "Replace Cancel skips the original");
    assert!(run.cancelled);
    assert!(run.used_replace);
    assert_eq!(run.result, Value::Null);
    assert_eq!(run.ran, 1);
    assert_eq!(
        after_calls.load(std::sync::atomic::Ordering::SeqCst),
        0,
        "Cancel skips the After hooks"
    );
}

#[test]
fn around_cancel_after_next_keeps_saved_result_and_skips_after() {
    let reg = HookRegistry::new();
    reg.register(
        "p",
        HookKind::Around,
        0,
        owner("demo"),
        0,
        HookFn::around(|args, next| {
            let _ = next(args);
            HookOutcome::Cancel
        }),
    )
    .unwrap();
    let after_calls = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let after_counter = std::sync::Arc::clone(&after_calls);
    reg.register(
        "p",
        HookKind::After,
        0,
        owner("demo"),
        0,
        HookFn::after(move |_, _| {
            after_counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            HookOutcome::Continue
        }),
    )
    .unwrap();
    let (run, calls) = count_original(&reg, "p", Value::Int(0), |a| a.clone());
    assert_eq!(calls, 1);
    assert!(run.cancelled);
    assert_eq!(run.result, Value::Int(1));
    assert_eq!(after_calls.load(std::sync::atomic::Ordering::SeqCst), 0);
}

#[test]
fn nested_run_from_around_hook_runs_each_original_once() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Weak};

    let reg = Arc::new(HookRegistry::new());
    let weak: Weak<HookRegistry> = Arc::downgrade(&reg);
    let nested_calls = Arc::new(AtomicUsize::new(0));
    let nested_calls_hook = Arc::clone(&nested_calls);
    reg.register(
        "p",
        HookKind::Around,
        0,
        owner("demo"),
        0,
        HookFn::around(move |args, next| {
            if let Some(reg) = weak.upgrade() {
                if nested_calls_hook.fetch_add(1, Ordering::SeqCst) == 0 {
                    let mut inner = Value::Int(100);
                    let mut original = |a: &mut Value| a.clone();
                    let inner_run = reg.run("p", &mut inner, &mut original);
                    assert_eq!(inner_run.errors, 0);
                    assert_eq!(inner_run.result, Value::Int(100));
                }
            }
            HookOutcome::Value(next(args))
        }),
    )
    .unwrap();
    let original_calls = Arc::new(AtomicUsize::new(0));
    let counter = Arc::clone(&original_calls);
    let mut args = Value::Int(1);
    let mut original = |a: &mut Value| {
        let n = counter.fetch_add(1, Ordering::SeqCst) + 1;
        match a {
            Value::Int(v) => Value::Int(*v + n as i64),
            other => other.clone(),
        }
    };
    let run = reg.run("p", &mut args, &mut original);
    assert_eq!(run.errors, 0);
    assert_eq!(nested_calls.load(Ordering::SeqCst), 2, "outer + nested hook");
    assert_eq!(
        original_calls.load(Ordering::SeqCst),
        1,
        "the outer run calls its original exactly once"
    );
    assert_eq!(run.result, Value::Int(2));
}
