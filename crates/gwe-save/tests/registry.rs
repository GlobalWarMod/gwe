//! Registry tests for `gwe-save` (plan 45 §4.13/§8.1, stage API-2b).

use gwe_registry::{
    AddonId, ConflictPolicy, Ctx, Owner, PatchLayer, PatchOp, PatchTarget, RegisterOutcome,
    RegistryError, RegistryHub, Scope, Value,
};
use gwe_save::{
    default_order, is_valid_addon_section_name, is_valid_section_name, save_hook_value,
    section_value, SaveHookDef, SaveHookPoint, SaveRegistries, SectionDef, SectionMigration,
    BUILTIN_PROVIDER, LUA_SECTION_VERSION, MAX_SECTION_BYTES, ORDER_ADDON, ORDER_ENGINE,
    ORDER_LUA, SECTION_FLAG_REQUIRED,
};

fn addon() -> AddonId {
    AddonId::parse("test_addon").unwrap()
}

fn addon_section() -> SectionDef {
    let mut def = SectionDef::new("addon.test_addon.state", 2);
    def.migrations.push(SectionMigration {
        from: 1,
        to: 2,
        handler: "test_addon.migrate_state".into(),
    });
    def
}

#[test]
fn builtins_cover_lua_section_and_lua_hooks() {
    let reg = SaveRegistries::builtin();
    let counts = reg.counts();
    assert_eq!(counts.sections, 1);
    assert_eq!(counts.hooks, 2);
    assert_eq!(reg.len(), 1);
    assert!(!reg.is_empty());
    assert_eq!(reg.hook_count(), 2);

    // The only section this crate owns is `Lua` (container spelling kept).
    let lua = reg.section("Lua").unwrap();
    assert_eq!(lua.name, "Lua");
    assert_eq!(lua.version, LUA_SECTION_VERSION);
    assert!(!lua.required);
    assert_eq!(lua.flags(), 0);
    assert_eq!(lua.order, ORDER_LUA);
    assert_eq!(lua.max_bytes, MAX_SECTION_BYTES);
    assert!(lua.migrations.is_empty());
    assert!(!lua.is_addon());
    assert!(!lua.is_engine());
    // Lookup is ASCII case-insensitive.
    assert_eq!(reg.section("lua").unwrap().name, "Lua");
    assert_eq!(reg.section("LUA").unwrap().key(), "lua");
    assert!(reg.section("engine.rng").is_none(), "engine sections live in gwe-app");
    assert!(reg.section("World/Sim").is_none(), "app sections are not registered here");
    assert_eq!(reg.owner_of("lua"), Some(&Owner::builtin(BUILTIN_PROVIDER)));
    assert!(reg.sections().conflicts().is_empty());

    // Hook descriptors mirror the LuaSave phases.
    let on_save = reg.hook("lua.on_save").unwrap();
    assert_eq!(on_save.point, SaveHookPoint::PreSave);
    assert_eq!(on_save.priority, 0);
    assert_eq!(on_save.section.as_deref(), Some("lua"));
    let on_load = reg.hook("lua.on_load").unwrap();
    assert_eq!(on_load.point, SaveHookPoint::PostLoad);
    assert_eq!(on_load.section.as_deref(), Some("lua"));
    assert!(reg.hook("lua.on_post_save").is_none());

    // Hook points in lifecycle order.
    assert_eq!(SaveHookPoint::ALL.len(), 5);
    assert_eq!(SaveHookPoint::ALL[0].name(), "pre_save");
    assert_eq!(SaveHookPoint::ALL[1].name(), "post_save");
    assert_eq!(SaveHookPoint::ALL[2].name(), "pre_load");
    assert_eq!(SaveHookPoint::ALL[3].name(), "post_load");
    assert_eq!(SaveHookPoint::ALL[4].name(), "pre_apply");

    // Default collect order: engine -> addons -> Lua.
    assert_eq!(default_order("engine.rng"), ORDER_ENGINE);
    assert_eq!(default_order("addon.mod_a.state"), ORDER_ADDON);
    assert_eq!(default_order("Lua"), ORDER_LUA);
    assert_eq!(default_order("lua"), ORDER_LUA);

    assert!(reg.validate().is_empty(), "{:?}", reg.validate());
}

#[test]
fn addon_sections_and_hooks_are_added_and_removed_via_scope() {
    let mut reg = SaveRegistries::builtin();
    let before = reg.counts();
    let mut ctx = Ctx::addon(addon());

    let section = addon_section();
    assert!(section.is_addon());
    assert_eq!(section.order, ORDER_ADDON);
    assert_eq!(
        reg.register_section(section, &mut ctx).unwrap(),
        RegisterOutcome::Inserted
    );
    assert_eq!(
        reg.register_section(SectionDef::new("engine.rng", 1), &mut ctx)
            .unwrap(),
        RegisterOutcome::Inserted
    );
    assert_eq!(
        reg.register_hook(
            SaveHookDef {
                name: "addon.test_addon.on_save".into(),
                point: SaveHookPoint::PreSave,
                priority: 10,
                section: Some("addon.test_addon.state".into()),
            },
            &mut ctx
        )
        .unwrap(),
        RegisterOutcome::Inserted
    );

    assert_eq!(reg.section("ADDON.TEST_ADDON.STATE").unwrap().version, 2);
    assert_eq!(reg.section("engine.rng").unwrap().order, ORDER_ENGINE);
    assert!(reg.section("engine.rng").unwrap().is_engine());
    assert_eq!(reg.hook("addon.test_addon.on_save").unwrap().priority, 10);
    assert_eq!(reg.counts().sections, before.sections + 2);
    assert_eq!(reg.counts().hooks, before.hooks + 1);
    assert!(reg.validate().is_empty(), "{:?}", reg.validate());

    // Section iteration follows the collect order: engine -> addon -> Lua.
    let names: Vec<&str> = reg
        .sections()
        .iter()
        .map(|(_, entry)| entry.value.name.as_str())
        .collect();
    assert_eq!(names, vec!["engine.rng", "addon.test_addon.state", "Lua"]);

    let scope = Scope::new(Owner::addon(addon()));
    assert_eq!(reg.remove_owner(scope.owner()), (2, 1));
    assert_eq!(reg.counts(), before);
    assert!(reg.section("addon.test_addon.state").is_none());
    assert!(reg.section("engine.rng").is_none());
    assert!(reg.hook("addon.test_addon.on_save").is_none());
    assert!(reg.section("Lua").is_some(), "builtins stay");
    assert!(reg.hook("lua.on_save").is_some(), "builtin hooks stay");
}

#[test]
fn conflict_policies_on_override_and_deny() {
    let mut reg = SaveRegistries::builtin();
    let mut ctx = Ctx::addon(addon());
    let mut copy = reg.section("lua").unwrap().clone();
    copy.required = true;
    assert_eq!(
        reg.register_section(copy.clone(), &mut ctx).unwrap(),
        RegisterOutcome::ReplacedConflict
    );
    assert!(reg.section("lua").unwrap().required);
    assert_eq!(reg.section("lua").unwrap().flags(), SECTION_FLAG_REQUIRED);
    assert_eq!(reg.sections().conflicts().len(), 1);
    assert_eq!(reg.owner_of("lua"), Some(&Owner::addon(addon())));
    assert_eq!(
        reg.register_section(copy.clone(), &mut ctx).unwrap(),
        RegisterOutcome::ReplacedSameOwner
    );
    assert_eq!(reg.sections().conflicts().len(), 1);
    reg.sections_mut().set_policy(ConflictPolicy::Deny);
    let err = reg
        .register_section(copy, &mut Ctx::addon(AddonId::parse("other").unwrap()))
        .unwrap_err();
    assert!(matches!(err, RegistryError::Duplicate { .. }), "{err}");
}

#[test]
fn patch_layer_applies_and_rolls_back_section_and_hook() {
    let mut reg = SaveRegistries::builtin();
    let mut ctx = Ctx::addon(addon());
    reg.register_section(addon_section(), &mut ctx).unwrap();

    let mut value = section_value(reg.section("addon.test_addon.state").unwrap());
    assert_eq!(value.get("version").and_then(Value::as_i64), Some(2));
    assert_eq!(value.get("required").and_then(Value::as_bool), Some(false));
    assert_eq!(value.get("flags").and_then(Value::as_i64), Some(0));
    assert_eq!(value.get("order").and_then(Value::as_i64), Some(i64::from(ORDER_ADDON)));
    let migrations = value.get("migrations").and_then(Value::as_list).unwrap();
    assert_eq!(migrations.len(), 1);
    assert_eq!(
        migrations[0].get("handler").and_then(Value::as_str),
        Some("test_addon.migrate_state")
    );

    let mut layer = PatchLayer::new();
    layer.push_with_ctx(
        PatchTarget::field("save_sections", "addon.test_addon.state", "version"),
        PatchOp::Set(Value::Int(3)),
        &mut ctx,
    );
    layer.push_with_ctx(
        PatchTarget::field("save_sections", "addon.test_addon.state", "required"),
        PatchOp::Set(Value::Bool(true)),
        &mut ctx,
    );
    let report = layer
        .apply_record("save_sections", "addon.test_addon.state", &mut value, &|_| true)
        .unwrap();
    assert_eq!(report.applied, 2);
    assert_eq!(value.get("version").and_then(Value::as_i64), Some(3));
    assert_eq!(value.get("required").and_then(Value::as_bool), Some(true));

    let before = value.clone();
    let mut bad = PatchLayer::new();
    bad.push_with_ctx(
        PatchTarget::field("save_sections", "addon.test_addon.state", "version"),
        PatchOp::Set(Value::Int(9)),
        &mut ctx,
    );
    bad.push_with_ctx(
        PatchTarget::field("save_sections", "addon.test_addon.state", "version"),
        PatchOp::Append(Value::Str("x".into())),
        &mut ctx,
    );
    assert!(bad
        .apply_record("save_sections", "addon.test_addon.state", &mut value, &|_| true)
        .is_err());
    assert_eq!(value, before, "rollback");

    // Builtin section and hook descriptors project to maps too.
    let lua = section_value(reg.section("lua").unwrap());
    assert_eq!(lua.get("name").and_then(Value::as_str), Some("Lua"));
    assert_eq!(lua.get("order").and_then(Value::as_i64), Some(i64::from(ORDER_LUA)));
    assert_eq!(
        lua.get("migrations").and_then(Value::as_list).map(Vec::len),
        Some(0)
    );
    let hook = save_hook_value(reg.hook("lua.on_save").unwrap());
    assert_eq!(hook.get("point").and_then(Value::as_str), Some("pre_save"));
    assert_eq!(hook.get("section").and_then(Value::as_str), Some("lua"));
    assert_eq!(hook.get("priority").and_then(Value::as_i64), Some(0));
}

#[test]
fn validate_reports_bad_sections_and_hooks() {
    let mut reg = SaveRegistries::builtin();
    let mut ctx = Ctx::addon(addon());

    // Reserved name.
    reg.register_section(SectionDef::new("base", 1), &mut ctx)
        .unwrap();
    // Malformed addon section (missing <name>).
    reg.register_section(SectionDef::new("addon.broken", 1), &mut ctx)
        .unwrap();
    // Version 0, zero limit and a bad migration chain.
    let mut bad = SectionDef::new("engine.bad", 0);
    bad.max_bytes = 0;
    bad.migrations.push(SectionMigration {
        from: 2,
        to: 2,
        handler: String::new(),
    });
    bad.migrations.push(SectionMigration {
        from: 1,
        to: 5,
        handler: "engine.migrate".into(),
    });
    reg.register_section(bad, &mut ctx).unwrap();
    // Hook referencing an unregistered section.
    reg.register_hook(
        SaveHookDef {
            name: "addon.test_addon.on_load".into(),
            point: SaveHookPoint::PostLoad,
            priority: 0,
            section: Some("addon.test_addon.missing".into()),
        },
        &mut ctx,
    )
    .unwrap();

    let problems = reg.validate();
    let joined = problems.join("\n");
    assert!(joined.contains("section 'base': invalid name"), "{joined}");
    assert!(
        joined.contains("section 'addon.broken': addon sections must be named addon.<id>.<name>"),
        "{joined}"
    );
    assert!(joined.contains("section 'engine.bad': version must be >= 1"), "{joined}");
    assert!(joined.contains("section 'engine.bad': max_bytes 0"), "{joined}");
    assert!(joined.contains("must satisfy 1 <= from < to"), "{joined}");
    assert!(joined.contains("exceeds section version 0"), "{joined}");
    assert!(joined.contains("has no handler"), "{joined}");
    assert!(
        joined.contains("hook 'addon.test_addon.on_load': section 'addon.test_addon.missing' is not registered"),
        "{joined}"
    );

    // Name grammar.
    assert!(is_valid_section_name("Lua"));
    assert!(is_valid_section_name("engine.rng"));
    assert!(is_valid_section_name("addon.test_addon.state"));
    assert!(!is_valid_section_name(""));
    assert!(!is_valid_section_name("a\nb"));
    assert!(!is_valid_section_name("base"));
    assert!(!is_valid_section_name("BASE"));
    assert!(!is_valid_section_name(&"x".repeat(65)));
    assert!(is_valid_addon_section_name("addon.test_addon.state"));
    assert!(is_valid_addon_section_name("addon.test_addon.a.b"));
    assert!(!is_valid_addon_section_name("addon.Bad.state"));
    assert!(!is_valid_addon_section_name("addon.test_addon"));
    assert!(!is_valid_addon_section_name("addon.test_addon."));
    assert!(!is_valid_addon_section_name("engine.rng"));
}

#[test]
fn save_registries_are_send_sync_and_fit_the_hub() {
    fn assert_send_sync<T: Send + Sync>() {}
    assert_send_sync::<SaveRegistries>();
    let hub = RegistryHub::new();
    let handle = SaveRegistries::builtin().into_hub(&hub).unwrap();
    assert_eq!(handle.name(), "gwe-save.registries");
    assert_eq!(handle.read().counts().sections, 1);
    assert!(hub.contains::<SaveRegistries>());
}
