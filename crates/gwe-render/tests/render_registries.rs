//! Integration tests of the `gwe-render` domain registries (plan 45
//! section 4.8, stage API-2b): Send+Sync, `RegistryHub` namespaces, data
//! patch rollback over every `*_value` projection, cross-registry validation
//! and the canonical shader list against the files on disk.

use gwe_registry::{
    AddonId, Ctx, Owner, PatchLayer, PatchOp, PatchTarget, RegistryHub, Scope, Value,
};
use gwe_render::{
    cloud_layer_value, fx_value, material_value, post_fx_value, render_pass_value,
    shader_source_value, view_value, water_preset_value, weather_profile_value, CloudLayerRegistry,
    FxRegistry, MaterialRegistry, PostFxRegistry, RenderPassRegistry, RenderRegistries,
    RenderViewRegistry, ShaderSourceRegistry, WaterPresetRegistry, WeatherProfileRegistry,
};

fn addon() -> AddonId {
    AddonId::parse("test_addon").unwrap()
}

fn assert_send_sync<T: Send + Sync>() {}

#[test]
fn all_registries_are_send_sync() {
    assert_send_sync::<MaterialRegistry>();
    assert_send_sync::<ShaderSourceRegistry>();
    assert_send_sync::<RenderPassRegistry>();
    assert_send_sync::<PostFxRegistry>();
    assert_send_sync::<WeatherProfileRegistry>();
    assert_send_sync::<CloudLayerRegistry>();
    assert_send_sync::<WaterPresetRegistry>();
    assert_send_sync::<FxRegistry>();
    assert_send_sync::<RenderViewRegistry>();
    assert_send_sync::<RenderRegistries>();
    assert_send_sync::<Value>();
}

#[test]
fn bundle_and_each_registry_fit_the_hub_under_the_gwe_render_namespace() {
    let hub = RegistryHub::new();
    let handle = RenderRegistries::builtin().into_hub(&hub).unwrap();
    assert_eq!(handle.name(), "gwe-render.registries");
    assert_eq!(handle.read().counts().total(), 42 + ShaderSourceRegistry::builtin().len());
    assert!(hub.contains::<RenderRegistries>());
    // A second bundle of the same type is rejected by the hub.
    assert!(RenderRegistries::builtin().into_hub(&hub).is_err());

    let hub = RegistryHub::new();
    assert_eq!(
        MaterialRegistry::builtin().into_hub(&hub).unwrap().name(),
        "gwe-render.materials"
    );
    assert_eq!(
        ShaderSourceRegistry::builtin().into_hub(&hub).unwrap().name(),
        "gwe-render.shaders"
    );
    assert_eq!(
        RenderPassRegistry::builtin().into_hub(&hub).unwrap().name(),
        "gwe-render.passes"
    );
    assert_eq!(
        PostFxRegistry::builtin().into_hub(&hub).unwrap().name(),
        "gwe-render.postfx"
    );
    assert_eq!(
        WeatherProfileRegistry::builtin().into_hub(&hub).unwrap().name(),
        "gwe-render.weather"
    );
    assert_eq!(
        CloudLayerRegistry::builtin().into_hub(&hub).unwrap().name(),
        "gwe-render.clouds"
    );
    assert_eq!(
        WaterPresetRegistry::builtin().into_hub(&hub).unwrap().name(),
        "gwe-render.water"
    );
    assert_eq!(
        FxRegistry::builtin().into_hub(&hub).unwrap().name(),
        "gwe-render.fx"
    );
    assert_eq!(
        RenderViewRegistry::builtin().into_hub(&hub).unwrap().name(),
        "gwe-render.views"
    );
    assert_eq!(hub.len(), 9);
    let names: Vec<String> = hub.names().into_iter().map(|(name, _)| name).collect();
    assert!(names.iter().all(|name| name.starts_with("gwe-render.")));
}

#[test]
fn addon_scope_cleanup_through_the_hub_handle() {
    let hub = RegistryHub::new();
    let handle = RenderRegistries::builtin().into_hub(&hub).unwrap();
    let mut ctx = Ctx::addon(addon());
    let before = handle.read().counts().total();
    let mut material = handle.read().materials().lookup("world_opaque").unwrap().clone();
    material.name = "mod_opaque".to_string();
    handle
        .write()
        .materials_mut()
        .register(material, &mut ctx)
        .unwrap();
    let mut view = handle.read().views().lookup("primary").unwrap().clone();
    view.id = 42;
    view.name = "mod_view".to_string();
    handle
        .write()
        .views_mut()
        .register(view, &mut ctx)
        .unwrap();
    assert_eq!(handle.read().counts().total(), before + 2);
    let scope = Scope::new(Owner::addon(addon()));
    let removed = handle.write().remove_owner(scope.owner());
    assert_eq!(removed.total(), 2);
    assert_eq!(handle.read().counts().total(), before);
    assert!(handle.read().materials().lookup("mod_opaque").is_none());
    assert!(handle.read().validate().is_empty());
}

/// Applies one successful patch and one failing patch to a projected record
/// and checks the transactional rollback of `PatchLayer`.
fn check_patch_rollback(
    registry: &str,
    id: &str,
    mut value: Value,
    field: &str,
    op: PatchOp,
) {
    let mut ctx = Ctx::addon(addon());
    let before = value.get(field).cloned();
    assert!(before.is_some(), "{registry}:{id} has no field '{field}'");
    let mut good = PatchLayer::new();
    good.push_with_ctx(PatchTarget::field(registry, id, field), op.clone(), &mut ctx);
    let report = good
        .apply_record(registry, id, &mut value, &|_| true)
        .unwrap();
    assert_eq!(report.applied, 1, "{registry}:{id}");
    assert_ne!(value.get(field).cloned(), before, "{registry}:{id} changed");
    let patched = value.clone();
    // `Append` of a scalar field must fail and leave the record untouched.
    let mut bad = PatchLayer::new();
    bad.push_with_ctx(
        PatchTarget::field(registry, id, field),
        PatchOp::Set(Value::Null),
        &mut ctx,
    );
    bad.push_with_ctx(
        PatchTarget::field(registry, id, field),
        PatchOp::Append(Value::Int(1)),
        &mut ctx,
    );
    assert!(
        bad.apply_record(registry, id, &mut value, &|_| true).is_err(),
        "{registry}:{id} bad patch must fail"
    );
    assert_eq!(value, patched, "{registry}:{id} rollback");
}

#[test]
fn every_value_projection_supports_patch_and_rollback() {
    let bundle = RenderRegistries::builtin();
    check_patch_rollback(
        "render_materials",
        "world_blend",
        material_value(bundle.materials().lookup("world_blend").unwrap()),
        "alpha_test",
        PatchOp::Set(Value::Bool(true)),
    );
    check_patch_rollback(
        "render_shaders",
        "world.wgsl",
        shader_source_value(bundle.shaders().lookup("world").unwrap()),
        "layer",
        PatchOp::Set(Value::Str("addons/test_addon".into())),
    );
    check_patch_rollback(
        "render_passes",
        "scene",
        render_pass_value(bundle.passes().lookup("scene").unwrap()),
        "enabled",
        PatchOp::Set(Value::Bool(false)),
    );
    check_patch_rollback(
        "render_postfx",
        "tonemap",
        post_fx_value(bundle.postfx().lookup("tonemap").unwrap()),
        "enabled",
        PatchOp::Set(Value::Bool(false)),
    );
    check_patch_rollback(
        "render_weather_profiles",
        "clear",
        weather_profile_value(bundle.weather().lookup("clear").unwrap()),
        "weight",
        PatchOp::Set(Value::Float(0.9)),
    );
    check_patch_rollback(
        "render_cloud_layers",
        "storm",
        cloud_layer_value(bundle.clouds().lookup("storm").unwrap()),
        "storm",
        PatchOp::Set(Value::Float(0.5)),
    );
    check_patch_rollback(
        "render_water_presets",
        "high",
        water_preset_value(bundle.water().lookup("high").unwrap()),
        "f0",
        PatchOp::Set(Value::Float(0.03)),
    );
    check_patch_rollback(
        "render_fx",
        "tracer",
        fx_value(bundle.fx().lookup("tracer").unwrap()),
        "enabled",
        PatchOp::Set(Value::Bool(false)),
    );
    check_patch_rollback(
        "render_views",
        "primary",
        view_value(bundle.views().lookup("primary").unwrap()),
        "frame_interval",
        PatchOp::Set(Value::Int(2)),
    );
}

#[test]
fn builtin_shader_sources_match_the_canonical_files_on_disk() {
    let dir = gwe_render::shader_files::canonical_shader_dir();
    let mut on_disk: Vec<String> = std::fs::read_dir(&dir)
        .expect("canonical shader directory")
        .filter_map(|entry| entry.ok())
        .filter(|entry| entry.path().extension().and_then(|e| e.to_str()) == Some("wgsl"))
        .map(|entry| entry.file_name().to_string_lossy().to_ascii_lowercase())
        .collect();
    on_disk.sort();
    let registry = ShaderSourceRegistry::builtin();
    let mut registered: Vec<String> = registry.names().into_iter().map(str::to_string).collect();
    registered.sort();
    assert_eq!(registered, on_disk, "shader registry drifted from shaders/gwe");
    assert_eq!(registered.len(), 47);
}

#[test]
fn bundle_builtins_validate_including_shader_references() {
    let bundle = RenderRegistries::builtin();
    assert!(bundle.validate().is_empty(), "{:?}", bundle.validate());
    let shaders = ShaderSourceRegistry::builtin();
    assert!(bundle.materials().validate_shaders(&shaders).is_empty());
    assert!(bundle.postfx().validate_shaders(&shaders).is_empty());
    assert!(bundle.fx().validate_shaders(&shaders).is_empty());
    assert!(bundle.shaders().validate().is_empty());
    assert!(bundle.passes().validate().is_empty());
    assert!(bundle.weather().validate().is_empty());
    assert!(bundle.clouds().validate().is_empty());
    assert!(bundle.water().validate().is_empty());
    assert!(bundle.views().validate().is_empty());
}
