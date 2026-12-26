//! Integration tests of the navigation registries (plan 45 §4.7, API-2b).

use gwe_nav::registry::{
    area_cost_value, filter_value, link_value, AreaCostDef, NavFilterDef, NavLinkDef, NavLinkKind,
    NavRegistries, NavRegistryIssue, BUILTIN_PROVIDER, FILTER_DEFAULT, FILTER_NO_STEEP,
    REGISTRY_FILTERS,
};
use gwe_nav::{
    PathLimits, PathOptions, SteepThreshold, DEFAULT_MAX_EXPANSIONS, DEFAULT_SNAP_DISTANCE,
};
use gwe_registry::{
    AddonId, ConflictPolicy, Ctx, Owner, PatchLayer, PatchOp, PatchTarget, RegistryError,
    RegistryHub, RegisterOutcome, Scope, Value,
};

fn addon(name: &str) -> AddonId {
    AddonId::parse(name).unwrap()
}

#[test]
fn builtins_match_filter_and_link_defaults() {
    let reg = NavRegistries::with_builtins();
    let counts = reg.counts();
    assert_eq!(counts.filters, 2);
    assert_eq!(counts.links, 2);
    assert_eq!(counts.areas, 1);
    assert_eq!(counts.total(), 5);

    // The neutral profile mirrors `PathOptions::default`/`PathLimits::default`.
    let names: Vec<&str> = reg.filters().iter().map(|(key, _)| key.as_str()).collect();
    assert_eq!(names, [FILTER_DEFAULT, FILTER_NO_STEEP]);
    let neutral = reg.filter("DEFAULT").expect("default filter");
    assert!(neutral.allow_steep);
    assert_eq!(neutral.steep_penalty, PathOptions::default().steep_penalty);
    assert_eq!(neutral.steep, SteepThreshold::DEFAULT);
    assert_eq!(neutral.steep.max_dy, 0.8);
    assert_eq!(neutral.steep.max_angle_deg, 45.0);
    assert_eq!(neutral.limits, PathLimits::default());
    assert_eq!(neutral.limits.max_expansions, DEFAULT_MAX_EXPANSIONS);
    assert_eq!(neutral.limits.snap_distance, DEFAULT_SNAP_DISTANCE);
    let no_steep = reg.filter(FILTER_NO_STEEP).expect("no_steep filter");
    assert!(!no_steep.allow_steep);
    assert_eq!(no_steep.steep_penalty, 1.0);
    assert_eq!(
        reg.filters().get_entry(&"default".to_string()).unwrap().owner,
        Owner::builtin(BUILTIN_PROVIDER)
    );

    // Link kinds: flat and steep, both passable and cost-neutral.
    assert_eq!(reg.link("flat").unwrap().kind, NavLinkKind::Flat);
    assert_eq!(reg.link("STEEP").unwrap().kind, NavLinkKind::Steep);
    let steep = reg.link("steep").unwrap();
    assert!(steep.passable);
    assert_eq!(steep.cost_scale, 1.0);
    assert_eq!((steep.from, steep.to), (None, None));
    assert!(reg.link("no_such_link").is_none());

    // Neutral area cost.
    let area = reg.area("DEFAULT").expect("default area");
    assert_eq!(area.cost_scale, 1.0);
    assert_eq!(reg.area_cost_scale("default"), 1.0);
    assert_eq!(reg.area_cost_scale("unknown_area"), 1.0);
    assert!(reg.validate().is_ok(), "builtins are self-consistent");
    assert!(reg.filters().conflicts().is_empty());
}

#[test]
fn addon_records_override_deny_and_scope_cleanup() {
    let mut reg = NavRegistries::with_builtins();
    let mut ctx = Ctx::addon(addon("test_addon"));

    // A concrete door link owned by the addon.
    let door = NavLinkDef {
        name: "door_bunker".to_string(),
        kind: NavLinkKind::Flat,
        passable: false,
        cost_scale: 2.0,
        from: Some(10),
        to: Some(20),
    };
    assert_eq!(reg.register_link(door, &mut ctx).unwrap(), RegisterOutcome::Inserted);
    assert_eq!(reg.counts().links, 3);
    let stored = reg.link("DOOR_BUNKER").expect("door_bunker");
    assert!(!stored.passable);
    assert_eq!((stored.from, stored.to), (Some(10), Some(20)));

    // A swamps area cost.
    let swamp = AreaCostDef {
        name: "swamp".to_string(),
        cost_scale: 3.5,
    };
    assert_eq!(reg.register_area(swamp, &mut ctx).unwrap(), RegisterOutcome::Inserted);
    assert_eq!(reg.area_cost_scale("SWAMP"), 3.5);

    // Foreign override of a builtin filter: replace + record the conflict.
    let custom = NavFilterDef {
        name: FILTER_DEFAULT.to_string(),
        allow_steep: false,
        steep_penalty: 2.5,
        steep: SteepThreshold::DEFAULT,
        limits: PathLimits::default().max_expansions(512),
    };
    assert_eq!(
        reg.register_filter(custom.clone(), &mut ctx).unwrap(),
        RegisterOutcome::ReplacedConflict
    );
    assert_eq!(reg.filter(FILTER_DEFAULT).unwrap().limits.max_expansions, 512);
    assert_eq!(reg.filters().conflicts().len(), 1);
    assert_eq!(
        reg.register_filter(custom, &mut ctx).unwrap(),
        RegisterOutcome::ReplacedSameOwner
    );
    assert_eq!(reg.filters().conflicts().len(), 1);

    // Deny rejects a foreign duplicate area.
    reg.areas_mut().set_policy(ConflictPolicy::Deny);
    let err = reg
        .register_area(
            AreaCostDef {
                name: "default".to_string(),
                cost_scale: 9.0,
            },
            &mut ctx,
        )
        .unwrap_err();
    assert!(matches!(err, RegistryError::Duplicate { .. }), "{err}");

    // Scope cleanup removes everything the addon owns (the overridden filter
    // moved to the addon owner).
    let scope = Scope::new(Owner::addon(addon("test_addon")));
    let removed = reg.remove_owner(scope.owner());
    assert_eq!(removed.filters, 1);
    assert_eq!(removed.links, 1);
    assert_eq!(removed.areas, 1);
    assert!(reg.filter(FILTER_DEFAULT).is_none());
    assert!(reg.filter(FILTER_NO_STEEP).is_some(), "untouched builtins stay");
    assert!(reg.link("door_bunker").is_none());
    assert!(reg.link("flat").is_some());
    assert!(reg.area("swamp").is_none());
    assert_eq!(reg.area_cost_scale("swamp"), 1.0);
    assert!(reg.validate().is_ok());
}

#[test]
fn validate_reports_incomplete_link_and_invalid_scale() {
    let mut reg = NavRegistries::with_builtins();
    let mut ctx = Ctx::addon(addon("test_addon"));
    reg.register_link(
        NavLinkDef {
            name: "half".to_string(),
            kind: NavLinkKind::Steep,
            passable: true,
            cost_scale: 1.0,
            from: Some(1),
            to: None,
        },
        &mut ctx,
    )
    .unwrap();
    reg.register_area(
        AreaCostDef {
            name: "broken".to_string(),
            cost_scale: 0.0,
        },
        &mut ctx,
    )
    .unwrap();
    let issues = reg.validate().unwrap_err();
    assert!(issues.contains(&NavRegistryIssue::IncompleteLink {
        key: "half".to_string(),
    }));
    assert!(issues.contains(&NavRegistryIssue::InvalidCostScale {
        key: "broken".to_string(),
        scale: 0.0,
    }));
}

#[test]
fn patch_layer_applies_and_rolls_back_projected_records() {
    let reg = NavRegistries::with_builtins();
    let mut value = filter_value(reg.filter(FILTER_DEFAULT).unwrap());
    assert_eq!(value.get("allow_steep").and_then(Value::as_bool), Some(true));
    assert_eq!(
        value.get("max_expansions").and_then(Value::as_i64),
        Some(i64::from(DEFAULT_MAX_EXPANSIONS))
    );
    let max_dy = value.get("max_dy").and_then(Value::as_f64).unwrap();
    assert!((max_dy - f64::from(SteepThreshold::DEFAULT.max_dy)).abs() < 1e-9);

    let mut layer = PatchLayer::new();
    let mut ctx = Ctx::addon(addon("test_addon"));
    layer.push_with_ctx(
        PatchTarget::field(REGISTRY_FILTERS, FILTER_DEFAULT, "allow_steep"),
        PatchOp::Set(Value::Bool(false)),
        &mut ctx,
    );
    layer.push_with_ctx(
        PatchTarget::field(REGISTRY_FILTERS, FILTER_DEFAULT, "steep_penalty"),
        PatchOp::Set(Value::Float(4.0)),
        &mut ctx,
    );
    let report = layer
        .apply_record(REGISTRY_FILTERS, FILTER_DEFAULT, &mut value, &|_| true)
        .unwrap();
    assert_eq!((report.applied, report.skipped), (2, 0));
    assert_eq!(value.get("allow_steep").and_then(Value::as_bool), Some(false));
    assert_eq!(value.get("steep_penalty").and_then(Value::as_f64), Some(4.0));

    // Failing batch: rollback leaves the projected record untouched.
    let before = value.clone();
    let mut bad = PatchLayer::new();
    bad.push_with_ctx(
        PatchTarget::field(REGISTRY_FILTERS, FILTER_DEFAULT, "steep_penalty"),
        PatchOp::Set(Value::Float(1.0)),
        &mut ctx,
    );
    bad.push_with_ctx(
        PatchTarget::field(REGISTRY_FILTERS, FILTER_DEFAULT, "steep_penalty"),
        PatchOp::Append(Value::Int(1)),
        &mut ctx,
    );
    assert!(bad
        .apply_record(REGISTRY_FILTERS, FILTER_DEFAULT, &mut value, &|_| true)
        .is_err());
    assert_eq!(value, before, "rollback");

    // The link and area projections expose the patchable fields.
    let link = link_value(reg.link("steep").unwrap());
    assert_eq!(link.get("kind").and_then(Value::as_str), Some("steep"));
    assert_eq!(link.get("from"), Some(&Value::Null));
    let door = link_value(&NavLinkDef {
        name: "door".to_string(),
        kind: NavLinkKind::Flat,
        passable: false,
        cost_scale: 1.5,
        from: Some(3),
        to: Some(4),
    });
    assert_eq!(door.get("from").and_then(Value::as_i64), Some(3));
    assert_eq!(door.get("passable").and_then(Value::as_bool), Some(false));
    let area = area_cost_value(&AreaCostDef {
        name: "swamp".to_string(),
        cost_scale: 2.0,
    });
    assert_eq!(area.get("cost_scale").and_then(Value::as_f64), Some(2.0));
}

#[test]
fn registries_are_send_sync_and_fit_the_hub() {
    fn assert_send_sync<T: Send + Sync>() {}
    assert_send_sync::<NavRegistries>();

    let hub = RegistryHub::new();
    let handle = NavRegistries::with_builtins().into_hub(&hub).unwrap();
    assert_eq!(handle.name(), "gwe-nav.registries");
    assert_eq!(handle.read().counts().filters, 2);
    assert!(hub.contains::<NavRegistries>());
    assert_eq!(hub.names().len(), 1);
    assert!(NavRegistries::empty().into_hub(&hub).is_err());
    assert_eq!(NavRegistries::empty().counts().total(), 0);

    // The shared handle is usable from another thread.
    let shared = handle.clone();
    let links = std::thread::spawn(move || shared.read().counts().links)
        .join()
        .unwrap();
    assert_eq!(links, 2);
}
