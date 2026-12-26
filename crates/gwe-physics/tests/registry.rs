//! Registry tests for `gwe-physics` (plan 45 §4.7, stage API-2b).

use gwe_physics::{
    character_controller_value, collision_layer_value, collision_rule_value,
    physics_material_value, CharacterControllerDef, CharacterControllerDesc, CollisionLayerDef,
    CollisionRuleDef, ControllerMode, PhysicsMaterialDef, PhysicsRegistries, BUILTIN_PROVIDER,
};
use gwe_registry::{
    AddonId, ConflictPolicy, Ctx, Owner, PatchLayer, PatchOp, PatchTarget, RegisterOutcome,
    RegistryError, RegistryHub, Scope, Value,
};

fn addon() -> AddonId {
    AddonId::parse("test_addon").unwrap()
}

#[test]
fn builtins_cover_default_layers_rules_material_and_controllers() {
    let reg = PhysicsRegistries::builtin();
    let counts = reg.counts();
    assert_eq!(counts.layers, 4);
    assert_eq!(counts.rules, 6);
    assert_eq!(counts.materials, 1);
    assert_eq!(counts.controllers, 2);
    assert_eq!(reg.len(), 4);
    assert!(!reg.is_empty());
    assert_eq!(reg.rule_count(), 6);
    assert_eq!(reg.material_count(), 1);
    assert_eq!(reg.controller_count(), 2);

    // Minimal documented layers: single bits, world/character/dynamic collide,
    // sensor collides with nothing.
    let world = reg.layer("world").unwrap();
    assert_eq!(world.bit, 0b0001);
    assert_eq!(world.mask, 0b0111);
    assert_eq!(reg.layer("WORLD").unwrap().bit, 0b0001);
    assert_eq!(reg.layer("character").unwrap().bit, 0b0010);
    assert_eq!(reg.layer("dynamic").unwrap().bit, 0b0100);
    let sensor = reg.layer("sensor").unwrap();
    assert_eq!(sensor.bit, 0b1000);
    assert_eq!(sensor.mask, 0);
    assert!(reg.layer("water").is_none());
    let names: Vec<&str> = reg
        .layers()
        .iter()
        .map(|(_, entry)| entry.value.name.as_str())
        .collect();
    assert_eq!(names, vec!["world", "character", "dynamic", "sensor"]);
    assert_eq!(reg.owner_of("world"), Some(&Owner::builtin(BUILTIN_PROVIDER)));

    // Rules mirror the layer masks.
    let rule = reg.rule("world_character").unwrap();
    assert_eq!(rule.layer_a, "world");
    assert_eq!(rule.layer_b, "character");
    assert!(rule.collide);
    assert_eq!(rule.filter, None);
    assert!(reg.rule("character_character").unwrap().collide);
    assert!(!reg.rule("world_sensor").unwrap().collide);
    assert!(reg.rule("world_water").is_none());

    // The default material carries the BodyDesc defaults.
    let material = reg.material("default").unwrap();
    assert_eq!(material.friction, 0.5);
    assert_eq!(material.restitution, 0.0);
    assert_eq!(material.tags, vec!["default"]);

    // Controller presets come from CharacterControllerDesc::default().
    let human = reg.controller("human").unwrap();
    assert_eq!(human.mode(), ControllerMode::Full);
    assert_eq!(human.desc, CharacterControllerDesc::default());
    let fast = reg.controller("human_fast").unwrap();
    assert_eq!(fast.mode(), ControllerMode::Fast);
    assert_eq!(
        fast.desc,
        CharacterControllerDesc::default().with_mode(ControllerMode::Fast)
    );
    assert!(reg.controller("human_tall").is_none());

    assert!(reg.layers().conflicts().is_empty());
    assert!(reg.validate().is_empty(), "{:?}", reg.validate());
}

#[test]
fn addon_entries_are_added_and_removed_via_scope() {
    let mut reg = PhysicsRegistries::builtin();
    let before = reg.counts();
    let mut ctx = Ctx::addon(addon());

    assert_eq!(
        reg.register_layer(
            CollisionLayerDef {
                name: "mod_water".into(),
                bit: 0b10000,
                mask: 0b0001,
            },
            &mut ctx
        )
        .unwrap(),
        RegisterOutcome::Inserted
    );
    assert_eq!(
        reg.register_rule(
            CollisionRuleDef {
                name: "mod_water_character".into(),
                layer_a: "mod_water".into(),
                layer_b: "character".into(),
                collide: true,
                filter: Some("default".into()),
            },
            &mut ctx
        )
        .unwrap(),
        RegisterOutcome::Inserted
    );
    assert_eq!(
        reg.register_material(
            PhysicsMaterialDef {
                id: "ice".into(),
                friction: 0.05,
                restitution: 0.1,
                tags: vec!["ice".into(), "slippery".into()],
            },
            &mut ctx
        )
        .unwrap(),
        RegisterOutcome::Inserted
    );
    assert_eq!(
        reg.register_controller(
            CharacterControllerDef {
                name: "npc_crowd".into(),
                desc: CharacterControllerDesc::default()
                    .with_mode(ControllerMode::Fast)
                    .with_capsule(0.5, 0.3),
            },
            &mut ctx
        )
        .unwrap(),
        RegisterOutcome::Inserted
    );

    assert_eq!(reg.layer("MOD_WATER").unwrap().bit, 0b10000);
    assert!(reg.rule("mod_water_character").unwrap().collide);
    assert_eq!(reg.material("ICE").unwrap().tags.len(), 2);
    assert_eq!(reg.controller("npc_crowd").unwrap().mode(), ControllerMode::Fast);
    let after = reg.counts();
    assert_eq!(after.layers, before.layers + 1);
    assert_eq!(after.rules, before.rules + 1);
    assert_eq!(after.materials, before.materials + 1);
    assert_eq!(after.controllers, before.controllers + 1);
    assert!(reg.validate().is_empty(), "{:?}", reg.validate());

    let scope = Scope::new(Owner::addon(addon()));
    assert_eq!(reg.remove_owner(scope.owner()), (1, 1, 1, 1));
    assert_eq!(reg.counts(), before);
    assert!(reg.layer("mod_water").is_none());
    assert!(reg.rule("mod_water_character").is_none());
    assert!(reg.material("ice").is_none());
    assert!(reg.controller("npc_crowd").is_none());
    assert!(reg.layer("world").is_some(), "builtins stay");
    assert!(reg.material("default").is_some(), "builtin material stays");
}

#[test]
fn conflict_policies_on_override_and_deny() {
    let mut reg = PhysicsRegistries::builtin();
    let mut ctx = Ctx::addon(addon());
    let mut copy = reg.material("default").unwrap().clone();
    copy.friction = 0.9;
    assert_eq!(
        reg.register_material(copy.clone(), &mut ctx).unwrap(),
        RegisterOutcome::ReplacedConflict
    );
    assert_eq!(reg.material("default").unwrap().friction, 0.9);
    assert_eq!(reg.materials().conflicts().len(), 1);
    // `owner_of` reports the layer registry, so material ownership is checked
    // through the material registry entries.
    assert_eq!(
        reg.materials()
            .get_entry(&"default".to_string())
            .map(|entry| entry.owner.clone()),
        Some(Owner::addon(addon()))
    );
    assert_eq!(
        reg.register_material(copy.clone(), &mut ctx).unwrap(),
        RegisterOutcome::ReplacedSameOwner
    );
    assert_eq!(reg.materials().conflicts().len(), 1);
    reg.materials_mut().set_policy(ConflictPolicy::Deny);
    let err = reg
        .register_material(copy, &mut Ctx::addon(AddonId::parse("other").unwrap()))
        .unwrap_err();
    assert!(matches!(err, RegistryError::Duplicate { .. }), "{err}");
}

#[test]
fn patch_layer_applies_and_rolls_back_descriptors() {
    let reg = PhysicsRegistries::builtin();

    // Material patch with rollback.
    let mut material = physics_material_value(reg.material("default").unwrap());
    assert_eq!(material.get("friction").and_then(Value::as_f64), Some(0.5));
    assert_eq!(material.get("restitution").and_then(Value::as_f64), Some(0.0));
    assert_eq!(
        material.get("tags").and_then(Value::as_list).map(Vec::len),
        Some(1)
    );
    let mut ctx = Ctx::addon(addon());
    let mut layer = PatchLayer::new();
    layer.push_with_ctx(
        PatchTarget::field("physics_materials", "default", "friction"),
        PatchOp::Set(Value::Float(0.9)),
        &mut ctx,
    );
    layer.push_with_ctx(
        PatchTarget::field("physics_materials", "default", "tags"),
        PatchOp::Append(Value::Str("wet".into())),
        &mut ctx,
    );
    let report = layer
        .apply_record("physics_materials", "default", &mut material, &|_| true)
        .unwrap();
    assert_eq!(report.applied, 2);
    assert_eq!(material.get("friction").and_then(Value::as_f64), Some(0.9));
    assert_eq!(
        material.get("tags").and_then(Value::as_list).map(Vec::len),
        Some(2)
    );
    let before = material.clone();
    let mut bad = PatchLayer::new();
    bad.push_with_ctx(
        PatchTarget::field("physics_materials", "default", "friction"),
        PatchOp::Set(Value::Float(0.1)),
        &mut ctx,
    );
    bad.push_with_ctx(
        PatchTarget::field("physics_materials", "default", "friction"),
        PatchOp::Append(Value::Int(1)),
        &mut ctx,
    );
    assert!(bad
        .apply_record("physics_materials", "default", &mut material, &|_| true)
        .is_err());
    assert_eq!(material, before, "rollback");

    // Layer, rule and controller descriptors project to patchable maps.
    let layer_value = collision_layer_value(reg.layer("world").unwrap());
    assert_eq!(layer_value.get("bit").and_then(Value::as_i64), Some(1));
    assert_eq!(layer_value.get("mask").and_then(Value::as_i64), Some(7));
    let rule_value = collision_rule_value(reg.rule("world_sensor").unwrap());
    assert_eq!(rule_value.get("layer_a").and_then(Value::as_str), Some("world"));
    assert_eq!(rule_value.get("collide").and_then(Value::as_bool), Some(false));
    assert_eq!(rule_value.get("filter"), Some(&Value::Null));
    let mut controller = character_controller_value(reg.controller("human").unwrap());
    assert_eq!(controller.get("mode").and_then(Value::as_str), Some("full"));
    assert_eq!(
        controller.get("max_slide_iterations").and_then(Value::as_i64),
        Some(4)
    );
    let mut jump_layer = PatchLayer::new();
    jump_layer.push_with_ctx(
        PatchTarget::field("character_controllers", "human", "jump_speed"),
        PatchOp::Set(Value::Float(5.5)),
        &mut ctx,
    );
    jump_layer
        .apply_record("character_controllers", "human", &mut controller, &|_| true)
        .unwrap();
    assert_eq!(controller.get("jump_speed").and_then(Value::as_f64), Some(5.5));
}

#[test]
fn validate_reports_bad_layers_rules_materials_and_controllers() {
    let mut reg = PhysicsRegistries::builtin();
    let mut ctx = Ctx::addon(addon());

    // Multi-bit layer.
    reg.register_layer(
        CollisionLayerDef {
            name: "bad_bit".into(),
            bit: 0b0011,
            mask: 0b0111,
        },
        &mut ctx,
    )
    .unwrap();
    // Duplicate bit and a mask bit nobody registered.
    reg.register_layer(
        CollisionLayerDef {
            name: "dup_bit".into(),
            bit: 0b0001,
            mask: 0b0111,
        },
        &mut ctx,
    )
    .unwrap();
    reg.register_layer(
        CollisionLayerDef {
            name: "bad_mask".into(),
            bit: 0b10000,
            mask: 0b0010_0000,
        },
        &mut ctx,
    )
    .unwrap();
    // Rule with an unknown layer and an empty filter descriptor.
    reg.register_rule(
        CollisionRuleDef {
            name: "bad_rule".into(),
            layer_a: "nope".into(),
            layer_b: "world".into(),
            collide: true,
            filter: Some(String::new()),
        },
        &mut ctx,
    )
    .unwrap();
    // Material out of range with an empty tag.
    reg.register_material(
        PhysicsMaterialDef {
            id: "bad_mat".into(),
            friction: -1.0,
            restitution: 2.0,
            tags: vec![String::new()],
        },
        &mut ctx,
    )
    .unwrap();
    // Controller that fails CharacterControllerDesc::validate (radius 0).
    reg.register_controller(
        CharacterControllerDef {
            name: "bad_ctrl".into(),
            desc: CharacterControllerDesc::default().with_capsule(0.5, 0.0),
        },
        &mut ctx,
    )
    .unwrap();

    let problems = reg.validate();
    let joined = problems.join("\n");
    assert!(joined.contains("layer 'bad_bit': bit"), "{joined}");
    assert!(joined.contains("must be a single bit"), "{joined}");
    assert!(joined.contains("layer 'dup_bit': bit 0b1 already used by 'world'"), "{joined}");
    assert!(
        joined.contains("layer 'bad_mask': mask 0b100000 references unregistered bits"),
        "{joined}"
    );
    assert!(joined.contains("rule 'bad_rule': layer 'nope' is not registered"), "{joined}");
    assert!(joined.contains("rule 'bad_rule': empty filter descriptor"), "{joined}");
    assert!(joined.contains("material 'bad_mat': friction -1"), "{joined}");
    assert!(joined.contains("material 'bad_mat': restitution 2"), "{joined}");
    assert!(joined.contains("material 'bad_mat': invalid tag"), "{joined}");
    assert!(joined.contains("controller 'bad_ctrl':"), "{joined}");
    assert!(joined.contains("radius"), "{joined}");
}

#[test]
fn physics_registries_are_send_sync_and_fit_the_hub() {
    fn assert_send_sync<T: Send + Sync>() {}
    assert_send_sync::<PhysicsRegistries>();
    let hub = RegistryHub::new();
    let handle = PhysicsRegistries::builtin().into_hub(&hub).unwrap();
    assert_eq!(handle.name(), "gwe-physics.registries");
    assert_eq!(handle.read().counts().layers, 4);
    assert!(hub.contains::<PhysicsRegistries>());
}
