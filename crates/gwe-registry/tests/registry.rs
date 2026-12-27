use gwe_registry::{
    AddonId, ConflictPolicy, ConflictResolution, Ctx, EntryState, Owner, PatchOp, PatchResult,
    Registry, RegistryError, RegisterOutcome, Value,
};

fn addon(name: &str) -> AddonId {
    AddonId::parse(name).unwrap()
}

fn ctx_addon(name: &str, rank: u16) -> Ctx {
    Ctx::addon(addon(name)).with_rank(rank)
}

fn items() -> Registry<String, Value> {
    Registry::new("items")
}

fn val(cost: i64) -> Value {
    Value::map([("cost", Value::Int(cost))])
}

#[test]
fn register_and_get() {
    let mut reg = items();
    let mut ctx = ctx_addon("demo", 0);
    assert!(reg.is_empty());
    assert_eq!(reg.len(), 0);
    let outcome = reg.register("flask".to_string(), val(50), &mut ctx).unwrap();
    assert_eq!(outcome, RegisterOutcome::Inserted);
    assert!(outcome.is_applied());
    assert!(!outcome.is_conflict());
    assert_eq!(reg.len(), 1);
    assert!(!reg.is_empty());
    assert!(reg.contains(&"flask".to_string()));
    assert_eq!(reg.get(&"flask".to_string()), Some(&val(50)));
    let entry = reg.get_entry(&"flask".to_string()).unwrap();
    assert_eq!(entry.id, "flask");
    assert_eq!(entry.owner, Owner::addon(addon("demo")));
    assert_eq!(entry.state, EntryState::Active);
    assert_eq!(entry.order.order, 0);
    assert_eq!(entry.order.seq, 1);
    assert_eq!(reg.get(&"missing".to_string()), None);
    assert_eq!(reg.name(), "items");
}

#[test]
fn register_same_owner_replaces_value() {
    let mut reg = items();
    let mut ctx = ctx_addon("demo", 0);
    reg.register("flask".to_string(), val(50), &mut ctx).unwrap();
    let outcome = reg.register("flask".to_string(), val(75), &mut ctx).unwrap();
    assert_eq!(outcome, RegisterOutcome::ReplacedSameOwner);
    assert!(!outcome.is_conflict());
    assert_eq!(reg.get(&"flask".to_string()), Some(&val(75)));
    assert!(reg.conflicts().is_empty());
    assert_eq!(reg.len(), 1);
}

#[test]
fn override_policy_replaces_foreign_entry_and_records_conflict() {
    let mut reg = items();
    let mut base = Ctx::base();
    let mut addon_ctx = ctx_addon("demo", 0);
    reg.register("flask".to_string(), val(50), &mut base).unwrap();
    let outcome = reg.register("flask".to_string(), val(60), &mut addon_ctx).unwrap();
    assert_eq!(outcome, RegisterOutcome::ReplacedConflict);
    assert!(outcome.is_conflict());
    assert_eq!(reg.get(&"flask".to_string()), Some(&val(60)));
    assert_eq!(
        reg.get_entry(&"flask".to_string()).unwrap().owner,
        Owner::addon(addon("demo"))
    );
    let conflicts = reg.conflicts();
    assert_eq!(conflicts.len(), 1);
    assert_eq!(conflicts[0].existing, Owner::Base);
    assert_eq!(conflicts[0].incoming, Owner::addon(addon("demo")));
    assert_eq!(conflicts[0].resolution, ConflictResolution::ReplacedExisting);
    assert_eq!(conflicts[0].key, "flask");
    assert_eq!(conflicts[0].registry, "items");
}

#[test]
fn deny_policy_rejects_foreign_duplicate() {
    let mut reg = Registry::with_policy("items", ConflictPolicy::Deny);
    let mut first = ctx_addon("alpha", 0);
    let mut second = ctx_addon("beta", 0);
    reg.register("flask".to_string(), val(50), &mut first).unwrap();
    let err = reg.register("flask".to_string(), val(60), &mut second).unwrap_err();
    match &err {
        RegistryError::Duplicate {
            registry,
            key,
            existing,
            incoming,
        } => {
            assert_eq!(registry, "items");
            assert_eq!(key, "flask");
            assert_eq!(existing, &Owner::addon(addon("alpha")));
            assert_eq!(incoming, &Owner::addon(addon("beta")));
        }
        other => panic!("unexpected error: {other:?}"),
    }
    assert_eq!(reg.get(&"flask".to_string()), Some(&val(50)));
    assert!(reg.conflicts().is_empty());
    assert!(err.to_string().contains("already owned"));
}

#[test]
fn keep_first_policy_keeps_existing_entry() {
    let mut reg = Registry::with_policy("items", ConflictPolicy::WarnAndKeepFirst);
    let mut first = ctx_addon("alpha", 0);
    let mut second = ctx_addon("beta", 1);
    reg.register("flask".to_string(), val(50), &mut first).unwrap();
    let outcome = reg.register("flask".to_string(), val(60), &mut second).unwrap();
    assert_eq!(outcome, RegisterOutcome::KeptExisting);
    assert!(outcome.is_conflict());
    assert!(!outcome.is_applied());
    assert_eq!(reg.get(&"flask".to_string()), Some(&val(50)));
    assert_eq!(reg.conflicts().len(), 1);
    assert_eq!(reg.conflicts()[0].resolution, ConflictResolution::KeptExisting);
}

#[test]
fn warn_and_replace_policy_behaves_like_override() {
    let mut reg = Registry::with_policy("items", ConflictPolicy::WarnAndReplace);
    assert_eq!(reg.policy(), ConflictPolicy::WarnAndReplace);
    let mut first = ctx_addon("alpha", 0);
    let mut second = Ctx::builtin("gw_items");
    reg.register("flask".to_string(), val(50), &mut first).unwrap();
    let outcome = reg.register("flask".to_string(), val(60), &mut second).unwrap();
    assert_eq!(outcome, RegisterOutcome::ReplacedConflict);
    assert_eq!(reg.get(&"flask".to_string()), Some(&val(60)));
    assert_eq!(reg.conflicts().len(), 1);
}

#[test]
fn default_policy_is_override() {
    let reg: Registry<String, i32> = Registry::new("r");
    assert_eq!(reg.policy(), ConflictPolicy::Override);
    let default: Registry<String, i32> = Registry::default();
    assert_eq!(default.name(), "");
    assert!(default.is_empty());
}

#[test]
fn remove_own_entry_and_version_bump() {
    let mut reg = items();
    let mut ctx = ctx_addon("demo", 0);
    reg.register("flask".to_string(), val(50), &mut ctx).unwrap();
    let v1 = reg.version();
    let removed = reg.remove(&"flask".to_string(), &ctx).unwrap().unwrap();
    assert_eq!(removed.id, "flask");
    assert!(reg.is_empty());
    assert!(reg.version() > v1);
    assert_eq!(reg.remove(&"flask".to_string(), &ctx).unwrap(), None);
}

#[test]
fn remove_foreign_entry_is_denied_for_addon() {
    let mut reg = items();
    let mut owner = ctx_addon("alpha", 0);
    let intruder = ctx_addon("beta", 0);
    reg.register("flask".to_string(), val(50), &mut owner).unwrap();
    let err = reg.remove(&"flask".to_string(), &intruder).unwrap_err();
    match &err {
        RegistryError::NotOwner { registry, key, owner, actor } => {
            assert_eq!(registry, "items");
            assert_eq!(key, "flask");
            assert_eq!(owner, &Owner::addon(addon("alpha")));
            assert_eq!(actor, &Owner::addon(addon("beta")));
        }
        other => panic!("unexpected error: {other:?}"),
    }
    assert!(err.to_string().contains("belongs to"));
    assert!(reg.contains(&"flask".to_string()));
}

#[test]
fn privileged_owner_may_remove_foreign_entries() {
    let mut reg = items();
    let mut owner = ctx_addon("alpha", 0);
    reg.register("flask".to_string(), val(50), &mut owner).unwrap();
    let base = Ctx::base();
    assert!(reg.remove(&"flask".to_string(), &base).unwrap().is_some());
    reg.register("flask".to_string(), val(50), &mut owner).unwrap();
    let builtin = Ctx::builtin("gw_items");
    assert!(reg.remove(&"flask".to_string(), &builtin).unwrap().is_some());
}

#[test]
fn remove_owner_drops_only_that_owner() {
    let mut reg = items();
    let mut alpha = ctx_addon("alpha", 0);
    let mut beta = ctx_addon("beta", 1);
    let mut base = Ctx::base();
    reg.register("a1".to_string(), val(1), &mut alpha).unwrap();
    reg.register("a2".to_string(), val(2), &mut alpha).unwrap();
    reg.register("b1".to_string(), val(3), &mut beta).unwrap();
    reg.register("base1".to_string(), val(4), &mut base).unwrap();
    let removed = reg.remove_owner(&Owner::addon(addon("alpha")));
    assert_eq!(removed, 2);
    assert!(!reg.contains(&"a1".to_string()));
    assert!(!reg.contains(&"a2".to_string()));
    assert!(reg.contains(&"b1".to_string()));
    assert!(reg.contains(&"base1".to_string()));
    assert_eq!(reg.get(&"b1".to_string()), Some(&val(3)));
    assert_eq!(reg.remove_owner(&Owner::addon(addon("alpha"))), 0);
}

#[test]
fn iteration_is_sorted_by_order_rank_and_seq() {
    let mut reg: Registry<String, i32> = Registry::new("passes");
    let mut low = ctx_addon("low", 0);
    let mut high = ctx_addon("high", 2);
    reg.register_ordered("late".to_string(), 1, 10, &mut low).unwrap();
    reg.register_ordered("early".to_string(), 2, -5, &mut low).unwrap();
    reg.register_ordered("ranked".to_string(), 3, 0, &mut high).unwrap();
    reg.register_ordered("seq_first".to_string(), 4, 0, &mut low).unwrap();
    reg.register_ordered("seq_second".to_string(), 4, 0, &mut low).unwrap();
    let ids: Vec<&str> = reg.iter().map(|(k, _)| k.as_str()).collect();
    assert_eq!(
        ids,
        vec!["early", "seq_first", "seq_second", "ranked", "late"]
    );
    let entries = reg.entries_sorted();
    assert_eq!(entries.len(), 5);
    assert_eq!(entries[2].order.seq, 4);
    assert_eq!(entries[3].order.rank, 2);
    assert_eq!(entries[3].order.seq, 1);
    assert_eq!(entries[4].order.order, 10);
}

#[test]
fn equal_order_is_tie_broken_by_key_string() {
    let mut reg: Registry<String, i32> = Registry::new("r");
    let mut ctx = ctx_addon("demo", 0);
    let mut ctx2 = ctx.clone();
    reg.register("zeta".to_string(), 1, &mut ctx).unwrap();
    reg.register("alpha".to_string(), 2, &mut ctx2).unwrap();
    let ids: Vec<&str> = reg.iter().map(|(k, _)| k.as_str()).collect();
    assert_eq!(ids, vec!["alpha", "zeta"]);
}

#[test]
fn snapshot_sorted_is_deterministic_clone() {
    let mut reg: Registry<String, i32> = Registry::new("r");
    let mut ctx = ctx_addon("demo", 0);
    reg.register_ordered("b".to_string(), 2, 1, &mut ctx).unwrap();
    reg.register_ordered("a".to_string(), 1, 2, &mut ctx).unwrap();
    let snap = reg.snapshot_sorted();
    assert_eq!(snap.len(), 2);
    assert_eq!(snap[0].0, "b");
    assert_eq!(snap[0].1.value, 2);
    assert_eq!(snap[1].0, "a");
    assert_eq!(snap[1].1.value, 1);
    let ids: Vec<String> = reg.iter().map(|(k, _)| k.clone()).collect();
    assert_eq!(ids, vec!["b".to_string(), "a".to_string()]);
}

#[test]
fn get_mut_does_not_bump_version() {
    let mut reg: Registry<String, i32> = Registry::new("r");
    let mut ctx = ctx_addon("demo", 0);
    reg.register("x".to_string(), 1, &mut ctx).unwrap();
    let v = reg.version();
    *reg.get_mut(&"x".to_string()).unwrap() = 42;
    assert_eq!(reg.get(&"x".to_string()), Some(&42));
    assert_eq!(reg.version(), v);
    assert!(reg.get_mut(&"missing".to_string()).is_none());
}

#[test]
fn version_bumps_on_every_change() {
    let mut reg = items();
    let mut ctx = ctx_addon("demo", 0);
    let v0 = reg.version();
    reg.register("a".to_string(), val(1), &mut ctx).unwrap();
    let v1 = reg.version();
    assert!(v1 > v0);
    reg.register("a".to_string(), val(2), &mut ctx).unwrap();
    let v2 = reg.version();
    assert!(v2 > v1);
    reg.remove(&"a".to_string(), &ctx).unwrap();
    assert!(reg.version() > v2);
}

#[test]
fn patch_sets_and_merges_record_value() {
    let mut reg = items();
    let mut owner = ctx_addon("demo", 0);
    reg.register(
        "flask".to_string(),
        Value::map([("cost", Value::Int(50)), ("weight", Value::Float(0.3))]),
        &mut owner,
    )
    .unwrap();
    let patch_ctx = ctx_addon("tuner", 0);
    let outcome = reg
        .patch(
            &"flask".to_string(),
            PatchOp::Merge(Value::map([("cost", Value::Int(150))])),
            &mut { patch_ctx.clone() },
        )
        .unwrap();
    assert!(!outcome.conflict);
    assert_eq!(outcome.trace.owners, vec![Owner::addon(addon("tuner"))]);
    assert_eq!(outcome.trace.registry, "items");
    assert_eq!(outcome.trace.id, "flask");
    let value = reg.get(&"flask".to_string()).unwrap();
    assert_eq!(value.get("cost"), Some(&Value::Int(150)));
    assert_eq!(value.get("weight"), Some(&Value::Float(0.3)));
    assert_eq!(reg.traces().len(), 1);
    assert!(reg.conflicts().is_empty());
}

#[test]
fn patch_missing_key_is_not_found() {
    let mut reg = items();
    let mut ctx = ctx_addon("tuner", 0);
    let err = reg
        .patch(&"missing".to_string(), PatchOp::Remove, &mut ctx)
        .unwrap_err();
    assert_eq!(
        err,
        RegistryError::NotFound {
            registry: "items".to_string(),
            key: "missing".to_string()
        }
    );
}

#[test]
fn failed_patch_rolls_back_record_value() {
    let mut reg = items();
    let mut owner = ctx_addon("demo", 0);
    reg.register("flask".to_string(), val(50), &mut owner).unwrap();
    let mut patch_ctx = ctx_addon("tuner", 0);
    // Append to a map is not a list -> the patch must fail without changes.
    let err = reg
        .patch(
            &"flask".to_string(),
            PatchOp::Append(Value::Int(1)),
            &mut patch_ctx,
        )
        .unwrap_err();
    assert!(matches!(err, RegistryError::Patch { .. }));
    assert_eq!(reg.get(&"flask".to_string()), Some(&val(50)));
    assert!(reg.traces().is_empty());
    assert!(reg.conflicts().is_empty());
}

#[test]
fn patch_by_second_owner_records_conflict_and_trace() {
    let mut reg = items();
    let mut owner = ctx_addon("demo", 0);
    reg.register("flask".to_string(), val(50), &mut owner).unwrap();
    let mut first = ctx_addon("tuner_a", 0);
    let mut second = ctx_addon("tuner_b", 1);
    reg.patch(
        &"flask".to_string(),
        PatchOp::Set(Value::map([("cost", Value::Int(100))])),
        &mut first,
    )
    .unwrap();
    let outcome = reg
        .patch(
            &"flask".to_string(),
            PatchOp::Set(Value::map([("cost", Value::Int(200))])),
            &mut second,
        )
        .unwrap();
    assert!(outcome.conflict);
    assert_eq!(outcome.trace.owners.len(), 2);
    assert_eq!(outcome.trace.owners[0], Owner::addon(addon("tuner_a")));
    assert_eq!(outcome.trace.owners[1], Owner::addon(addon("tuner_b")));
    assert_eq!(reg.get(&"flask".to_string()).unwrap().get("cost"), Some(&Value::Int(200)));
    let conflicts = reg.conflicts();
    assert_eq!(conflicts.len(), 1);
    assert_eq!(conflicts[0].resolution, ConflictResolution::PatchApplied);
    assert_eq!(conflicts[0].existing, Owner::addon(addon("tuner_a")));
    assert_eq!(conflicts[0].incoming, Owner::addon(addon("tuner_b")));
}

#[test]
fn patch_same_owner_twice_is_not_a_conflict() {
    let mut reg = items();
    let mut owner = ctx_addon("demo", 0);
    reg.register("flask".to_string(), val(50), &mut owner).unwrap();
    let mut tuner = ctx_addon("tuner", 0);
    reg.patch(&"flask".to_string(), PatchOp::Set(val(60)), &mut tuner)
        .unwrap();
    let outcome = reg
        .patch(&"flask".to_string(), PatchOp::Set(val(70)), &mut tuner)
        .unwrap();
    assert!(!outcome.conflict);
    assert_eq!(outcome.trace.owners.len(), 2);
    assert!(reg.conflicts().is_empty());
}

#[test]
fn patch_remove_deletes_own_record() {
    // Reproducer plan 82 §3/§8 R1: `patch(Remove)` must actually remove the
    // record instead of reporting success and keeping the old value.
    let mut reg = items();
    let mut owner = ctx_addon("alpha", 0);
    reg.register("flask".to_string(), Value::Int(5), &mut owner)
        .unwrap();
    let version = reg.version();
    let outcome = reg
        .patch(&"flask".to_string(), PatchOp::Remove, &mut owner)
        .unwrap();
    assert_eq!(outcome.result, PatchResult::Removed);
    assert!(!outcome.conflict);
    assert_eq!(outcome.trace.owners, vec![Owner::addon(addon("alpha"))]);
    assert!(!reg.contains(&"flask".to_string()));
    assert_eq!(reg.get(&"flask".to_string()), None);
    assert_eq!(reg.len(), 0);
    assert!(reg.version() > version);
}

#[test]
fn patch_remove_foreign_record_is_denied_before_any_change() {
    let mut reg = items();
    let mut owner = ctx_addon("alpha", 0);
    let mut intruder = ctx_addon("beta", 0);
    reg.register("flask".to_string(), Value::Int(5), &mut owner)
        .unwrap();
    let version = reg.version();
    let err = reg
        .patch(&"flask".to_string(), PatchOp::Remove, &mut intruder)
        .unwrap_err();
    match err {
        RegistryError::NotOwner {
            registry,
            key,
            owner: existing,
            actor,
        } => {
            assert_eq!(registry, "items");
            assert_eq!(key, "flask");
            assert_eq!(existing, Owner::addon(addon("alpha")));
            assert_eq!(actor, Owner::addon(addon("beta")));
        }
        other => panic!("unexpected error: {other:?}"),
    }
    assert_eq!(reg.get(&"flask".to_string()), Some(&Value::Int(5)));
    assert_eq!(reg.version(), version, "no version bump on a rejected removal");
    assert!(reg.traces().is_empty(), "no trace before ownership check");
    assert!(reg.conflicts().is_empty());
}

#[test]
fn patch_remove_privileged_owner_deletes_foreign_record() {
    let mut reg = items();
    let mut owner = ctx_addon("alpha", 0);
    reg.register("flask".to_string(), Value::Int(5), &mut owner)
        .unwrap();
    let mut base = Ctx::base();
    let outcome = reg
        .patch(&"flask".to_string(), PatchOp::Remove, &mut base)
        .unwrap();
    assert_eq!(outcome.result, PatchResult::Removed);
    assert!(reg.is_empty());
}

#[test]
fn patch_unchanged_value_does_not_bump_version_or_trace() {
    #[derive(Clone)]
    struct NoopValue;
    impl gwe_registry::Patchable for NoopValue {
        fn apply_patch(
            &mut self,
            _field: Option<&str>,
            _op: &PatchOp,
        ) -> Result<PatchResult, gwe_registry::PatchError> {
            Ok(PatchResult::Unchanged)
        }
    }
    let mut reg: Registry<String, NoopValue> = Registry::new("noop");
    let mut owner = ctx_addon("alpha", 0);
    reg.register("k".to_string(), NoopValue, &mut owner).unwrap();
    let version = reg.version();
    let outcome = reg
        .patch(&"k".to_string(), PatchOp::Remove, &mut owner)
        .unwrap();
    assert_eq!(outcome.result, PatchResult::Unchanged);
    assert!(!outcome.conflict);
    assert_eq!(reg.version(), version);
    assert!(reg.traces().is_empty());
    assert!(reg.contains(&"k".to_string()));
}

#[test]
fn patch_operation_result_is_reported_for_modified_records() {
    let mut reg = items();
    let mut owner = ctx_addon("alpha", 0);
    reg.register("flask".to_string(), val(50), &mut owner)
        .unwrap();
    let outcome = reg
        .patch(&"flask".to_string(), PatchOp::Set(val(60)), &mut owner)
        .unwrap();
    assert_eq!(outcome.result, PatchResult::Modified);
    assert_eq!(reg.get(&"flask".to_string()), Some(&val(60)));
}
