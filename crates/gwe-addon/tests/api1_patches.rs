//! API-1a: declarative `patches/*.patch.toml` mapping to `gwe_registry::PatchLayer`.

use std::path::PathBuf;

use gwe_addon::{
    codes, extend_patch_layer, load_addon_patches, parse_patches, toml_to_value, PatchDef,
    PatchOutcome,
};
use gwe_registry::{
    AddonId, Owner, PatchLayer, PatchOp, PatchTarget, Value,
};

fn fixture(rel: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/api1")
        .join(rel)
}

fn addon_id(name: &str) -> AddonId {
    AddonId::parse(name).unwrap()
}

fn parse_ok(src: &str) -> Vec<PatchDef> {
    let outcome = parse_patches(src);
    assert!(
        outcome.is_valid(),
        "expected valid patches: {:?}",
        outcome.diagnostics
    );
    outcome.patches.unwrap_or_default()
}

fn target(spec: &str) -> PatchTarget {
    PatchTarget::parse(spec).unwrap()
}

fn map(pairs: impl IntoIterator<Item = (&'static str, Value)>) -> Value {
    Value::map(pairs)
}

#[test]
fn fixture_patch_files_parse_and_decode_operations() {
    let outcome = load_addon_patches(&fixture("addons/patch_balance"));
    assert!(outcome.is_valid(), "{:?}", outcome.diagnostics);
    assert_eq!(outcome.files.len(), 1);
    assert_eq!(outcome.patches.len(), 3);
    let first = &outcome.patches[0];
    assert_eq!(first.source.as_deref(), Some("patches/items.patch.toml"));
    assert_eq!(first.target, target("items:wpn_ak74"));
    assert_eq!(
        first.op,
        PatchOp::Merge(map([("cost", Value::Int(15000)), ("weight", Value::Float(3.5))]))
    );
    assert_eq!(outcome.patches[1].target, target("items:wpn_ak74.tags"));
    assert_eq!(outcome.patches[1].op, PatchOp::Append(Value::Str("balanced".into())));
    assert_eq!(outcome.patches[2].target, target("trade:trader_demo"));
    assert_eq!(outcome.patches[2].op, PatchOp::Append(Value::Str("wpn_ak74".into())));

    let b = load_addon_patches(&fixture("addons/patch_balance_b"));
    assert!(b.is_valid(), "{:?}", b.diagnostics);
    assert_eq!(b.patches.len(), 4);
    assert_eq!(
        b.patches[0].op,
        PatchOp::Merge(map([("cost", Value::Int(16000))]))
    );
    assert_eq!(
        b.patches[1].op,
        PatchOp::Replace(map([
            ("cost", Value::Int(50)),
            ("name", Value::Str("st_demo_flask".into())),
        ]))
    );
    assert_eq!(b.patches[2].op, PatchOp::Remove);
    assert_eq!(b.patches[3].op, PatchOp::Append(Value::Str("conditional".into())));
    assert_eq!(b.patches[3].condition.as_deref(), Some("demo_mode"));
}

#[test]
fn inline_toml_mapping_covers_every_operation() {
    let patches = parse_ok(
        r#"[[patch]]
target = "cfg:alpha"
set = "scalar"

[[patch]]
target = "cfg:alpha.field"
set = { a = 1, b = [true, "x"] }

[[patch]]
target = "cfg:alpha"
merge = { a = 1 }

[[patch]]
target = "cfg:alpha.list"
prepend = 0

[[patch]]
target = "cfg:alpha.list"
append = 2

[[patch]]
target = "cfg:alpha.gone"
remove = true

[[patch]]
target = "cfg:alpha"
replace = [1, 2]
order = -3
condition = "flag"
"#,
    );
    assert_eq!(patches.len(), 7);
    assert_eq!(patches[0].op, PatchOp::Set(Value::Str("scalar".into())));
    assert_eq!(
        patches[1].op,
        PatchOp::Set(map([
            ("a", Value::Int(1)),
            ("b", Value::List(vec![Value::Bool(true), Value::Str("x".into())])),
        ]))
    );
    assert_eq!(patches[2].op, PatchOp::Merge(map([("a", Value::Int(1))])));
    assert_eq!(patches[3].op, PatchOp::Prepend(Value::Int(0)));
    assert_eq!(patches[4].op, PatchOp::Append(Value::Int(2)));
    assert_eq!(patches[5].op, PatchOp::Remove);
    assert_eq!(patches[6].op, PatchOp::Replace(Value::List(vec![Value::Int(1), Value::Int(2)])));
    assert_eq!(patches[6].order, -3);
    assert_eq!(patches[6].condition.as_deref(), Some("flag"));
    assert_eq!(patches[0].order, 0);
    let parsed: toml::Value = toml::from_str("x = 1\ny = 2").unwrap();
    let mapped = toml_to_value(&parsed);
    assert_eq!(mapped.as_map().unwrap().len(), 2);
}

#[test]
fn parser_reports_structured_errors_and_warnings() {
    let syntax = parse_patches("[[patch]\n");
    assert!(!syntax.is_valid());
    assert_eq!(syntax.diagnostics[0].code, codes::PATCH_SYNTAX);

    let missing_target = parse_patches("[[patch]]\nset = 1\n");
    assert!(!missing_target.is_valid());
    assert!(missing_target.diagnostics.iter().any(|d| d.code == codes::PATCH_TARGET));

    let bad_target = parse_patches("[[patch]]\ntarget = \"nocolon\"\nset = 1\n");
    assert!(!bad_target.is_valid());
    assert!(bad_target.diagnostics.iter().any(|d| d.code == codes::PATCH_TARGET));

    let no_ops = parse_patches("[[patch]]\ntarget = \"cfg:a\"\n");
    assert!(!no_ops.is_valid());
    assert!(no_ops.diagnostics.iter().any(|d| d.code == codes::PATCH_OP));

    let two_ops = parse_patches("[[patch]]\ntarget = \"cfg:a\"\nset = 1\nremove = true\n");
    assert!(!two_ops.is_valid());
    assert!(two_ops.diagnostics.iter().any(|d| d.code == codes::PATCH_OP));

    let bad_remove = parse_patches("[[patch]]\ntarget = \"cfg:a\"\nremove = false\n");
    assert!(!bad_remove.is_valid());
    assert!(bad_remove.diagnostics.iter().any(|d| d.code == codes::PATCH_FIELD_TYPE));

    let bad_condition = parse_patches("[[patch]]\ntarget = \"cfg:a\"\nset = 1\ncondition = 3\n");
    assert!(bad_condition.diagnostics.iter().any(|d| d.code == codes::PATCH_FIELD_TYPE));

    let bad_order = parse_patches("[[patch]]\ntarget = \"cfg:a\"\nset = 1\norder = \"x\"\n");
    assert!(bad_order.diagnostics.iter().any(|d| d.code == codes::PATCH_FIELD_TYPE));

    let warnings: PatchOutcome = parse_patches(
        "extra = true\n[[patch]]\ntarget = \"cfg:a\"\nset = 1\nunknown_key = 7\n",
    );
    assert!(warnings.is_valid(), "{:?}", warnings.diagnostics);
    assert_eq!(warnings.warnings().count(), 2);
    assert!(warnings.diagnostics.iter().all(|d| d.code == codes::PATCH_UNKNOWN_KEY));
}

#[test]
fn extend_patch_layer_applies_rank_precedence_and_trace() {
    let a = load_addon_patches(&fixture("addons/patch_balance"));
    let b = load_addon_patches(&fixture("addons/patch_balance_b"));
    let mut layer = PatchLayer::new();
    extend_patch_layer(&mut layer, &addon_id("patch_balance"), 2, 0, &a.patches);
    extend_patch_layer(&mut layer, &addon_id("patch_balance_b"), 3, 0, &b.patches);
    assert_eq!(layer.len(), 7);
    for (i, patch) in layer.patches().iter().enumerate() {
        assert_eq!(patch.order.seq, (i + 1) as u64);
    }

    let mut value = map([
        ("cost", Value::Int(100)),
        ("weight", Value::Float(1.0)),
        ("tags", Value::List(vec![Value::Str("base".into())])),
    ]);
    let report = layer
        .apply_record("items", "wpn_ak74", &mut value, &|c| c == "demo_mode")
        .unwrap();
    assert_eq!(report.applied, 4);
    assert_eq!(report.skipped, 0);
    assert_eq!(value.get("cost"), Some(&Value::Int(16000)));
    assert_eq!(value.get("weight"), Some(&Value::Float(3.5)));
    assert_eq!(
        value.get("tags"),
        Some(&Value::List(vec![
            Value::Str("base".into()),
            Value::Str("balanced".into()),
            Value::Str("conditional".into()),
        ]))
    );
    assert_eq!(
        report.trace.owners,
        vec![
            Owner::addon(addon_id("patch_balance")),
            Owner::addon(addon_id("patch_balance")),
            Owner::addon(addon_id("patch_balance_b")),
            Owner::addon(addon_id("patch_balance_b")),
        ]
    );
    assert!(report.has_conflict());

    let mut value_off = map([
        ("cost", Value::Int(100)),
        ("weight", Value::Float(1.0)),
        ("tags", Value::List(vec![Value::Str("base".into())])),
    ]);
    let report_off = layer
        .apply_record("items", "wpn_ak74", &mut value_off, &|_| false)
        .unwrap();
    assert_eq!(report_off.applied, 3);
    assert_eq!(report_off.skipped, 1);
    assert_eq!(value_off.get("cost"), Some(&Value::Int(16000)));
    assert_eq!(
        value_off.get("tags"),
        Some(&Value::List(vec![
            Value::Str("base".into()),
            Value::Str("balanced".into()),
        ]))
    );
}

#[test]
fn order_offset_changes_patch_application_order() {
    let patches = parse_ok(
        r#"[[patch]]
target = "cfg:item.field"
set = 1
order = 10

[[patch]]
target = "cfg:item.field"
set = 2
"#,
    );
    let mut layer = PatchLayer::new();
    extend_patch_layer(&mut layer, &addon_id("demo"), 1, 0, &patches);
    let mut value = map([("field", Value::Int(0))]);
    layer
        .apply_record_unconditional("cfg", "item", &mut value)
        .unwrap();
    assert_eq!(value.get("field"), Some(&Value::Int(1)));
    let sorted: Vec<(i32, u16, u64)> = layer
        .sorted()
        .iter()
        .map(|p| (p.order.order, p.order.rank, p.order.seq))
        .collect();
    assert_eq!(sorted, vec![(0, 1, 2), (10, 1, 1)]);
}

#[test]
fn layer_replace_remove_and_rollback_work() {
    let a = load_addon_patches(&fixture("addons/patch_balance"));
    let b = load_addon_patches(&fixture("addons/patch_balance_b"));
    let mut layer = PatchLayer::new();
    extend_patch_layer(&mut layer, &addon_id("patch_balance"), 2, 0, &a.patches);
    extend_patch_layer(&mut layer, &addon_id("patch_balance_b"), 3, 0, &b.patches);

    let mut flask = map([("name", Value::Str("old".into())), ("cost", Value::Int(1))]);
    let report = layer
        .apply_record_unconditional("items", "demo_flask", &mut flask)
        .unwrap();
    assert_eq!(report.applied, 1);
    assert_eq!(flask.get("name"), Some(&Value::Str("st_demo_flask".into())));
    assert_eq!(flask.get("cost"), Some(&Value::Int(50)));
    assert_eq!(flask.as_map().unwrap().len(), 2);

    let mut obsolete = map([("x", Value::Int(1))]);
    let report = layer
        .apply_record_unconditional("items", "obsolete", &mut obsolete)
        .unwrap();
    assert!(report.removed);
    assert_eq!(report.applied, 1);

    // A failing append on a non-list field rolls the whole record back.
    let patches = parse_ok(
        r#"[[patch]]
target = "cfg:item.value"
set = 5

[[patch]]
target = "cfg:item.value"
append = 9
"#,
    );
    let mut failing = PatchLayer::new();
    extend_patch_layer(&mut failing, &addon_id("demo"), 1, 0, &patches);
    let mut value = map([("value", Value::Int(1))]);
    let before = value.clone();
    let err = failing
        .apply_record_unconditional("cfg", "item", &mut value)
        .unwrap_err();
    assert!(matches!(err, gwe_registry::PatchError::NotAList { .. }));
    assert_eq!(value, before);
}
#[test]
fn patch_layer_result_feeds_registry_patch_with_trace_conflict_and_rollback() {
    use gwe_registry::{Ctx, Registry};

    let a = load_addon_patches(&fixture("addons/patch_balance"));
    let b = load_addon_patches(&fixture("addons/patch_balance_b"));
    let mut layer = PatchLayer::new();
    extend_patch_layer(&mut layer, &addon_id("patch_balance"), 2, 0, &a.patches);
    extend_patch_layer(&mut layer, &addon_id("patch_balance_b"), 3, 0, &b.patches);

    let initial = map([
        ("cost", Value::Int(100)),
        ("weight", Value::Float(1.0)),
        ("tags", Value::List(vec![Value::Str("base".into())])),
    ]);
    let mut registry: Registry<String, Value> = Registry::new("items");
    let mut base_ctx = Ctx::base();
    registry
        .register("wpn_ak74".to_string(), initial, &mut base_ctx)
        .unwrap();
    assert_eq!(registry.version(), 1);

    let key = "wpn_ak74".to_string();
    let mut patched = registry.get(&key).unwrap().clone();
    let report = layer
        .apply_record("items", "wpn_ak74", &mut patched, &|_| true)
        .unwrap();
    assert_eq!(report.applied, 4);
    assert!(report.has_conflict());

    // A failing registry patch rolls the record back and keeps the version.
    let mut failing_ctx = Ctx::addon(addon_id("patch_balance"));
    let err = registry
        .patch(&key, PatchOp::Append(Value::Int(1)), &mut failing_ctx)
        .unwrap_err();
    assert!(matches!(err, gwe_registry::RegistryError::Patch { .. }));
    assert_eq!(registry.get(&key).unwrap().get("cost"), Some(&Value::Int(100)));
    assert_eq!(registry.version(), 1);

    let mut first_ctx = Ctx::addon(addon_id("patch_balance")).with_rank(2);
    let first = registry
        .patch(&key, PatchOp::Replace(patched.clone()), &mut first_ctx)
        .unwrap();
    assert!(!first.conflict);
    assert_eq!(
        first.trace.owners,
        vec![Owner::addon(addon_id("patch_balance"))]
    );
    let mut addon_ctx = Ctx::addon(addon_id("patch_balance_b")).with_rank(3);
    let outcome = registry
        .patch(&key, PatchOp::Replace(patched), &mut addon_ctx)
        .unwrap();
    assert!(outcome.conflict);
    assert_eq!(registry.version(), 3);
    assert_eq!(
        outcome.trace.owners,
        vec![
            Owner::addon(addon_id("patch_balance")),
            Owner::addon(addon_id("patch_balance_b")),
        ]
    );
    let current = registry.get(&key).unwrap();
    assert_eq!(current.get("cost"), Some(&Value::Int(16000)));
    assert_eq!(current.get("weight"), Some(&Value::Float(3.5)));
    assert_eq!(
        current.get("tags"),
        Some(&Value::List(vec![
            Value::Str("base".into()),
            Value::Str("balanced".into()),
            Value::Str("conditional".into()),
        ]))
    );

    // ListRegistry fixture: patched trade list from the same layer.
    let mut trade: gwe_registry::ListRegistry<Value> = gwe_registry::ListRegistry::new("trade");
    let mut trade_ctx = Ctx::base();
    trade.push(Value::List(vec![Value::Str("old".into())]), 0, &mut trade_ctx);
    let mut list = trade.values().next().unwrap().clone();
    layer
        .apply_record_unconditional("trade", "trader_demo", &mut list)
        .unwrap();
    let mut addon_ctx = Ctx::addon(addon_id("patch_balance"));
    trade.push(list, 0, &mut addon_ctx);
    let last = trade.values().last().unwrap();
    assert_eq!(
        last,
        &Value::List(vec![
            Value::Str("old".into()),
            Value::Str("wpn_ak74".into()),
        ])
    );
}