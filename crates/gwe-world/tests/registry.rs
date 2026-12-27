//! Integration tests of the world simulation registries (plan 45 §4.7, API-2b).

use gwe_registry::{
    AddonId, ConflictPolicy, Ctx, Owner, PatchLayer, PatchOp, PatchTarget, RegistryError,
    RegistryHub, RegisterOutcome, Scope, Value,
};
use gwe_world::registry::{
    component_value, phase_value, system_value, ComponentDef, ComponentKind, SimPhaseDef, SystemDef,
    WorldRegistries, WorldRegistryError, WorldRegistryIssue, BUILTIN_PROVIDER, REGISTRY_PHASES,
};

fn addon(name: &str) -> AddonId {
    AddonId::parse(name).unwrap()
}

#[test]
fn builtins_match_sim_sets_components_and_systems() {
    let reg = WorldRegistries::with_builtins();
    let counts = reg.counts();
    assert_eq!(counts.phases, 3);
    assert_eq!(counts.components, 8, "5 components + 3 resources");
    assert_eq!(counts.systems, 3);
    assert_eq!(counts.total(), 14);

    // Phases follow the `SimSet` chain movement -> ai -> regen.
    let names: Vec<&str> = reg.phases().iter().map(|(key, _)| key.as_str()).collect();
    assert_eq!(names, ["movement", "ai", "regen"]);
    let movement = reg.phase("MOVEMENT").expect("movement");
    assert_eq!(movement.order, 0);
    assert!(movement.after.is_empty());
    assert_eq!(movement.budget_us, 0, "no phase budgets in gwe-world yet");
    assert_eq!(reg.phase("ai").unwrap().after, ["movement"]);
    assert_eq!(reg.phase("regen").unwrap().after, ["ai"]);
    assert_eq!(
        reg.phases().get_entry(&"ai".to_string()).unwrap().owner,
        Owner::builtin(BUILTIN_PROVIDER)
    );

    // Components and resources of the demo slice.
    let component_names: Vec<&str> = reg.components().iter().map(|(key, _)| key.as_str()).collect();
    assert_eq!(
        component_names,
        [
            "position",
            "velocity",
            "goal",
            "target",
            "agent",
            "fixed_delta",
            "ai_config",
            "health_regen"
        ]
    );
    let position = reg.component("POSITION").expect("position");
    assert_eq!(position.kind, ComponentKind::Component);
    assert!(!position.snapshot, "no component-level snapshot flags yet");
    assert_eq!(position.net_mask, 0, "no replication masks yet");
    assert_eq!(position.default.as_deref(), Some("Default (Vec3::ZERO)"));
    assert_eq!(reg.component("agent").unwrap().default, None);
    assert_eq!(reg.component("fixed_delta").unwrap().kind, ComponentKind::Resource);
    assert_eq!(reg.component("fixed_delta").unwrap().default, None);
    assert_eq!(
        reg.component("ai_config").unwrap().default.as_deref(),
        Some("combat_range=5, flee_health_fraction=0.25")
    );
    assert_eq!(
        reg.component("health_regen").unwrap().default.as_deref(),
        Some("hp_per_second=2")
    );
    assert!(reg.component("no_such_component").is_none());

    // Systems with the phase and the components they touch.
    let movement_system = reg.system("INTEGRATE_MOVEMENT").expect("integrate_movement");
    assert_eq!(movement_system.phase, "movement");
    assert_eq!(movement_system.reads, ["fixed_delta", "velocity"]);
    assert_eq!(movement_system.writes, ["position"]);
    let ai = reg.system("ai_step").unwrap();
    assert_eq!(ai.phase, "ai");
    assert!(ai.reads.contains(&"ai_config".to_string()));
    assert_eq!(ai.writes, ["agent"]);
    let regen = reg.system("regenerate_health").unwrap();
    assert_eq!(regen.phase, "regen");
    assert!(regen.reads.contains(&"health_regen".to_string()));

    assert!(reg.validate().is_ok(), "builtins are self-consistent");
    assert!(reg.phases().conflicts().is_empty());
}

#[test]
fn addon_phase_system_override_deny_and_scope_cleanup() {
    let mut reg = WorldRegistries::with_builtins();
    let mut ctx = Ctx::addon(addon("test_addon"));

    // A new component, phase and system owned by the addon.
    let component = ComponentDef {
        name: "stamina".to_string(),
        kind: ComponentKind::Component,
        snapshot: true,
        net_mask: 0b101,
        default: Some("Stamina(100.0)".to_string()),
    };
    assert_eq!(reg.register_component(component, &mut ctx).unwrap(), RegisterOutcome::Inserted);
    assert_eq!(reg.counts().components, 9);
    assert_eq!(reg.component("stamina").unwrap().net_mask, 0b101);

    let phase = SimPhaseDef {
        name: "stamina".to_string(),
        order: 3,
        after: vec!["regen".to_string()],
        budget_us: 500,
    };
    assert_eq!(reg.register_phase(phase, &mut ctx).unwrap(), RegisterOutcome::Inserted);
    let order: Vec<&str> = reg.phases().iter().map(|(key, _)| key.as_str()).collect();
    assert_eq!(order, ["movement", "ai", "regen", "stamina"]);

    let system = SystemDef {
        name: "stamina_regen".to_string(),
        phase: "stamina".to_string(),
        order: 0,
        reads: vec!["fixed_delta".to_string(), "stamina".to_string()],
        writes: vec!["stamina".to_string()],
    };
    assert_eq!(reg.register_system(system, &mut ctx).unwrap(), RegisterOutcome::Inserted);
    assert!(reg.validate().is_ok());

    // Foreign override of a builtin phase: replace + record the conflict.
    let override_phase = SimPhaseDef {
        name: "ai".to_string(),
        order: 1,
        after: vec!["movement".to_string()],
        budget_us: 1000,
    };
    assert_eq!(
        reg.register_phase(override_phase.clone(), &mut ctx).unwrap(),
        RegisterOutcome::ReplacedConflict
    );
    assert_eq!(reg.phase("ai").unwrap().budget_us, 1000);
    assert_eq!(reg.phases().conflicts().len(), 1);
    assert_eq!(
        reg.register_phase(override_phase, &mut ctx).unwrap(),
        RegisterOutcome::ReplacedSameOwner
    );
    assert_eq!(reg.phases().conflicts().len(), 1);

    // Deny rejects a foreign duplicate component.
    reg.components_mut().set_policy(ConflictPolicy::Deny);
    let err = reg
        .register_component(
            ComponentDef {
                name: "position".to_string(),
                kind: ComponentKind::Component,
                snapshot: false,
                net_mask: 0,
                default: None,
            },
            &mut ctx,
        )
        .unwrap_err();
    assert!(matches!(err, RegistryError::Duplicate { .. }), "{err}");

    // Scope cleanup removes everything the addon owns (the overridden phase
    // moved to the addon owner).
    let scope = Scope::new(Owner::addon(addon("test_addon")));
    let removed = reg.remove_owner(scope.owner());
    assert_eq!(removed.phases, 2, "stamina + the overridden ai");
    assert_eq!(removed.components, 1);
    assert_eq!(removed.systems, 1);
    assert!(reg.phase("stamina").is_none());
    assert!(reg.phase("ai").is_none());
    assert!(reg.phase("movement").is_some(), "untouched builtins stay");
    assert!(reg.system("stamina_regen").is_none());
    assert!(reg.system("ai_step").is_some());
    // The override moved the `ai` phase to the addon, so removing the addon
    // removes the phase: the builtin `ai_step` system now points at it.
    let issues = reg.validate().unwrap_err();
    assert!(issues.contains(&WorldRegistryIssue::UnknownPhase {
        system: "ai_step".to_string(),
        phase: "ai".to_string(),
    }));
}

#[test]
fn validate_reports_unknown_phase_component_and_dependency() {
    let mut reg = WorldRegistries::with_builtins();
    let mut ctx = Ctx::addon(addon("test_addon"));
    reg.register_system(
        SystemDef {
            name: "broken".to_string(),
            phase: "ghost".to_string(),
            order: 0,
            reads: vec!["no_such_component".to_string()],
            writes: Vec::new(),
        },
        &mut ctx,
    )
    .unwrap();
    reg.register_phase(
        SimPhaseDef {
            name: "orphan_phase".to_string(),
            order: 9,
            after: vec!["ghost".to_string()],
            budget_us: 0,
        },
        &mut ctx,
    )
    .unwrap();
    let issues = reg.validate().unwrap_err();
    assert!(issues.contains(&WorldRegistryIssue::UnknownPhase {
        system: "broken".to_string(),
        phase: "ghost".to_string(),
    }));
    assert!(issues.contains(&WorldRegistryIssue::UnknownComponent {
        system: "broken".to_string(),
        component: "no_such_component".to_string(),
    }));
    assert!(issues.contains(&WorldRegistryIssue::UnknownDependency {
        phase: "orphan_phase".to_string(),
        after: "ghost".to_string(),
    }));
}

#[test]
fn patch_layer_applies_and_rolls_back_projected_records() {
    let reg = WorldRegistries::with_builtins();
    let mut value = phase_value(reg.phase("ai").unwrap());
    assert_eq!(value.get("order").and_then(Value::as_i64), Some(1));
    assert_eq!(value.get("budget_us").and_then(Value::as_i64), Some(0));

    let mut layer = PatchLayer::new();
    let mut ctx = Ctx::addon(addon("test_addon"));
    layer.push_with_ctx(
        PatchTarget::field(REGISTRY_PHASES, "ai", "budget_us"),
        PatchOp::Set(Value::Int(250)),
        &mut ctx,
    );
    layer.push_with_ctx(
        PatchTarget::field(REGISTRY_PHASES, "ai", "after"),
        PatchOp::Append(Value::Str("movement".into())),
        &mut ctx,
    );
    let report = layer
        .apply_record(REGISTRY_PHASES, "ai", &mut value, &|_| true)
        .unwrap();
    assert_eq!((report.applied, report.skipped), (2, 0));
    assert_eq!(value.get("budget_us").and_then(Value::as_i64), Some(250));
    assert_eq!(
        value.get("after").and_then(Value::as_list).map(|list| list.len()),
        Some(2)
    );

    // Failing batch: rollback leaves the projected record untouched.
    let before = value.clone();
    let mut bad = PatchLayer::new();
    bad.push_with_ctx(
        PatchTarget::field(REGISTRY_PHASES, "ai", "budget_us"),
        PatchOp::Set(Value::Int(1)),
        &mut ctx,
    );
    bad.push_with_ctx(
        PatchTarget::field(REGISTRY_PHASES, "ai", "budget_us"),
        PatchOp::Append(Value::Int(1)),
        &mut ctx,
    );
    assert!(bad
        .apply_record(REGISTRY_PHASES, "ai", &mut value, &|_| true)
        .is_err());
    assert_eq!(value, before, "rollback");

    // The component and system projections expose the patchable fields.
    let component = component_value(reg.component("agent").unwrap());
    assert_eq!(component.get("kind").and_then(Value::as_str), Some("component"));
    assert_eq!(component.get("net_mask").and_then(Value::as_i64), Some(0));
    assert_eq!(component.get("default"), Some(&Value::Null));
    let system = system_value(reg.system("ai_step").unwrap());
    assert_eq!(system.get("phase").and_then(Value::as_str), Some("ai"));
    assert_eq!(
        system.get("writes").and_then(Value::as_list).map(|l| l.len()),
        Some(1)
    );
}

#[test]
fn registries_are_send_sync_and_fit_the_hub() {
    fn assert_send_sync<T: Send + Sync>() {}
    assert_send_sync::<WorldRegistries>();

    let hub = RegistryHub::new();
    let handle = WorldRegistries::with_builtins().into_hub(&hub).unwrap();
    assert_eq!(handle.name(), "gwe-world.registries");
    assert_eq!(handle.read().counts().phases, 3);
    assert!(hub.contains::<WorldRegistries>());
    assert_eq!(hub.names().len(), 1);
    assert!(WorldRegistries::empty().into_hub(&hub).is_err());
    assert_eq!(WorldRegistries::empty().counts().total(), 0);

    // The shared handle is usable from another thread.
    let shared = handle.clone();
    let systems = std::thread::spawn(move || shared.read().counts().systems)
        .join()
        .unwrap();
    assert_eq!(systems, 3);
}

/// Plan 79/I4: a phase dependency cycle (and a self-reference) is rejected
/// before publication and reported by `validate` with the chain of names.
#[test]
fn phase_cycles_and_self_references_are_rejected_before_publication() {
    let mut reg = WorldRegistries::with_builtins();
    let mut ctx = Ctx::addon(addon("cycle_addon"));

    // Two phases with no dependencies register fine.
    for name in ["loop_a", "loop_b"] {
        assert_eq!(
            reg.register_phase(
                SimPhaseDef {
                    name: name.to_string(),
                    order: 10,
                    after: Vec::new(),
                    budget_us: 0,
                },
                &mut ctx,
            )
            .unwrap(),
            RegisterOutcome::Inserted
        );
    }
    // loop_a after loop_b is acyclic and accepted.
    reg.register_phase(
        SimPhaseDef {
            name: "loop_a".to_string(),
            order: 10,
            after: vec!["loop_b".to_string()],
            budget_us: 0,
        },
        &mut ctx,
    )
    .unwrap();
    assert_eq!(reg.phase("loop_a").unwrap().after, ["loop_b"]);

    // loop_b after loop_a closes the cycle: nothing is published.
    let version = reg.phases().version();
    let err = reg
        .register_phase(
            SimPhaseDef {
                name: "loop_b".to_string(),
                order: 10,
                after: vec!["loop_a".to_string()],
                budget_us: 0,
            },
            &mut ctx,
        )
        .unwrap_err();
    assert_eq!(
        err,
        WorldRegistryError::PhaseCycle {
            chain: vec!["loop_a".into(), "loop_b".into(), "loop_a".into()],
        },
        "{err}"
    );
    assert!(reg.phase("loop_b").unwrap().after.is_empty(), "old schedule kept");
    assert_eq!(reg.phases().version(), version, "failed registration changes nothing");
    assert!(reg.validate().is_ok(), "the published schedule stays acyclic");

    // A self-reference is a cycle of length one and is rejected too.
    let err = reg
        .register_phase(
            SimPhaseDef {
                name: "selfy".to_string(),
                order: 20,
                after: vec!["selfy".to_string()],
                budget_us: 0,
            },
            &mut ctx,
        )
        .unwrap_err();
    assert_eq!(
        err,
        WorldRegistryError::PhaseCycle {
            chain: vec!["selfy".into(), "selfy".into()],
        }
    );
    assert!(reg.phase("selfy").is_none(), "self-referencing phase not published");
    assert_eq!(reg.phases().version(), version);

    // An override of a builtin phase that would close a cycle is rejected as
    // well and leaves the builtin's previous dependency in place.
    let before = reg.phase("movement").unwrap().clone();
    let err = reg
        .register_phase(
            SimPhaseDef {
                name: "movement".to_string(),
                order: 0,
                after: vec!["ai".to_string()],
                budget_us: 0,
            },
            &mut ctx,
        )
        .unwrap_err();
    assert_eq!(
        err,
        WorldRegistryError::PhaseCycle {
            chain: vec!["ai".into(), "movement".into(), "ai".into()],
        },
        "movement after ai closes the movement -> ai cycle"
    );
    assert_eq!(
        reg.phase("movement").unwrap(),
        &before,
        "the rejected override left the builtin schedule intact"
    );
    assert!(reg.validate().is_ok());

    // A cycle injected directly through the mutable registry is reported by
    // validate with its chain.
    reg.phases_mut()
        .register_ordered(
            "loop_b".to_string(),
            SimPhaseDef {
                name: "loop_b".to_string(),
                order: 10,
                after: vec!["loop_a".to_string()],
                budget_us: 0,
            },
            10,
            &mut ctx,
        )
        .unwrap();
    let issues = reg.validate().unwrap_err();
    assert!(
        issues.contains(&WorldRegistryIssue::PhaseCycle {
            chain: vec!["loop_a".into(), "loop_b".into(), "loop_a".into()],
        }),
        "{issues:?}"
    );
}
