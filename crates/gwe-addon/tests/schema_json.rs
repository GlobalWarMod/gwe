use std::collections::BTreeSet;
use std::fs;
use std::path::PathBuf;

use gwe_addon::{Capability, ADDON_SCHEMA_JSON, ADDON_SCHEMA_PATH, KNOWN_KINDS};
use serde_json::Value as Json;

fn schema() -> Json {
    serde_json::from_str(ADDON_SCHEMA_JSON).expect("addon.schema.json must be valid JSON")
}

fn obj<'a>(value: &'a Json, what: &str) -> &'a serde_json::Map<String, Json> {
    value
        .as_object()
        .unwrap_or_else(|| panic!("expected JSON object at {what}"))
}

fn keys_of(value: &Json, what: &str) -> BTreeSet<String> {
    obj(value, what).keys().cloned().collect()
}

/// Follow `{"$ref": "#/$defs/<name>"}` one or more levels.
fn resolve<'a>(root: &'a Json, mut node: &'a Json) -> &'a Json {
    loop {
        let Some(reference) = node.get("$ref").and_then(Json::as_str) else {
            return node;
        };
        let name = reference
            .strip_prefix("#/$defs/")
            .unwrap_or_else(|| panic!("unexpected $ref {reference}"));
        node = &root["$defs"][name];
    }
}

fn properties<'a>(root: &'a Json, node: &'a Json, what: &str) -> &'a serde_json::Map<String, Json> {
    obj(&resolve(root, node)["properties"], what)
}

#[test]
fn schema_is_valid_json_with_expected_header() {
    let schema = schema();
    let root = obj(&schema, "root");
    assert_eq!(root["$schema"], "https://json-schema.org/draft/2020-12/schema");
    assert_eq!(root["type"], "object");
    let required: Vec<&str> = root["required"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap())
        .collect();
    assert_eq!(required, vec!["schema", "addon"]);
    assert_eq!(root["properties"]["schema"]["const"], 1);
    assert_eq!(root["additionalProperties"], Json::Bool(false));
}

#[test]
fn schema_lists_every_manifest_section_and_no_wasm() {
    let schema = schema();
    let props = properties(&schema, &schema, "root");
    let section_names: BTreeSet<&str> = props.keys().map(String::as_str).collect();
    for expected in [
        "schema",
        "addon",
        "dependencies",
        "content",
        "lua",
        "plugin",
        "capabilities",
        "settings",
        "save",
        "config",
        "locales",
        "catalog",
        "integrity",
        "pack",
    ] {
        assert!(section_names.contains(expected), "schema misses section `{expected}`");
    }
    assert!(!section_names.contains("wasm"), "schema must not contain [wasm] (Q4)");
    assert!(!props.contains_key("trust"), "trust must never be in the manifest");
    let defs = keys_of(&schema["$defs"], "$defs");
    assert!(defs.contains("addon"));
    assert!(defs.contains("plugin"));
    assert!(defs.contains("setting"));
    assert!(!defs.contains("wasm"));
    assert_eq!(props["plugin"]["$ref"], "#/$defs/plugin");
}

#[test]
fn schema_matches_capabilities_and_known_kinds() {
    let schema = schema();
    let caps_props = properties(&schema, &schema["properties"]["capabilities"], "capabilities");
    let schema_caps: BTreeSet<&str> = caps_props.keys().map(String::as_str).collect();
    let model_caps: BTreeSet<&str> = Capability::ALL.iter().map(|c| c.name()).collect();
    assert_eq!(schema_caps, model_caps);
    for capability in Capability::ALL {
        assert!(Capability::parse(capability.name()) == Some(*capability));
    }
    let kinds = schema["$defs"]["addon"]["properties"]["kind"]["examples"]
        .as_array()
        .unwrap();
    let schema_kinds: Vec<&str> = kinds.iter().map(|v| v.as_str().unwrap()).collect();
    assert_eq!(schema_kinds, KNOWN_KINDS.to_vec());
    assert_eq!(schema["$defs"]["addon"]["properties"]["sides"]["enum"], serde_json::json!(["shared", "client", "server"]));
    assert_eq!(schema["$defs"]["plugin"]["properties"]["abi"]["const"], 1);
}

#[test]
fn schema_file_on_disk_matches_embedded_constant() {
    let manifest_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let repo_root = manifest_dir.join("..").join("..");
    let disk_path = repo_root.join(ADDON_SCHEMA_PATH);
    assert!(disk_path.is_file(), "missing schema file at {}", disk_path.display());
    let on_disk = fs::read_to_string(&disk_path).unwrap();
    assert_eq!(on_disk, ADDON_SCHEMA_JSON);
    let in_crate = manifest_dir.join("schema").join("addon.schema.json");
    assert_eq!(fs::read_to_string(in_crate).unwrap(), ADDON_SCHEMA_JSON);
}

#[test]
fn valid_fixtures_use_only_keys_declared_in_the_schema() {
    let schema = schema();
    let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests")
        .join("fixtures")
        .join("valid");
    let mut checked = 0;
    for entry in fs::read_dir(&dir).unwrap() {
        let path = entry.unwrap().path();
        if path.extension().and_then(|e| e.to_str()) != Some("toml") {
            continue;
        }
        let name = path.file_name().unwrap().to_string_lossy().to_string();
        let src = fs::read_to_string(&path).unwrap();
        let value: toml::Value = toml::from_str(&src).unwrap();
        let table = value.as_table().unwrap();
        let top_props = properties(&schema, &schema, "root");
        for (key, value) in table {
            assert!(
                top_props.contains_key(key),
                "{name}: top-level key `{key}` is not declared in the JSON schema"
            );
            if let Some(sub) = value.as_table() {
                let sub_props: Option<&serde_json::Map<String, Json>> = match key.as_str() {
                    "addon" => Some(properties(&schema, &schema["$defs"]["addon"], "addon")),
                    "dependencies" => Some(properties(&schema, &schema["$defs"]["dependencies"], "dependencies")),
                    "capabilities" => Some(properties(&schema, &schema["$defs"]["capabilities"], "capabilities")),
                    "plugin" => Some(properties(&schema, &schema["$defs"]["plugin"], "plugin")),
                    "lua" => Some(properties(&schema, &schema["$defs"]["lua"], "lua")),
                    "save" => Some(properties(&schema, &schema["$defs"]["save"], "save")),
                    "catalog" => Some(properties(&schema, &schema["$defs"]["catalog"], "catalog")),
                    "integrity" => Some(properties(&schema, &schema["$defs"]["integrity"], "integrity")),
                    "pack" => Some(properties(&schema, &schema["$defs"]["pack"], "pack")),
                    _ => None,
                };
                if let Some(sub_props) = sub_props {
                    for sub_key in sub.keys() {
                        assert!(
                            sub_props.contains_key(sub_key),
                            "{name}: key `{key}.{sub_key}` is not declared in the JSON schema"
                        );
                    }
                }
            }
        }
        if let Some(settings) = table.get("settings").and_then(|v| v.as_array()) {
            let setting_props = properties(&schema, &schema["$defs"]["setting"], "setting");
            for (i, item) in settings.iter().enumerate() {
                for key in item.as_table().unwrap().keys() {
                    assert!(
                        setting_props.contains_key(key),
                        "{name}: settings[{i}].{key} is not declared in the JSON schema"
                    );
                }
            }
        }
        if let Some(content) = table.get("content").and_then(|v| v.as_array()) {
            let layer_props = properties(&schema, &schema["$defs"]["contentLayer"], "contentLayer");
            for item in content {
                for key in item.as_table().unwrap().keys() {
                    assert!(
                        layer_props.contains_key(key),
                        "{name}: content item key `{key}` is not declared in the JSON schema"
                    );
                }
            }
        }
        checked += 1;
    }
    assert!(checked >= 6);
}
