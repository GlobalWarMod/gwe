//! Integration tests of the AI registries (plan 45 §4.6, API-2b).

use gwe_ai::registry::{
    binder_value, evaluator_value, memory_value, perception_value, scheme_value, selector_value,
    AiRegistries, AiRegistryIssue, BinderCallback, BinderDef, EvaluatorDef, MemoryDef,
    PerceptionDef, SchemeDef, SelectorDef, SelectorResultKind, BUILTIN_PROVIDER, LEGACY_SELECTORS,
    REGISTRY_SCHEMES,
};
use gwe_ai::scheme::{
    LogicDb, Scheme, DAMAGE_RECENT_TICKS, HEARD_RECENT_TICKS, SCHEME_COUNT,
};
use gwe_registry::{
    AddonId, ConflictPolicy, Ctx, Owner, PatchLayer, PatchOp, PatchTarget, RegistryError,
    RegistryHub, RegisterOutcome, Scope, Value,
};

fn addon(name: &str) -> AddonId {
    AddonId::parse(name).unwrap()
}

#[test]
fn builtins_match_scheme_selector_and_memory_defaults() {
    let reg = AiRegistries::with_builtins();
    let counts = reg.counts();
    assert_eq!(counts.schemes, SCHEME_COUNT);
    assert_eq!(counts.selectors, LEGACY_SELECTORS.len());
    assert_eq!(counts.evaluators, LEGACY_SELECTORS.len());
    assert_eq!(counts.binders, 0, "gwe-ai has no built-in binders");
    assert_eq!(counts.perception, 8);
    assert_eq!(counts.memory, 2);
    assert_eq!(counts.total(), SCHEME_COUNT + 2 * LEGACY_SELECTORS.len() + 10);

    // Scheme families follow `Scheme::ALL` and carry the `LogicDb::builtin`
    // sections/rules.
    let db = LogicDb::builtin();
    let names: Vec<&str> = reg.schemes().iter().map(|(key, _)| key.as_str()).collect();
    let expected: Vec<&str> = Scheme::ALL.iter().map(|scheme| scheme.name()).collect();
    assert_eq!(names, expected);
    let walker = reg.scheme("WALKER").expect("walker");
    assert_eq!(walker.default_section, "walker@default");
    assert_eq!(walker.sections, ["walker@default", "walker@patrol"]);
    assert_eq!(walker.rules, 5, "3 rules of walker@default + 2 of walker@patrol");
    let camper = reg.scheme("camper").unwrap();
    assert_eq!(camper.sections, ["camper@guard", "camper@rest"]);
    assert_eq!(camper.rules, 3);
    let total_rules: usize = reg.schemes().iter().map(|(_, e)| e.value.rules).sum();
    assert_eq!(total_rules, db.sections().iter().map(|s| s.rules.len()).sum::<usize>());

    // Selectors and evaluators mirror the legacy `Selector` variants in order.
    let selectors: Vec<&str> = reg.selectors().iter().map(|(key, _)| key.as_str()).collect();
    assert_eq!(selectors, LEGACY_SELECTORS);
    let hp = reg.selector("HP_PCT_BELOW").expect("hp_pct_below");
    assert_eq!(hp.result, SelectorResultKind::Bool);
    assert!(hp.cache_per_tick, "legacy selectors are pure functions of the input");
    assert_eq!(hp.legacy.as_deref(), Some("hp_pct_below"));
    let evaluator = reg.evaluator("damaged_recent").expect("damaged_recent");
    assert!(evaluator.legacy);
    assert_eq!(evaluator.result, SelectorResultKind::Bool);

    // Perception channels mirror `SelectorInput`; memory windows the tick
    // constants.
    assert_eq!(reg.perception_channel("enemy_seen").unwrap().kind, SelectorResultKind::Bool);
    assert_eq!(reg.perception_channel("hp_pct").unwrap().kind, SelectorResultKind::Number);
    assert!(reg.perception_channel("no_such_channel").is_none());
    assert_eq!(reg.memory_window("damage").unwrap().window_ticks, DAMAGE_RECENT_TICKS);
    assert_eq!(reg.memory_window("HEARD").unwrap().window_ticks, HEARD_RECENT_TICKS);
    assert_eq!(
        reg.schemes().get_entry(&"walker".to_string()).unwrap().owner,
        Owner::builtin(BUILTIN_PROVIDER)
    );
    assert!(reg.validate().is_ok(), "builtins are self-consistent");
    assert!(reg.schemes().conflicts().is_empty());
}

#[test]
fn addon_override_deny_and_scope_cleanup() {
    let mut reg = AiRegistries::with_builtins();
    let mut ctx = Ctx::addon(addon("test_addon"));

    // A new typed selector with enum result and no per-tick caching.
    let selector = SelectorDef {
        name: "threat_level".to_string(),
        result: SelectorResultKind::Enum,
        cache_per_tick: false,
        legacy: None,
    };
    assert_eq!(reg.register_selector(selector, &mut ctx).unwrap(), RegisterOutcome::Inserted);
    assert_eq!(reg.selector("threat_level").unwrap().result, SelectorResultKind::Enum);
    assert_eq!(reg.counts().selectors, LEGACY_SELECTORS.len() + 1);

    // A matching evaluator keeps `validate` happy.
    let evaluator = EvaluatorDef {
        name: "threat_level".to_string(),
        result: SelectorResultKind::Enum,
        legacy: false,
    };
    assert_eq!(reg.register_evaluator(evaluator, &mut ctx).unwrap(), RegisterOutcome::Inserted);

    // Foreign override of a builtin scheme: replace + record the conflict.
    let scheme = SchemeDef {
        name: "walker".to_string(),
        default_section: "walker@default".to_string(),
        sections: vec!["walker@default".to_string(), "walker@patrol".to_string(), "walker@custom".to_string()],
        rules: 1,
    };
    assert_eq!(reg.register_scheme(scheme.clone(), &mut ctx).unwrap(), RegisterOutcome::ReplacedConflict);
    assert_eq!(reg.scheme("walker").unwrap().sections.len(), 3);
    assert_eq!(reg.schemes().conflicts().len(), 1);
    assert_eq!(reg.register_scheme(scheme, &mut ctx).unwrap(), RegisterOutcome::ReplacedSameOwner);
    assert_eq!(reg.schemes().conflicts().len(), 1);

    // Deny rejects a foreign duplicate.
    reg.schemes_mut().set_policy(ConflictPolicy::Deny);
    let err = reg
        .register_scheme(
            SchemeDef {
                name: "camper".to_string(),
                default_section: "camper@guard".to_string(),
                sections: Vec::new(),
                rules: 0,
            },
            &mut ctx,
        )
        .unwrap_err();
    assert!(matches!(err, RegistryError::Duplicate { .. }), "{err}");

    // A binder descriptor with two callbacks.
    let binder = BinderDef {
        name: "stalker_binder".to_string(),
        mask: "stalker".to_string(),
        callbacks: vec![BinderCallback::Spawn, BinderCallback::Update, BinderCallback::Save],
    };
    assert_eq!(reg.register_binder(binder, &mut ctx).unwrap(), RegisterOutcome::Inserted);
    assert_eq!(reg.counts().binders, 1);
    assert_eq!(reg.binder("STALKER_BINDER").unwrap().callbacks.len(), 3);

    // Scope cleanup removes everything the addon owns (the overridden scheme
    // moved to the addon owner).
    let scope = Scope::new(Owner::addon(addon("test_addon")));
    let removed = reg.remove_owner(scope.owner());
    assert_eq!(removed.schemes, 1);
    assert_eq!(removed.selectors, 1);
    assert_eq!(removed.evaluators, 1);
    assert_eq!(removed.binders, 1);
    assert!(reg.scheme("walker").is_none());
    assert!(reg.scheme("camper").is_some(), "untouched builtins stay");
    assert!(reg.selector("threat_level").is_none());
    assert!(reg.selector("always").is_some());
    assert!(reg.validate().is_ok());
}

#[test]
fn validate_reports_unknown_selector_and_empty_mask() {
    let mut reg = AiRegistries::with_builtins();
    let mut ctx = Ctx::addon(addon("test_addon"));
    reg.register_evaluator(
        EvaluatorDef {
            name: "orphan".to_string(),
            result: SelectorResultKind::Bool,
            legacy: false,
        },
        &mut ctx,
    )
    .unwrap();
    reg.register_binder(
        BinderDef {
            name: "empty".to_string(),
            mask: "  ".to_string(),
            callbacks: vec![BinderCallback::Offline],
        },
        &mut ctx,
    )
    .unwrap();
    let issues = reg.validate().unwrap_err();
    assert!(issues.contains(&AiRegistryIssue::UnknownSelector {
        evaluator: "orphan".to_string(),
    }));
    assert!(issues.contains(&AiRegistryIssue::EmptyMask {
        binder: "empty".to_string(),
    }));
    // Adding the selector resolves the evaluator issue.
    reg.register_selector(
        SelectorDef {
            name: "orphan".to_string(),
            result: SelectorResultKind::Bool,
            cache_per_tick: true,
            legacy: None,
        },
        &mut ctx,
    )
    .unwrap();
    let issues = reg.validate().unwrap_err();
    assert_eq!(
        issues,
        vec![AiRegistryIssue::EmptyMask {
            binder: "empty".to_string(),
        }]
    );
}

#[test]
fn patch_layer_applies_and_rolls_back_projected_records() {
    let reg = AiRegistries::with_builtins();
    let mut value = scheme_value(reg.scheme("walker").unwrap());
    assert_eq!(value.get("rules").and_then(Value::as_i64), Some(5));
    assert_eq!(
        value.get("default_section").and_then(Value::as_str),
        Some("walker@default")
    );

    let mut layer = PatchLayer::new();
    let mut ctx = Ctx::addon(addon("test_addon"));
    layer.push_with_ctx(
        PatchTarget::field(REGISTRY_SCHEMES, "walker", "rules"),
        PatchOp::Set(Value::Int(9)),
        &mut ctx,
    );
    layer.push_with_ctx(
        PatchTarget::field(REGISTRY_SCHEMES, "walker", "sections"),
        PatchOp::Append(Value::Str("walker@extra".into())),
        &mut ctx,
    );
    let report = layer
        .apply_record(REGISTRY_SCHEMES, "walker", &mut value, &|_| true)
        .unwrap();
    assert_eq!((report.applied, report.skipped), (2, 0));
    assert_eq!(value.get("rules").and_then(Value::as_i64), Some(9));
    assert_eq!(
        value.get("sections").and_then(Value::as_list).map(|list| list.len()),
        Some(3)
    );

    // Failing batch: rollback leaves the projected record untouched.
    let before = value.clone();
    let mut bad = PatchLayer::new();
    bad.push_with_ctx(
        PatchTarget::field(REGISTRY_SCHEMES, "walker", "rules"),
        PatchOp::Set(Value::Int(0)),
        &mut ctx,
    );
    bad.push_with_ctx(
        PatchTarget::field(REGISTRY_SCHEMES, "walker", "rules"),
        PatchOp::Append(Value::Int(1)),
        &mut ctx,
    );
    assert!(bad
        .apply_record(REGISTRY_SCHEMES, "walker", &mut value, &|_| true)
        .is_err());
    assert_eq!(value, before, "rollback");

    // The remaining projections expose the patchable fields.
    let selector = selector_value(reg.selector("always").unwrap());
    assert_eq!(selector.get("result").and_then(Value::as_str), Some("bool"));
    assert_eq!(selector.get("legacy").and_then(Value::as_str), Some("always"));
    let evaluator = evaluator_value(reg.evaluator("always").unwrap());
    assert_eq!(evaluator.get("legacy").and_then(Value::as_bool), Some(true));
    let binder = binder_value(&BinderDef {
        name: "b".to_string(),
        mask: "*.stalker".to_string(),
        callbacks: vec![BinderCallback::Spawn, BinderCallback::Destroy],
    });
    assert_eq!(
        binder.get("callbacks").and_then(Value::as_list).map(|l| l.len()),
        Some(2)
    );
    let perception = perception_value(&PerceptionDef {
        name: "hp_pct".to_string(),
        kind: SelectorResultKind::Number,
    });
    assert_eq!(perception.get("kind").and_then(Value::as_str), Some("number"));
    let memory = memory_value(&MemoryDef {
        name: "damage".to_string(),
        window_ticks: DAMAGE_RECENT_TICKS,
    });
    assert_eq!(
        memory.get("window_ticks").and_then(Value::as_i64),
        Some(DAMAGE_RECENT_TICKS as i64)
    );
}

#[test]
fn registries_are_send_sync_and_fit_the_hub() {
    fn assert_send_sync<T: Send + Sync>() {}
    assert_send_sync::<AiRegistries>();

    let hub = RegistryHub::new();
    let handle = AiRegistries::with_builtins().into_hub(&hub).unwrap();
    assert_eq!(handle.name(), "gwe-ai.registries");
    assert_eq!(handle.read().counts().schemes, SCHEME_COUNT);
    assert!(hub.contains::<AiRegistries>());
    assert_eq!(hub.names().len(), 1);
    assert!(AiRegistries::empty().into_hub(&hub).is_err());
    assert_eq!(AiRegistries::empty().counts().total(), 0);

    // The shared handle is usable from another thread.
    let shared = handle.clone();
    let selectors = std::thread::spawn(move || shared.read().counts().selectors)
        .join()
        .unwrap();
    assert_eq!(selectors, LEGACY_SELECTORS.len());
}
