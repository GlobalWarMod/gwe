use std::fs;
use std::path::PathBuf;

use gwe_addon::{
    codes, parse_manifest, parse_manifest_with, Capability, Manifest, SettingScope, SettingValue,
    Side, ValidateOptions,
};

fn fixture_dir(kind: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests")
        .join("fixtures")
        .join(kind)
}

fn fixture(kind: &str, name: &str) -> String {
    fs::read_to_string(fixture_dir(kind).join(name)).expect("fixture must exist")
}

#[test]
fn every_valid_fixture_parses_without_errors() {
    let mut count = 0;
    for entry in fs::read_dir(fixture_dir("valid")).unwrap() {
        let path = entry.unwrap().path();
        if path.extension().and_then(|e| e.to_str()) != Some("toml") {
            continue;
        }
        let name = path.file_name().unwrap().to_string_lossy().to_string();
        let src = fs::read_to_string(&path).unwrap();
        let outcome = parse_manifest(&src);
        assert!(
            outcome.is_valid(),
            "{name}: expected valid manifest, got {:?}",
            outcome.diagnostics
        );
        if name == "custom_kind.toml" {
            assert!(outcome.has_code(codes::KIND_CUSTOM));
            assert_eq!(outcome.diagnostics.len(), 1);
        } else {
            assert!(
                outcome.diagnostics.is_empty(),
                "{name}: unexpected diagnostics: {:?}",
                outcome.diagnostics
            );
        }
        count += 1;
    }
    assert!(count >= 6, "expected at least 6 valid fixtures, found {count}");
}

#[test]
fn every_valid_fixture_is_valid_in_strict_mode_too() {
    let opts = ValidateOptions::strict();
    for entry in fs::read_dir(fixture_dir("valid")).unwrap() {
        let path = entry.unwrap().path();
        if path.extension().and_then(|e| e.to_str()) != Some("toml") {
            continue;
        }
        let src = fs::read_to_string(&path).unwrap();
        let outcome = parse_manifest_with(&src, &opts);
        assert!(
            outcome.is_valid(),
            "{}: strict mode rejected a valid fixture: {:?}",
            path.display(),
            outcome.diagnostics
        );
    }
}

#[test]
fn demo_addon_fixture_models_every_section() {
    let src = fixture("valid", "demo_addon.toml");
    let outcome = parse_manifest(&src);
    assert!(outcome.is_valid());
    let manifest = outcome.manifest.unwrap();
    assert_eq!(manifest.schema, 1);
    assert_eq!(manifest.addon.id.as_str(), "demo_addon");
    assert_eq!(manifest.addon.name, "Demo Addon");
    assert_eq!(manifest.addon.version.to_string(), "1.2.0");
    assert_eq!(manifest.addon.kind, "script");
    assert_eq!(manifest.addon.description.as_deref(), Some("st_demo_addon_desc"));
    assert_eq!(manifest.addon.authors, vec!["someone".to_string()]);
    assert_eq!(manifest.addon.license.as_deref(), Some("MIT"));
    assert_eq!(manifest.addon.api_min.as_ref().unwrap().to_string(), "1.0.0");
    assert_eq!(manifest.addon.engine.raw(), ">=1.0 <2");
    assert!(manifest.addon.engine.matches(&gwe_addon::Version::new(1, 5, 0)));
    assert!(!manifest.addon.engine.matches(&gwe_addon::Version::new(2, 0, 0)));
    assert_eq!(manifest.addon.sides, Side::Shared);
    assert_eq!(manifest.addon.priority, 0);
    assert_eq!(manifest.addon.save_compat, 1);
    assert!(!manifest.addon.pack);

    let deps = &manifest.dependencies;
    assert_eq!(deps.required.len(), 2);
    assert_eq!(deps.required[0].id, "demo_lib");
    assert_eq!(deps.required[0].raw, "demo_lib >=1.2.0");
    assert!(deps.required[0].range.as_ref().unwrap().matches(&gwe_addon::Version::new(1, 2, 0)));
    assert_eq!(deps.required[1].id, "gw_weather");
    assert_eq!(deps.optional.len(), 1);
    assert_eq!(deps.optional[0].id, "demo_hd");
    assert!(deps.optional[0].range.is_none());
    assert_eq!(deps.conflicts.len(), 1);
    assert_eq!(deps.conflicts[0].id, "other_demo");
    assert_eq!(deps.load_after.len(), 1);
    assert_eq!(deps.load_after[0].as_str(), "gw_weather");
    assert!(deps.load_before.is_empty());
    assert_eq!(deps.provides.len(), 1);
    assert_eq!(deps.provides[0].name, "demo.api");
    assert_eq!(deps.provides[0].tag.as_deref(), Some("1"));

    assert_eq!(manifest.content.len(), 1);
    assert_eq!(manifest.content[0].path, "content");
    assert_eq!(manifest.content[0].priority, 0);
    assert_eq!(manifest.content[0].private, vec!["textures/demo_addon/secret_*.dds".to_string()]);
    assert!(manifest.content[0].exclude.is_empty());

    assert_eq!(manifest.capabilities.len(), 4);
    assert!(manifest.capabilities.contains(Capability::FsWrite));
    assert!(manifest.capabilities.contains(Capability::Net));
    assert!(manifest.capabilities.contains(Capability::Console));
    assert!(manifest.capabilities.contains(Capability::Save));
    assert!(!manifest.capabilities.contains(Capability::FsOutside));
    assert!(!manifest.capabilities.contains(Capability::Native));

    let lua = manifest.lua.as_ref().unwrap();
    assert_eq!(lua.entry.as_deref(), Some("demo_addon_main"));
    assert_eq!(lua.modules, vec!["demo_addon_sub".to_string()]);
    assert!(lua.contexts.is_empty());

    let plugin = manifest.plugin.as_ref().unwrap();
    assert_eq!(plugin.name, "demo_addon_native");
    assert_eq!(plugin.abi, 1);
    assert_eq!(plugin.api_min.as_ref().unwrap().to_string(), "1.0.0");
    assert!(!plugin.required);
    assert_eq!(plugin.entry, "gwe_plugin_init");

    assert_eq!(manifest.settings.len(), 2);
    let first = &manifest.settings[0];
    assert_eq!(first.id, "hits_enabled");
    assert_eq!(first.kind, "bool");
    assert_eq!(first.default, Some(SettingValue::Bool(true)));
    assert_eq!(first.label.as_deref(), Some("st_demo_hits_enabled"));
    assert_eq!(first.description.as_deref(), Some("st_demo_hits_enabled_desc"));
    assert_eq!(first.tab.as_deref(), Some("gameplay"));
    assert_eq!(first.order, 50);
    assert_eq!(first.scope, SettingScope::Saved);
    let second = &manifest.settings[1];
    assert_eq!(second.id, "hits_multiplier");
    assert_eq!(second.kind, "float");
    assert_eq!(second.default, Some(SettingValue::Float(1.0)));
    assert_eq!(second.min, Some(0.1));
    assert_eq!(second.max, Some(5.0));
    assert_eq!(second.order, 0);
    assert_eq!(second.scope, SettingScope::Saved);

    assert_eq!(manifest.save.sections, vec!["state".to_string(), "timers".to_string()]);
    assert_eq!(manifest.locales, vec!["rus".to_string(), "eng".to_string()]);
    let catalog = manifest.catalog.as_ref().unwrap();
    assert_eq!(catalog.tags, vec!["gameplay".to_string(), "demo".to_string()]);
    assert_eq!(catalog.homepage.as_deref(), Some("https://example.invalid/demo_addon"));
    assert_eq!(catalog.preview.as_deref(), Some("ui/demo_addon_preview"));
    let integrity = manifest.integrity.as_ref().unwrap();
    assert_eq!(integrity.algorithm, "sha256");
    assert_eq!(integrity.content_hash, "");
    assert!(integrity.signature.is_none());
    assert!(manifest.pack.is_none());
    assert!(manifest.config.is_none());
}

#[test]
fn minimal_fixture_uses_defaults() {
    let manifest = Manifest::parse_str(&fixture("valid", "minimal.toml")).unwrap();
    assert_eq!(manifest.addon.id.as_str(), "minimal");
    assert_eq!(manifest.addon.sides, Side::Shared);
    assert_eq!(manifest.addon.priority, 0);
    assert_eq!(manifest.addon.save_compat, 1);
    assert!(manifest.addon.authors.is_empty());
    assert!(manifest.addon.api_min.is_none());
    assert!(!manifest.addon.pack);
    assert!(manifest.dependencies.required.is_empty());
    assert!(manifest.content.is_empty());
    assert!(manifest.lua.is_none());
    assert!(manifest.plugin.is_none());
    assert!(manifest.capabilities.is_empty());
    assert!(manifest.settings.is_empty());
    assert!(manifest.save.sections.is_empty());
    assert!(manifest.locales.is_empty());
    assert!(manifest.catalog.is_none());
    assert!(manifest.integrity.is_none());
    assert!(manifest.pack.is_none());
}

#[test]
fn pack_fixture_sets_pack_flag_and_metadata() {
    let manifest = Manifest::parse_str(&fixture("valid", "pack.toml")).unwrap();
    assert!(manifest.addon.pack);
    assert_eq!(manifest.addon.sides, Side::Server);
    assert_eq!(manifest.addon.priority, -5);
    assert_eq!(manifest.addon.kind, "location");
    let pack = manifest.pack.as_ref().unwrap();
    assert_eq!(pack.name.as_deref(), Some("st_big_pack_name"));
    assert_eq!(pack.description.as_deref(), Some("st_big_pack_desc"));
    assert_eq!(pack.preview.as_deref(), Some("ui/big_pack_preview"));
    assert_eq!(manifest.dependencies.load_before[0].as_str(), "other_pack");
    assert_eq!(manifest.content[0].path, "content");
    assert_eq!(manifest.content[0].priority, 10);
    assert_eq!(manifest.content[0].exclude, vec!["configs/levels/menu.ltx".to_string()]);
    assert!(manifest.content[0].private.is_empty());
}

#[test]
fn lua_contexts_fixture_parses_sides() {
    let manifest = Manifest::parse_str(&fixture("valid", "lua_contexts.toml")).unwrap();
    let lua = manifest.lua.as_ref().unwrap();
    assert_eq!(lua.entry.as_deref(), Some("side_mod_main"));
    assert_eq!(lua.modules.len(), 2);
    assert_eq!(lua.contexts.len(), 2);
    assert_eq!(lua.contexts[0].side, Side::Client);
    assert_eq!(lua.contexts[0].entry, "side_mod_client");
    assert_eq!(lua.contexts[1].side, Side::Server);
    assert_eq!(lua.contexts[1].entry, "side_mod_server");
    assert_eq!(manifest.addon.api_min.as_ref().unwrap().to_string(), "1.0.0");
}

#[test]
fn top_level_locales_array_is_accepted() {
    let manifest = Manifest::parse_str(&fixture("valid", "top_level_locales.toml")).unwrap();
    assert_eq!(manifest.locales, vec!["rus".to_string(), "eng".to_string(), "ukr".to_string()]);
    assert_eq!(manifest.addon.kind, "localization");
}

#[test]
fn custom_kind_is_valid_with_warning() {
    let outcome = parse_manifest(&fixture("valid", "custom_kind.toml"));
    assert!(outcome.is_valid());
    let warnings: Vec<_> = outcome.warnings().collect();
    assert_eq!(warnings.len(), 1);
    assert_eq!(warnings[0].code, codes::KIND_CUSTOM);
    assert_eq!(warnings[0].path, "addon.kind");
    let manifest = outcome.manifest.clone().unwrap();
    assert_eq!(manifest.addon.kind, "my_custom_kind");
    assert!(manifest.capabilities.contains(Capability::Ui));
    assert!(manifest.capabilities.contains(Capability::Render));
    assert!(!manifest.capabilities.contains(Capability::Console));
}

#[test]
fn manifest_parse_str_returns_errors_as_vec() {
    let ok = Manifest::parse_str(&fixture("valid", "minimal.toml"));
    assert!(ok.is_ok());
    let err = Manifest::parse_str(&fixture("invalid", "bad_id.toml")).unwrap_err();
    assert!(err.iter().any(|d| d.code == codes::ADDON_ID));
    assert!(Manifest::parse_str_with(&fixture("valid", "minimal.toml"), &ValidateOptions::strict()).is_ok());
}
