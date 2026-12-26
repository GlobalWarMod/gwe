//! Integration tests of the GOAP registries (plan 45 §4.6, API-2b).

use gwe_goap::registry::{
    action_value, domain_value, evaluator_value, goal_value, planner_value, property_value,
    EvaluatorKind, GoapActionDef, GoapDomainDef, GoapGoalDef, GoapPlannerDef, GoapRegistries,
    GoapRegistryIssue, WorldPropertyDef, WorldPropertyKind, BUILTIN_PROVIDER, PLANNER_DEFAULT,
    REGISTRY_ACTIONS,
};
use gwe_goap::demo::{stalker_domain, synthetic_domain};
use gwe_goap::{
    ActionDef, Condition, CostDef, Domain, Effect, GoalDef, PlanLimits, PriorityDef,
    DEFAULT_MAX_DEPTH, DEFAULT_MAX_EXPANSIONS,
};
use gwe_registry::{
    AddonId, ConflictPolicy, Ctx, Owner, PatchLayer, PatchOp, PatchTarget, RegistryError,
    RegistryHub, RegisterOutcome, Scope, Value,
};

fn addon(name: &str) -> AddonId {
    AddonId::parse(name).unwrap()
}

fn dynamic_evaluators(domain: &Domain) -> usize {
    let costs = domain
        .actions()
        .iter()
        .filter(|action| matches!(action.cost, CostDef::Dynamic(_)))
        .count();
    let priorities = domain
        .goals()
        .iter()
        .filter(|goal| matches!(goal.priority, PriorityDef::Dynamic(_)))
        .count();
    costs + priorities
}

#[test]
fn builtins_mirror_the_three_builtin_domains() {
    let reg = GoapRegistries::with_builtins();
    let npc = gwe_goap::sim::sim_domain();
    let synthetic = synthetic_domain();
    let stalker = stalker_domain();

    let counts = reg.counts();
    assert_eq!(counts.domains, 3);
    assert_eq!(
        counts.actions,
        npc.actions().len() + synthetic.actions().len() + stalker.actions().len()
    );
    assert_eq!(counts.actions, 8 + 28 + 9);
    assert_eq!(
        counts.goals,
        npc.goals().len() + synthetic.goals().len() + stalker.goals().len()
    );
    assert_eq!(counts.goals, 3 + 8 + 4);
    assert_eq!(counts.evaluators, dynamic_evaluators(&npc) + dynamic_evaluators(&synthetic) + dynamic_evaluators(&stalker));
    assert_eq!(counts.planners, 1);
    assert_eq!(counts.properties, 11 + 22 + 10);
    assert!(reg.validate().is_ok(), "builtins are self-consistent");
    assert!(reg.actions().conflicts().is_empty());

    // Domain records carry the real counts and source.
    let npc_def = reg.domain("NPC").expect("npc");
    assert_eq!(npc_def.name, "npc");
    assert_eq!((npc_def.actions, npc_def.goals), (8, 3));
    assert_eq!(npc_def.properties, 11);
    assert_eq!(npc_def.source, "gwe-goap::sim::sim_domain");
    assert_eq!(reg.domain("stalker").unwrap().source, "gwe-goap::demo::stalker_domain");
    assert_eq!(
        reg.domains().get_entry(&"npc".to_string()).unwrap().owner,
        Owner::builtin(BUILTIN_PROVIDER)
    );
    assert!(reg.domain("no_such_domain").is_none());

    // Actions of a domain keep the domain order.
    let npc_actions: Vec<&str> = reg
        .actions()
        .iter()
        .filter(|(_, entry)| entry.value.domain == "npc")
        .map(|(key, _)| key.as_str())
        .collect();
    let expected: Vec<String> = npc
        .actions()
        .iter()
        .map(|action| format!("npc.{}", action.name.to_ascii_lowercase()))
        .collect();
    assert_eq!(npc_actions, expected);

    // Action records resolve their world properties through the table.
    let choose = reg.action("npc", "choose_point").expect("choose_point");
    assert_eq!(choose.id, 0);
    assert_eq!(choose.cost, Some(0.5));
    assert_eq!(choose.preconditions, ["npc.has_point"]);
    assert_eq!(choose.effects, ["npc.has_point", "npc.at_point"]);
    let heal = reg.action("npc", "heal").unwrap();
    assert!(heal.preconditions.contains(&"npc.low_hp".to_string()));
    assert!(heal.effects.contains(&"npc.hp".to_string()));

    // Goals reference their condition properties; dynamic priorities have
    // evaluator records.
    let combat = reg.goal("npc", "combat").expect("combat");
    assert_eq!(combat.id, 0);
    assert_eq!(combat.priority, None, "dynamic utility function");
    assert!(combat.properties.contains(&"npc.enemy_dead".to_string()));
    assert!(reg.evaluator("npc.combat.priority").is_some());
    assert_eq!(
        reg.evaluator("npc.combat.priority").unwrap().kind,
        EvaluatorKind::Priority
    );

    // World properties keep their kind and index.
    let hp = reg.property("npc", "hp").expect("npc.hp");
    assert_eq!(hp.kind, WorldPropertyKind::Number);
    assert_eq!(hp.index, 0);
    let alert = reg.property("npc", "alert").unwrap();
    assert_eq!(alert.kind, WorldPropertyKind::Fact);
    assert_eq!(alert.index, 3);

    // The built-in planner carries the real default limits.
    let planner = reg.planner(PLANNER_DEFAULT).expect("default planner");
    assert_eq!(planner.limits, PlanLimits::default());
    assert_eq!(planner.limits.max_expansions, DEFAULT_MAX_EXPANSIONS);
    assert_eq!(planner.limits.max_depth, DEFAULT_MAX_DEPTH);
    assert!(planner.supports_batch && planner.time_sliced);
}

#[test]
fn addon_domain_override_deny_and_scope_cleanup() {
    let mut reg = GoapRegistries::with_builtins();
    let mut ctx = Ctx::addon(addon("test_addon"));

    // A small addon domain registered through the same path as the builtins.
    let mut domain = Domain::new();
    domain.add_action(
        ActionDef::new("loot")
            .pre(Condition::new().forbid(0))
            .eff(Effect::new().set(0))
            .cost(2.0),
    );
    domain.add_goal(
        GoalDef::new("looted")
            .condition(Condition::new().require(0))
            .priority(5.0),
    );
    let table = [("has_loot", WorldPropertyKind::Fact, 0u32)];
    let registered = reg.register_domain("test", &domain, "test_addon", &table, &mut ctx);
    // 1 property + 1 action + 1 goal + 1 domain record.
    assert_eq!(registered, 4);
    assert_eq!(reg.domain("test").unwrap().actions, 1);
    assert_eq!(reg.action("test", "loot").unwrap().cost, Some(2.0));
    assert_eq!(reg.goal("test", "looted").unwrap().priority, Some(5.0));
    assert!(reg.property("test", "has_loot").is_some());
    assert!(reg.validate().is_ok());

    // Foreign override of a builtin action: replace + record the conflict.
    let override_def = GoapActionDef {
        name: "choose_point".to_string(),
        domain: "npc".to_string(),
        id: 0,
        cost: Some(9.0),
        executor: gwe_goap::ExecutorKind::Native,
        tags: 1,
        preconditions: vec!["npc.has_point".to_string()],
        effects: vec!["npc.has_point".to_string()],
    };
    assert_eq!(
        reg.register_action(override_def.clone(), &mut ctx).unwrap(),
        RegisterOutcome::ReplacedConflict
    );
    assert_eq!(reg.action("npc", "choose_point").unwrap().cost, Some(9.0));
    assert_eq!(reg.actions().conflicts().len(), 1);
    assert_eq!(
        reg.register_action(override_def, &mut ctx).unwrap(),
        RegisterOutcome::ReplacedSameOwner
    );
    assert_eq!(reg.actions().conflicts().len(), 1);

    // Deny rejects a foreign duplicate goal.
    reg.goals_mut().set_policy(ConflictPolicy::Deny);
    let err = reg
        .register_goal(
            GoapGoalDef {
                name: "combat".to_string(),
                domain: "npc".to_string(),
                id: 0,
                priority: Some(1.0),
                interrupt: false,
                properties: Vec::new(),
            },
            &mut ctx,
        )
        .unwrap_err();
    assert!(matches!(err, RegistryError::Duplicate { .. }), "{err}");

    // Scope cleanup removes every addon record (the overridden action moved to
    // the addon owner).
    let scope = Scope::new(Owner::addon(addon("test_addon")));
    let removed = reg.remove_owner(scope.owner());
    assert_eq!(removed.domains, 1);
    assert_eq!(removed.actions, 2, "test.loot + the overridden npc.choose_point");
    assert_eq!(removed.goals, 1);
    assert_eq!(removed.properties, 1);
    assert!(reg.domain("test").is_none());
    assert!(reg.action("npc", "choose_point").is_none());
    assert!(reg.action("npc", "heal").is_some(), "untouched builtins stay");
    assert!(reg.validate().is_ok());
}

#[test]
fn validate_reports_unknown_domain_and_property() {
    let mut reg = GoapRegistries::with_builtins();
    let mut ctx = Ctx::addon(addon("test_addon"));
    reg.register_action(
        GoapActionDef {
            name: "orphan".to_string(),
            domain: "ghost".to_string(),
            id: 0,
            cost: Some(1.0),
            executor: gwe_goap::ExecutorKind::Native,
            tags: 0,
            preconditions: vec!["npc.no_such_property".to_string()],
            effects: Vec::new(),
        },
        &mut ctx,
    )
    .unwrap();
    reg.register_goal(
        GoapGoalDef {
            name: "broken".to_string(),
            domain: "npc".to_string(),
            id: 99,
            priority: Some(1.0),
            interrupt: false,
            properties: vec!["npc.missing".to_string()],
        },
        &mut ctx,
    )
    .unwrap();
    let issues = reg.validate().unwrap_err();
    assert!(issues.contains(&GoapRegistryIssue::UnknownDomain {
        registry: REGISTRY_ACTIONS.to_string(),
        key: "ghost.orphan".to_string(),
        domain: "ghost".to_string(),
    }));
    assert!(issues.contains(&GoapRegistryIssue::UnknownProperty {
        registry: REGISTRY_ACTIONS.to_string(),
        key: "ghost.orphan".to_string(),
        property: "npc.no_such_property".to_string(),
    }));
    assert!(issues.iter().any(|issue| matches!(
        issue,
        GoapRegistryIssue::UnknownProperty { property, .. } if property == "npc.missing"
    )));
}

#[test]
fn patch_layer_applies_and_rolls_back_projected_records() {
    let reg = GoapRegistries::with_builtins();
    let mut value = action_value(reg.action("npc", "choose_point").unwrap());
    assert_eq!(value.get("cost").and_then(Value::as_f64), Some(0.5));
    assert_eq!(value.get("cost_kind").and_then(Value::as_str), Some("static"));

    let mut layer = PatchLayer::new();
    let mut ctx = Ctx::addon(addon("test_addon"));
    layer.push_with_ctx(
        PatchTarget::field(REGISTRY_ACTIONS, "npc.choose_point", "cost"),
        PatchOp::Set(Value::Float(3.5)),
        &mut ctx,
    );
    layer.push_with_ctx(
        PatchTarget::field(REGISTRY_ACTIONS, "npc.choose_point", "tags"),
        PatchOp::Set(Value::Int(7)),
        &mut ctx,
    );
    let report = layer
        .apply_record(REGISTRY_ACTIONS, "npc.choose_point", &mut value, &|_| true)
        .unwrap();
    assert_eq!((report.applied, report.skipped), (2, 0));
    assert_eq!(value.get("cost").and_then(Value::as_f64), Some(3.5));
    assert_eq!(value.get("tags").and_then(Value::as_i64), Some(7));

    // Failing batch: rollback leaves the projected record untouched.
    let before = value.clone();
    let mut bad = PatchLayer::new();
    bad.push_with_ctx(
        PatchTarget::field(REGISTRY_ACTIONS, "npc.choose_point", "cost"),
        PatchOp::Set(Value::Float(1.0)),
        &mut ctx,
    );
    bad.push_with_ctx(
        PatchTarget::field(REGISTRY_ACTIONS, "npc.choose_point", "cost"),
        PatchOp::Append(Value::Int(1)),
        &mut ctx,
    );
    assert!(bad
        .apply_record(REGISTRY_ACTIONS, "npc.choose_point", &mut value, &|_| true)
        .is_err());
    assert_eq!(value, before, "rollback");

    // The remaining projections expose the patchable fields.
    let domain_projection = domain_value(reg.domain("npc").unwrap());
    assert_eq!(domain_projection.get("actions").and_then(Value::as_i64), Some(8));
    let goal_projection = goal_value(reg.goal("npc", "combat").unwrap());
    assert_eq!(goal_projection.get("priority_kind").and_then(Value::as_str), Some("dynamic"));
    assert_eq!(goal_projection.get("interrupt").and_then(Value::as_bool), Some(true));
    let evaluator_projection = evaluator_value(reg.evaluator("npc.combat.priority").unwrap());
    assert_eq!(evaluator_projection.get("kind").and_then(Value::as_str), Some("priority"));
    let planner_projection = planner_value(&GoapPlannerDef {
        name: "custom".to_string(),
        limits: PlanLimits::default().max_expansions(64),
        supports_batch: false,
        time_sliced: true,
    });
    assert_eq!(
        planner_projection.get("max_expansions").and_then(Value::as_i64),
        Some(64)
    );
    let property_projection = property_value(&WorldPropertyDef {
        domain: "npc".to_string(),
        name: "hp".to_string(),
        kind: WorldPropertyKind::Number,
        index: 0,
    });
    assert_eq!(property_projection.get("kind").and_then(Value::as_str), Some("number"));
}

#[test]
fn registries_are_send_sync_and_fit_the_hub() {
    fn assert_send_sync<T: Send + Sync>() {}
    assert_send_sync::<GoapRegistries>();

    let hub = RegistryHub::new();
    let handle = GoapRegistries::with_builtins().into_hub(&hub).unwrap();
    assert_eq!(handle.name(), "gwe-goap.registries");
    assert_eq!(handle.read().counts().domains, 3);
    assert!(hub.contains::<GoapRegistries>());
    assert_eq!(hub.names().len(), 1);
    assert!(GoapRegistries::empty().into_hub(&hub).is_err());
    assert_eq!(GoapRegistries::empty().counts().total(), 0);

    // The shared handle is usable from another thread.
    let shared = handle.clone();
    let actions = std::thread::spawn(move || shared.read().counts().actions)
        .join()
        .unwrap();
    assert_eq!(actions, 45);
    assert_eq!(
        GoapDomainDef {
            name: "empty".to_string(),
            actions: 0,
            goals: 0,
            properties: 0,
            source: String::new(),
        }
        .name,
        "empty"
    );
}
