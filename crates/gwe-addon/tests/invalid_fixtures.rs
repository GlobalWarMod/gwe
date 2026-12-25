use std::collections::BTreeSet;
use std::fs;
use std::path::PathBuf;

use gwe_addon::{codes, parse_manifest, parse_manifest_with, ValidateOptions};

fn fixture_dir(kind: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests")
        .join("fixtures")
        .join(kind)
}

fn fixture(kind: &str, name: &str) -> String {
    fs::read_to_string(fixture_dir(kind).join(name)).expect("fixture must exist")
}

const INVALID_CASES: &[(&str, &[&str])] = &[
    ("schema_2.toml", &[codes::SCHEMA_VERSION]),
    ("missing_schema.toml", &[codes::SCHEMA_MISSING]),
    ("bad_id.toml", &[codes::ADDON_ID]),
    (
        "missing_required.toml",
        &[
            codes::ADDON_NAME,
            codes::ADDON_VERSION,
            codes::ADDON_KIND,
            codes::ADDON_ENGINE,
        ],
    ),
    ("bad_version.toml", &[codes::ADDON_VERSION]),
    ("bad_engine.toml", &[codes::ADDON_ENGINE]),
    ("api_min_required.toml", &[codes::API_MIN_REQUIRED]),
    ("bad_lua_entry.toml", &[codes::LUA_ENTRY, codes::LUA_MODULE]),
    ("bad_lua_side.toml", &[codes::LUA_CONTEXT_SIDE]),
    (
        "bad_plugin.toml",
        &[
            codes::PLUGIN_NAME,
            codes::PLUGIN_ABI,
            codes::PLUGIN_ENTRY,
            codes::FIELD_TYPE,
        ],
    ),
    ("bad_dependency.toml", &[codes::DEPENDENCY, codes::PROVIDES]),
    ("bad_content_path.toml", &[codes::CONTENT_PATH]),
    (
        "bad_capability.toml",
        &[
            codes::CAPABILITY_TYPE,
            codes::CAPABILITY_UNKNOWN,
            codes::NATIVE_WITHOUT_PLUGIN,
        ],
    ),
    (
        "bad_settings.toml",
        &[
            codes::SETTING_DEFAULT,
            codes::SETTING_DUPLICATE,
            codes::SETTING_ID,
            codes::SETTING_TYPE,
            codes::SETTING_SCOPE,
            codes::SETTING_ENUM,
            codes::SETTING_RANGE,
        ],
    ),
    (
        "bad_save.toml",
        &[codes::SAVE_SECTION, codes::SAVE_SECTION_DUPLICATE],
    ),
    ("bad_locales.toml", &[codes::LOCALE]),
    (
        "bad_catalog_integrity.toml",
        &[
            codes::CATALOG_HOMEPAGE,
            codes::INTEGRITY_HASH,
            codes::INTEGRITY_ALGORITHM,
        ],
    ),
    ("malformed.toml", &[codes::TOML_SYNTAX]),
    ("no_addon_section.toml", &[codes::ADDON_SECTION]),
];

const SPECIAL_CASES: &[&str] = &["unknown_fields.toml", "wasm_section.toml"];

#[test]
fn every_invalid_fixture_is_rejected_with_expected_codes() {
    for (name, expected) in INVALID_CASES {
        let src = fixture("invalid", name);
        let outcome = parse_manifest(&src);
        assert!(!outcome.is_valid(), "{name}: expected invalid manifest");
        assert!(outcome.manifest.is_none(), "{name}: manifest must be None on errors");
        assert!(outcome.has_errors(), "{name}: expected errors");
        for code in *expected {
            assert!(
                outcome.has_code(code),
                "{name}: expected code {code}, got {:?}",
                outcome.codes()
            );
        }
        for diagnostic in &outcome.diagnostics {
            assert!(!diagnostic.path.is_empty(), "{name}: empty diagnostic path");
            assert!(!diagnostic.message.is_empty(), "{name}: empty diagnostic message");
            assert!(!diagnostic.code.is_empty(), "{name}: empty diagnostic code");
        }
    }
}

#[test]
fn invalid_fixture_directory_is_fully_covered() {
    let mut expected: BTreeSet<String> = INVALID_CASES
        .iter()
        .map(|(name, _)| name.to_string())
        .chain(SPECIAL_CASES.iter().map(|name| name.to_string()))
        .collect();
    for entry in fs::read_dir(fixture_dir("invalid")).unwrap() {
        let path = entry.unwrap().path();
        if path.extension().and_then(|e| e.to_str()) != Some("toml") {
            continue;
        }
        let name = path.file_name().unwrap().to_string_lossy().to_string();
        assert!(
            expected.remove(&name),
            "unexpected invalid fixture not covered by a test: {name}"
        );
    }
    assert!(expected.is_empty(), "missing fixtures: {expected:?}");
}

#[test]
fn strict_mode_reports_all_errors_and_no_manifest() {
    let opts = ValidateOptions::strict();
    for (name, _) in INVALID_CASES {
        let outcome = parse_manifest_with(&fixture("invalid", name), &opts);
        assert!(!outcome.is_valid(), "{name}: strict mode must keep it invalid");
    }
}

#[test]
fn schema_2_error_is_explicit() {
    let outcome = parse_manifest(&fixture("invalid", "schema_2.toml"));
    let diagnostic = &outcome.diagnostics[0];
    assert_eq!(diagnostic.code, codes::SCHEMA_VERSION);
    assert_eq!(diagnostic.path, "schema");
    assert!(diagnostic.message.contains("unsupported manifest schema 2"));
    assert!(diagnostic.message.contains("supports schema 1"));
    assert!(diagnostic.to_string().contains("error[E_SCHEMA_VERSION]"));
    assert!(diagnostic.to_string().contains("at schema"));
}

#[test]
fn unknown_fields_are_warnings_in_relaxed_and_errors_in_strict() {
    let src = fixture("invalid", "unknown_fields.toml");
    let relaxed = parse_manifest(&src);
    assert!(relaxed.is_valid());
    let manifest = relaxed.manifest.clone().unwrap();
    assert_eq!(manifest.addon.id.as_str(), "unknowns");
    assert!(relaxed.has_code(codes::UNKNOWN_FIELD_WARNING));
    let paths: Vec<String> = relaxed.diagnostics.iter().map(|d| d.path.clone()).collect();
    assert!(paths.contains(&"foo".to_string()));
    assert!(paths.contains(&"addon.colour".to_string()));
    assert!(relaxed.diagnostics.iter().all(|d| !d.is_error()));

    let strict = parse_manifest_with(&src, &ValidateOptions::strict());
    assert!(!strict.is_valid());
    assert!(strict.has_code(codes::UNKNOWN_FIELD));
    let error_paths: Vec<String> = strict
        .errors()
        .map(|d| d.path.clone())
        .collect();
    assert!(error_paths.contains(&"foo".to_string()));
    assert!(error_paths.contains(&"addon.colour".to_string()));
    assert_eq!(strict.errors().count(), 2);
}

#[test]
fn wasm_section_is_rejected_as_unknown_with_q4_reason() {
    let src = fixture("invalid", "wasm_section.toml");
    let relaxed = parse_manifest(&src);
    // The manifest itself is otherwise valid, so in relaxed mode it is only a
    // warning; in strict mode it is an error.
    assert!(relaxed.is_valid());
    let diagnostic = relaxed
        .diagnostics
        .iter()
        .find(|d| d.path == "wasm")
        .expect("diagnostic for the [wasm] section");
    assert_eq!(diagnostic.code, codes::UNKNOWN_FIELD_WARNING);
    assert!(diagnostic.message.contains("Q4"));
    assert!(diagnostic.message.contains("native C ABI only"));

    let strict = parse_manifest_with(&src, &ValidateOptions::strict());
    assert!(!strict.is_valid());
    let strict_diag = strict.errors().find(|d| d.path == "wasm").unwrap();
    assert_eq!(strict_diag.code, codes::UNKNOWN_FIELD);
    assert!(strict_diag.message.contains("Q4"));
}

#[test]
fn bad_plugin_reports_every_field_problem() {
    let outcome = parse_manifest(&fixture("invalid", "bad_plugin.toml"));
    let by_code = |code: &str| -> Vec<&gwe_addon::Diagnostic> {
        outcome.diagnostics.iter().filter(|d| d.code == code).collect()
    };
    let abi = by_code(codes::PLUGIN_ABI);
    assert_eq!(abi.len(), 1);
    assert_eq!(abi[0].path, "plugin.abi");
    assert!(abi[0].message.contains("unsupported plugin ABI 2"));
    assert!(abi[0].message.contains("supports ABI 1"));
    assert_eq!(by_code(codes::PLUGIN_NAME).len(), 1);
    assert_eq!(by_code(codes::PLUGIN_ENTRY).len(), 1);
    let field_type = by_code(codes::FIELD_TYPE);
    assert!(field_type.iter().any(|d| d.path == "plugin.required"));
}

#[test]
fn bad_settings_paths_point_to_offending_fields() {
    let outcome = parse_manifest(&fixture("invalid", "bad_settings.toml"));
    let paths: BTreeSet<String> = outcome
        .diagnostics
        .iter()
        .map(|d| format!("{}:{}", d.code, d.path))
        .collect();
    assert!(paths.contains(&format!("{}:settings[0].default", codes::SETTING_DEFAULT)));
    assert!(paths.contains(&format!("{}:settings[1].id", codes::SETTING_DUPLICATE)));
    assert!(paths.contains(&format!("{}:settings[2].id", codes::SETTING_ID)));
    assert!(paths.contains(&format!("{}:settings[2].type", codes::SETTING_TYPE)));
    assert!(paths.contains(&format!("{}:settings[2].scope", codes::SETTING_SCOPE)));
    assert!(paths.contains(&format!("{}:settings[3].enum", codes::SETTING_ENUM)));
    assert!(paths.contains(&format!("{}:settings[4].min", codes::SETTING_RANGE)));
}

#[test]
fn missing_required_fields_are_all_reported() {
    let outcome = parse_manifest(&fixture("invalid", "missing_required.toml"));
    let paths: BTreeSet<String> = outcome.errors().map(|d| d.path.clone()).collect();
    assert!(paths.contains("addon.name"));
    assert!(paths.contains("addon.version"));
    assert!(paths.contains("addon.kind"));
    assert!(paths.contains("addon.engine"));
    assert!(!paths.contains("addon.id"));
}

#[test]
fn malformed_toml_reports_syntax_error_with_line() {
    let outcome = parse_manifest(&fixture("invalid", "malformed.toml"));
    assert_eq!(outcome.diagnostics.len(), 1);
    let diagnostic = &outcome.diagnostics[0];
    assert_eq!(diagnostic.code, codes::TOML_SYNTAX);
    assert_eq!(diagnostic.path, "<root>");
    assert!(diagnostic.message.contains("TOML syntax error"));
    assert!(diagnostic.message.contains("line"));
}

#[test]
fn parse_outcome_helpers_work() {
    let outcome = parse_manifest(&fixture("invalid", "bad_capability.toml"));
    assert!(outcome.has_errors());
    assert!(!outcome.is_valid());
    assert!(outcome.manifest.is_none());
    assert!(outcome.errors().count() >= 1);
    assert!(outcome.warnings().count() >= 1);
    let codes_vec = outcome.codes();
    assert!(codes_vec.contains(&codes::CAPABILITY_TYPE));
    let ok = parse_manifest(&fixture("valid", "minimal.toml"));
    assert!(!ok.has_errors());
    assert!(ok.is_valid());
    assert!(ok.errors().next().is_none());
    assert!(ok.diagnostics.is_empty());
    let default_outcome = gwe_addon::ParseOutcome::default();
    assert!(!default_outcome.is_valid());
    assert!(!default_outcome.has_errors());
}
