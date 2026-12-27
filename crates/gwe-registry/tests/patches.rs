use gwe_registry::{
    apply_layers, apply_op, merge_value, AddonId, AtomTrace, Ctx, Order, Owner, Patch, PatchError,
    PatchLayer, PatchOp, PatchResult, PatchTarget, Patchable, Value,
};

fn addon(name: &str) -> AddonId {
    AddonId::parse(name).unwrap()
}

fn owner_addon(name: &str) -> Owner {
    Owner::addon(addon(name))
}

fn target(spec: &str) -> PatchTarget {
    PatchTarget::parse(spec).unwrap()
}

fn record() -> Value {
    Value::map([
        ("cost", Value::Int(100)),
        ("tags", Value::List(vec![Value::Str("a".into())])),
        ("nested", Value::map([("x", Value::Int(1))])),
    ])
}

#[test]
fn value_accessors_and_helpers() {
    assert_eq!(Value::Null.type_name(), "null");
    assert_eq!(Value::Bool(true).as_bool(), Some(true));
    assert_eq!(Value::Int(7).as_i64(), Some(7));
    assert_eq!(Value::Float(1.5).as_f64(), Some(1.5));
    assert_eq!(Value::Str("s".into()).as_str(), Some("s"));
    assert_eq!(Value::Bytes(vec![1]).type_name(), "bytes");
    let list = Value::List(vec![Value::Int(1), Value::Int(2)]);
    assert_eq!(list.as_list().unwrap().len(), 2);
    assert_eq!(list.as_bool(), None);
    let map = Value::map([("a", Value::Int(1)), ("a", Value::Int(2))]);
    assert_eq!(map.get("a"), Some(&Value::Int(2)));
    assert_eq!(map.get("missing"), None);
    assert_eq!(map.as_map().unwrap().len(), 1);
    assert_eq!(Value::Int(1).as_map(), None);
}

#[test]
fn value_insert_and_remove_field() {
    let mut value = Value::map([("cost", Value::Int(1))]);
    assert_eq!(value.insert_field("cost", Value::Int(2)), Some(Value::Int(1)));
    assert_eq!(value.insert_field("weight", Value::Float(0.5)), None);
    assert_eq!(value.get("cost"), Some(&Value::Int(2)));
    assert_eq!(value.get("weight"), Some(&Value::Float(0.5)));
    assert_eq!(value.remove_field("cost"), Some(Value::Int(2)));
    assert_eq!(value.remove_field("cost"), None);
    let mut scalar = Value::Int(5);
    assert_eq!(scalar.insert_field("a", Value::Int(1)), None);
    assert_eq!(scalar.remove_field("a"), None);
    assert_eq!(scalar.as_map_mut(), None);
    let mut map = Value::map([("a", Value::Int(1))]);
    *map.get_mut("a").unwrap() = Value::Int(9);
    assert_eq!(map.get("a"), Some(&Value::Int(9)));
    assert!(map.get_mut("missing").is_none());
}

#[test]
fn patch_op_set_and_replace_at_root() {
    let mut value = Value::Int(1);
    assert_eq!(
        apply_op(&mut value, None, &PatchOp::Set(Value::Int(2))).unwrap(),
        PatchResult::Modified
    );
    assert_eq!(value, Value::Int(2));
    assert_eq!(
        apply_op(&mut value, None, &PatchOp::Replace(Value::Int(3))).unwrap(),
        PatchResult::Modified
    );
    assert_eq!(value, Value::Int(3));
    assert_eq!(PatchOp::Set(Value::Null).op_name(), "set");
    assert_eq!(PatchOp::Merge(Value::Null).op_name(), "merge");
    assert_eq!(PatchOp::Append(Value::Null).op_name(), "append");
    assert_eq!(PatchOp::Prepend(Value::Null).op_name(), "prepend");
    assert_eq!(PatchOp::Remove.op_name(), "remove");
    assert_eq!(PatchOp::Replace(Value::Null).op_name(), "replace");
}

#[test]
fn patch_op_merge_recurses_maps_and_keeps_other_fields() {
    let mut value = record();
    apply_op(
        &mut value,
        None,
        &PatchOp::Merge(Value::map([
            ("cost", Value::Int(150)),
            ("nested", Value::map([("y", Value::Int(2))])),
            ("extra", Value::Bool(true)),
        ])),
    )
    .unwrap();
    assert_eq!(value.get("cost"), Some(&Value::Int(150)));
    let nested = value.get("nested").unwrap();
    assert_eq!(nested.get("x"), Some(&Value::Int(1)));
    assert_eq!(nested.get("y"), Some(&Value::Int(2)));
    assert_eq!(value.get("extra"), Some(&Value::Bool(true)));
    assert_eq!(
        value.get("tags"),
        Some(&Value::List(vec![Value::Str("a".into())]))
    );
}

#[test]
fn merge_replaces_when_types_differ() {
    let mut dst = Value::Int(1);
    merge_value(&mut dst, &Value::Str("replaced".into()));
    assert_eq!(dst, Value::Str("replaced".into()));
    let mut dst = Value::map([("a", Value::Int(1))]);
    merge_value(&mut dst, &Value::List(vec![Value::Int(9)]));
    assert_eq!(dst, Value::List(vec![Value::Int(9)]));
}

#[test]
fn patch_op_append_and_prepend_to_list() {
    let mut value = Value::List(vec![Value::Int(2)]);
    apply_op(&mut value, None, &PatchOp::Append(Value::Int(3))).unwrap();
    apply_op(&mut value, None, &PatchOp::Prepend(Value::Int(1))).unwrap();
    assert_eq!(
        value,
        Value::List(vec![Value::Int(1), Value::Int(2), Value::Int(3)])
    );
}

#[test]
fn append_to_non_list_fails() {
    let mut value = Value::Int(1);
    let err = apply_op(&mut value, None, &PatchOp::Append(Value::Int(2))).unwrap_err();
    assert_eq!(
        err,
        PatchError::NotAList {
            op: "append",
            found: "int"
        }
    );
    let mut map = Value::map([("cost", Value::Int(1))]);
    let err = apply_op(&mut map, Some("cost"), &PatchOp::Prepend(Value::Int(2))).unwrap_err();
    assert_eq!(
        err,
        PatchError::NotAList {
            op: "prepend",
            found: "int"
        }
    );
    assert_eq!(value, Value::Int(1));
    assert_eq!(map.get("cost"), Some(&Value::Int(1)));
}

#[test]
fn remove_at_root_and_missing_field() {
    let mut value = Value::Int(1);
    assert_eq!(
        apply_op(&mut value, None, &PatchOp::Remove).unwrap(),
        PatchResult::Removed
    );
    assert_eq!(value, Value::Null, "a removed record has no value");
    let mut map = Value::map([("a", Value::Int(1))]);
    assert_eq!(
        apply_op(&mut map, Some("a"), &PatchOp::Remove).unwrap(),
        PatchResult::Modified,
        "removing a field is a field change, not a record removal"
    );
    assert_eq!(map.as_map().unwrap().len(), 0);
    assert_eq!(
        apply_op(&mut map, Some("a"), &PatchOp::Remove).unwrap(),
        PatchResult::Unchanged
    );
}

#[test]
fn field_patch_creates_missing_field() {
    let mut value = Value::map([("cost", Value::Int(1))]);
    apply_op(&mut value, Some("weight"), &PatchOp::Set(Value::Float(0.5))).unwrap();
    assert_eq!(value.get("weight"), Some(&Value::Float(0.5)));
    apply_op(&mut value, Some("list"), &PatchOp::Append(Value::Int(1))).unwrap();
    assert_eq!(value.get("list"), Some(&Value::List(vec![Value::Int(1)])));
    apply_op(&mut value, Some("list"), &PatchOp::Append(Value::Int(2))).unwrap();
    assert_eq!(
        value.get("list"),
        Some(&Value::List(vec![Value::Int(1), Value::Int(2)]))
    );
    apply_op(
        &mut value,
        Some("nested"),
        &PatchOp::Merge(Value::map([("k", Value::Bool(false))])),
    )
    .unwrap();
    assert_eq!(value.get("nested").unwrap().get("k"), Some(&Value::Bool(false)));
}

#[test]
fn field_patch_on_non_map_fails() {
    let mut value = Value::List(vec![]);
    let err = apply_op(&mut value, Some("cost"), &PatchOp::Set(Value::Int(1))).unwrap_err();
    assert_eq!(
        err,
        PatchError::NotAMap {
            op: "set",
            found: "list"
        }
    );
    assert!(err.to_string().contains("needs a map"));
}

#[test]
fn patch_target_parse_and_display() {
    let t = target("items:wpn_ak74");
    assert_eq!(t.registry, "items");
    assert_eq!(t.id, "wpn_ak74");
    assert_eq!(t.field, None);
    assert_eq!(t.to_string(), "items:wpn_ak74");
    let f = target("items:wpn_ak74.cost");
    assert_eq!(f.id, "wpn_ak74");
    assert_eq!(f.field.as_deref(), Some("cost"));
    assert_eq!(f.to_string(), "items:wpn_ak74.cost");
    assert_eq!(PatchTarget::new("trade", "trader_demo").to_string(), "trade:trader_demo");
    assert_eq!(
        PatchTarget::field("items", "x", "cost").field.as_deref(),
        Some("cost")
    );
    assert!(matches!(PatchTarget::parse("no-colon"), Err(PatchError::InvalidTarget(_))));
    assert!(matches!(PatchTarget::parse(":id"), Err(PatchError::EmptyTarget(_))));
    assert!(matches!(PatchTarget::parse("items:"), Err(PatchError::EmptyTarget(_))));
    assert!(matches!(PatchTarget::parse("items:id."), Err(PatchError::EmptyTarget(_))));
    assert!(PatchError::InvalidTarget("x".into()).to_string().contains("invalid patch target"));
}

#[test]
fn layer_applies_in_order_rank_seq_order() {
    let mut layer = PatchLayer::new();
    layer.push(
        Patch::new(
            target("items:flask.cost"),
            PatchOp::Set(Value::Int(1)),
            Owner::Base,
        )
        .with_order(Order::new(0, 0, 1)),
    );
    layer.push(
        Patch::new(
            target("items:flask.cost"),
            PatchOp::Set(Value::Int(2)),
            owner_addon("alpha"),
        )
        .with_order(Order::new(0, 1, 0)),
    );
    layer.push(
        Patch::new(
            target("items:flask.cost"),
            PatchOp::Set(Value::Int(3)),
            owner_addon("beta"),
        )
        .with_order(Order::new(1, 0, 0)),
    );
    layer.push(
        Patch::new(
            target("items:other.cost"),
            PatchOp::Set(Value::Int(999)),
            owner_addon("beta"),
        )
        .with_order(Order::new(9, 0, 0)),
    );
    assert_eq!(layer.len(), 4);
    let mut value = record();
    let report = layer
        .apply_record_unconditional("items", "flask", &mut value)
        .unwrap();
    assert_eq!(report.applied, 3);
    assert_eq!(report.skipped, 0);
    assert!(!report.removed);
    assert_eq!(value.get("cost"), Some(&Value::Int(3)));
    assert_eq!(
        report.trace,
        AtomTrace {
            registry: "items".to_string(),
            id: "flask".to_string(),
            field: Some("cost".to_string()),
            owners: vec![Owner::Base, owner_addon("alpha"), owner_addon("beta")],
        }
    );
    assert!(report.has_conflict());
    let sorted: Vec<i32> = layer.sorted().iter().map(|p| p.order.order).collect();
    assert_eq!(sorted, vec![0, 0, 1, 9]);
}

#[test]
fn layer_auto_assigns_seq_preserving_insertion_order() {
    let mut layer = PatchLayer::new();
    layer.push(Patch::new(
        target("items:flask.cost"),
        PatchOp::Set(Value::Int(1)),
        Owner::Base,
    ));
    layer.push(Patch::new(
        target("items:flask.cost"),
        PatchOp::Set(Value::Int(2)),
        owner_addon("alpha"),
    ));
    let mut value = record();
    let report = layer.apply_record_unconditional("items", "flask", &mut value).unwrap();
    assert_eq!(value.get("cost"), Some(&Value::Int(2)));
    assert_eq!(report.trace.owners.len(), 2);
    assert_eq!(layer.patches()[0].order.seq, 1);
    assert_eq!(layer.patches()[1].order.seq, 2);
}

#[test]
fn layer_push_with_ctx_uses_owner_and_rank() {
    let mut layer = PatchLayer::new();
    let mut ctx = Ctx::addon(addon("demo")).with_rank(4);
    layer.push_with_ctx(
        target("items:flask.cost"),
        PatchOp::Set(Value::Int(55)),
        &mut ctx,
    );
    let patch = &layer.patches()[0];
    assert_eq!(patch.owner, owner_addon("demo"));
    assert_eq!(patch.order.rank, 4);
    assert_eq!(patch.order.seq, 1);
    let mut value = record();
    layer.apply_record_unconditional("items", "flask", &mut value).unwrap();
    assert_eq!(value.get("cost"), Some(&Value::Int(55)));
}

#[test]
fn layer_conditions_skip_inactive_patches() {
    let mut layer = PatchLayer::new();
    layer.push(
        Patch::new(
            target("items:flask.cost"),
            PatchOp::Set(Value::Int(1)),
            owner_addon("alpha"),
        )
        .with_order(Order::new(0, 0, 1))
        .with_condition("alpha"),
    );
    layer.push(
        Patch::new(
            target("items:flask.cost"),
            PatchOp::Set(Value::Int(2)),
            owner_addon("beta"),
        )
        .with_order(Order::new(0, 0, 2))
        .with_condition("beta"),
    );
    let mut value = record();
    let report = layer
        .apply_record("items", "flask", &mut value, &|cond| cond == "beta")
        .unwrap();
    assert_eq!(report.applied, 1);
    assert_eq!(report.skipped, 1);
    assert_eq!(value.get("cost"), Some(&Value::Int(2)));
    assert_eq!(report.trace.owners, vec![owner_addon("beta")]);
    let mut untouched = record();
    let report = layer
        .apply_record("items", "flask", &mut untouched, &|_| false)
        .unwrap();
    assert_eq!(report.applied, 0);
    assert_eq!(report.skipped, 2);
    assert_eq!(untouched, record());
    assert!(report.trace.owners.is_empty());
}

#[test]
fn layer_rolls_back_value_and_trace_on_error() {
    let mut layer = PatchLayer::new();
    layer.push(
        Patch::new(
            target("items:flask.cost"),
            PatchOp::Set(Value::Int(1)),
            owner_addon("alpha"),
        )
        .with_order(Order::new(0, 0, 1)),
    );
    layer.push(
        Patch::new(
            target("items:flask.tags"),
            PatchOp::Append(Value::Str("ok".into())),
            owner_addon("beta"),
        )
        .with_order(Order::new(0, 0, 2)),
    );
    layer.push(
        Patch::new(
            target("items:flask.cost"),
            PatchOp::Append(Value::Int(9)),
            owner_addon("gamma"),
        )
        .with_order(Order::new(0, 0, 3)),
    );
    let mut value = record();
    let before = value.clone();
    let err = layer
        .apply_record_unconditional("items", "flask", &mut value)
        .unwrap_err();
    assert_eq!(
        err,
        PatchError::NotAList {
            op: "append",
            found: "int"
        }
    );
    assert_eq!(value, before, "value must be rolled back on layer error");
}

#[test]
fn layer_mixed_fields_make_trace_field_none() {
    let mut layer = PatchLayer::new();
    layer.push(
        Patch::new(
            target("items:flask.cost"),
            PatchOp::Set(Value::Int(1)),
            owner_addon("alpha"),
        )
        .with_order(Order::new(0, 0, 1)),
    );
    layer.push(
        Patch::new(
            target("items:flask.tags"),
            PatchOp::Append(Value::Str("b".into())),
            owner_addon("alpha"),
        )
        .with_order(Order::new(0, 0, 2)),
    );
    let mut value = record();
    let report = layer.apply_record_unconditional("items", "flask", &mut value).unwrap();
    assert_eq!(report.trace.field, None);
    assert_eq!(report.trace.owners.len(), 2);
    assert!(!report.has_conflict(), "the same owner twice is not a conflict");
}

#[test]
fn layer_applies_root_remove_and_reports_removed() {
    let mut layer = PatchLayer::new();
    layer.push(Patch::new(
        target("items:flask"),
        PatchOp::Remove,
        owner_addon("demo"),
    ));
    let mut value = record();
    let report = layer.apply_record_unconditional("items", "flask", &mut value).unwrap();
    assert!(report.removed);
    assert_eq!(report.applied, 1);
    assert_eq!(report.trace.field, None);
}

#[test]
fn apply_layers_runs_in_slice_order() {
    let mut first = PatchLayer::new();
    first.push(Patch::new(
        target("items:flask.cost"),
        PatchOp::Set(Value::Int(10)),
        owner_addon("alpha"),
    ));
    let mut second = PatchLayer::new();
    second.push(Patch::new(
        target("items:flask"),
        PatchOp::Merge(Value::map([("cost", Value::Int(20))])),
        owner_addon("beta"),
    ));
    let mut value = record();
    let report = apply_layers(&[&first, &second], "items", "flask", &mut value, &|_| true).unwrap();
    assert_eq!(report.applied, 2);
    assert_eq!(value.get("cost"), Some(&Value::Int(20)));
    assert_eq!(report.trace.owners, vec![owner_addon("alpha"), owner_addon("beta")]);
    assert!(report.has_conflict());
}

#[test]
fn apply_layers_is_transactional_across_layers() {
    let mut first = PatchLayer::new();
    first.push(Patch::new(
        target("items:flask.cost"),
        PatchOp::Set(Value::Int(10)),
        owner_addon("alpha"),
    ));
    let mut second = PatchLayer::new();
    second.push(Patch::new(
        target("items:flask.cost"),
        PatchOp::Append(Value::Int(1)),
        owner_addon("beta"),
    ));
    let mut value = record();
    let before = value.clone();
    let err = apply_layers(&[&first, &second], "items", "flask", &mut value, &|_| true).unwrap_err();
    assert!(matches!(err, PatchError::NotAList { .. }));
    assert_eq!(value, before);
}

#[test]
fn patchable_trait_object_works_for_value() {
    let mut value = record();
    let dynamic: &mut dyn Patchable = &mut value;
    let result = dynamic
        .apply_patch(Some("cost"), &PatchOp::Set(Value::Int(7)))
        .unwrap();
    assert_eq!(result, PatchResult::Modified);
    assert_eq!(value.get("cost"), Some(&Value::Int(7)));
}

#[test]
fn layer_field_remove_does_not_mark_record_removed() {
    // Reproducer plan 82 §3/§8 R1: removing a field must leave the record
    // present and report `removed = false`.
    let mut layer = PatchLayer::new();
    layer.push(Patch::new(
        target("items:k.a"),
        PatchOp::Remove,
        owner_addon("demo"),
    ));
    let mut value = Value::map([("a", Value::Int(1)), ("b", Value::Int(2))]);
    let report = layer.apply_record_unconditional("items", "k", &mut value).unwrap();
    assert_eq!(value, Value::map([("b", Value::Int(2))]));
    assert_eq!(report.trace.field.as_deref(), Some("a"));
    assert_eq!(report.applied, 1);
    assert!(
        !report.removed,
        "a field removal must not mark the whole record as removed"
    );
}

#[test]
fn layer_removing_last_field_keeps_record_present() {
    let mut layer = PatchLayer::new();
    layer.push(Patch::new(
        target("items:k.a"),
        PatchOp::Remove,
        owner_addon("demo"),
    ));
    let mut value = Value::map([("a", Value::Int(1))]);
    let report = layer.apply_record_unconditional("items", "k", &mut value).unwrap();
    assert_eq!(value, Value::map([] as [(&str, Value); 0]));
    assert_eq!(report.applied, 1);
    assert!(!report.removed);
}

#[test]
fn layer_removing_missing_field_is_a_noop() {
    let mut layer = PatchLayer::new();
    layer.push(Patch::new(
        target("items:k.missing"),
        PatchOp::Remove,
        owner_addon("demo"),
    ));
    let mut value = Value::map([("a", Value::Int(1))]);
    let before = value.clone();
    let report = layer.apply_record_unconditional("items", "k", &mut value).unwrap();
    assert_eq!(value, before);
    assert!(!report.removed);
}

#[test]
fn layer_root_remove_then_set_restores_the_record() {
    let mut layer = PatchLayer::new();
    layer.push(
        Patch::new(target("items:k"), PatchOp::Remove, owner_addon("alpha"))
            .with_order(Order::new(0, 0, 1)),
    );
    layer.push(
        Patch::new(
            target("items:k"),
            PatchOp::Set(Value::Int(5)),
            owner_addon("beta"),
        )
        .with_order(Order::new(0, 0, 2)),
    );
    let mut value = Value::map([("a", Value::Int(1))]);
    let report = layer.apply_record_unconditional("items", "k", &mut value).unwrap();
    assert_eq!(report.applied, 2);
    assert!(
        !report.removed,
        "a later root Set recreates the record, so it is not removed"
    );
    assert_eq!(value, Value::Int(5));
    assert_eq!(
        report.trace.owners,
        vec![owner_addon("alpha"), owner_addon("beta")]
    );
}

#[test]
fn layer_root_remove_then_append_fails_and_rolls_back() {
    let mut layer = PatchLayer::new();
    layer.push(
        Patch::new(target("items:k"), PatchOp::Remove, owner_addon("alpha"))
            .with_order(Order::new(0, 0, 1)),
    );
    layer.push(
        Patch::new(
            target("items:k"),
            PatchOp::Append(Value::Int(1)),
            owner_addon("beta"),
        )
        .with_order(Order::new(0, 0, 2)),
    );
    let mut value = record();
    let before = value.clone();
    let err = layer
        .apply_record_unconditional("items", "k", &mut value)
        .unwrap_err();
    assert!(matches!(err, PatchError::NotAList { .. }));
    assert_eq!(value, before, "the failed series is rolled back");
}

#[test]
fn apply_layers_tracks_final_removal_state() {
    let mut remove = PatchLayer::new();
    remove.push(Patch::new(
        target("items:flask"),
        PatchOp::Remove,
        owner_addon("alpha"),
    ));
    let mut restore = PatchLayer::new();
    restore.push(Patch::new(
        target("items:flask"),
        PatchOp::Set(Value::Int(7)),
        owner_addon("beta"),
    ));
    let empty = PatchLayer::new();

    let mut value = record();
    let removed = apply_layers(&[&remove], "items", "flask", &mut value, &|_| true).unwrap();
    assert!(removed.removed);
    assert_eq!(value, Value::Null);

    // A layer without matching patches does not undo the removal.
    let mut value = record();
    let report =
        apply_layers(&[&remove, &empty], "items", "flask", &mut value, &|_| true).unwrap();
    assert!(report.removed);

    // A later root Set restores the record: the final state is present.
    let mut value = record();
    let report = apply_layers(&[&remove, &restore], "items", "flask", &mut value, &|_| true)
        .unwrap();
    assert!(!report.removed);
    assert_eq!(value, Value::Int(7));
}

#[test]
fn apply_layers_field_removes_never_report_removed_record() {
    let mut first = PatchLayer::new();
    first.push(Patch::new(
        target("items:flask.a"),
        PatchOp::Remove,
        owner_addon("alpha"),
    ));
    let mut second = PatchLayer::new();
    second.push(Patch::new(
        target("items:flask.b"),
        PatchOp::Remove,
        owner_addon("beta"),
    ));
    let mut value = Value::map([("a", Value::Int(1)), ("b", Value::Int(2))]);
    let report =
        apply_layers(&[&first, &second], "items", "flask", &mut value, &|_| true).unwrap();
    assert!(!report.removed);
    assert_eq!(value, Value::map([] as [(&str, Value); 0]));
    assert_eq!(report.applied, 2);
    assert_eq!(report.trace.owners.len(), 2);
}
