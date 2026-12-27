//! Parsers of the manifest sections from plan 45 §4.11 / §7 / §9.1:
//! `[capabilities]`, `[[settings]]`, `[save]`, `[config]`, `[locales]`,
//! `[catalog]`, `[integrity]`, `[pack]`.

use std::collections::BTreeSet;

use toml::{Table, Value as Toml};

use super::addon::{parse_pack_table, validate_relative_path};
use super::{check_duplicates, join, simple_id_valid, toml_type_name, Validator};
use crate::diagnostic::codes;
use crate::manifest::*;

const SETTING_KINDS: &[&str] = &["bool", "int", "float", "string", "enum"];

pub(super) fn parse_capabilities(
    v: &mut Validator,
    table: &Table,
    has_plugin: bool,
) -> Capabilities {
    let mut caps = Capabilities::new();
    let Some(value) = table.get("capabilities") else {
        return caps;
    };
    let Some(section) = v.expect_table(value, "capabilities") else {
        return caps;
    };
    for (key, value) in section {
        let path = format!("capabilities.{key}");
        match Capability::parse(key) {
            Some(capability) => match value {
                Toml::Boolean(true) => caps.insert(capability),
                Toml::Boolean(false) => {}
                other => v.error(
                    codes::CAPABILITY_TYPE,
                    path,
                    format!(
                        "capability `{key}` must be a boolean, got {}",
                        toml_type_name(other)
                    ),
                ),
            },
            None => {
                let message = format!("unknown capability `{key}`");
                if v.is_strict() {
                    v.error(codes::CAPABILITY_UNKNOWN, path, message);
                } else {
                    v.warning(codes::CAPABILITY_UNKNOWN, path, message);
                }
            }
        }
    }
    if caps.contains(Capability::Native) && !has_plugin {
        v.warning(
            codes::NATIVE_WITHOUT_PLUGIN,
            "capabilities.native",
            "capability `native` is declared without a [plugin] section",
        );
    }
    caps
}

pub(super) fn parse_settings(v: &mut Validator, table: &Table) -> Vec<SettingDef> {
    let mut settings = Vec::new();
    let Some(value) = table.get("settings") else {
        return settings;
    };
    let Some(array) = v.expect_array(value, "settings") else {
        return settings;
    };
    let mut seen: BTreeSet<String> = BTreeSet::new();
    for (i, item) in array.iter().enumerate() {
        let path = format!("settings[{i}]");
        let Some(section) = v.expect_table(item, &path) else {
            continue;
        };
        v.check_unknown(
            section,
            &path,
            &[
                "id",
                "type",
                "default",
                "min",
                "max",
                "enum",
                "label",
                "description",
                "tab",
                "order",
                "scope",
                "requires",
            ],
        );

        let id = match section.get("id") {
            None => {
                v.error(codes::SETTING_ID, format!("{path}.id"), "missing required field `id`");
                String::new()
            }
            Some(Toml::String(s)) => {
                if !simple_id_valid(s) {
                    v.error(
                        codes::SETTING_ID,
                        format!("{path}.id"),
                        format!("invalid setting id '{s}': expected [a-z0-9_]{{1,64}}"),
                    );
                }
                s.clone()
            }
            Some(other) => {
                v.error(
                    codes::SETTING_ID,
                    format!("{path}.id"),
                    format!("`id` must be a string, got {}", toml_type_name(other)),
                );
                String::new()
            }
        };
        if !id.is_empty() && !seen.insert(id.clone()) {
            v.error(
                codes::SETTING_DUPLICATE,
                format!("{path}.id"),
                format!("duplicate setting id '{id}'"),
            );
        }

        let kind = match section.get("type") {
            None => {
                v.error(codes::SETTING_TYPE, format!("{path}.type"), "missing required field `type`");
                String::new()
            }
            Some(Toml::String(s)) if SETTING_KINDS.contains(&s.as_str()) => s.clone(),
            Some(Toml::String(s)) => {
                v.error(
                    codes::SETTING_TYPE,
                    format!("{path}.type"),
                    format!("unknown setting type '{s}': expected bool, int, float, string or enum"),
                );
                s.clone()
            }
            Some(other) => {
                v.error(
                    codes::SETTING_TYPE,
                    format!("{path}.type"),
                    format!("`type` must be a string, got {}", toml_type_name(other)),
                );
                String::new()
            }
        };

        let enum_values = v.opt_string_array(section, "enum", &path);
        if kind == "enum" && enum_values.is_empty() {
            v.error(
                codes::SETTING_ENUM,
                format!("{path}.enum"),
                "enum setting requires a non-empty `enum` list of strings",
            );
        }
        if kind != "enum" && !enum_values.is_empty() && SETTING_KINDS.contains(&kind.as_str()) {
            v.error(
                codes::SETTING_ENUM,
                format!("{path}.enum"),
                "`enum` is only allowed for settings with type = \"enum\"",
            );
        }
        if enum_values.iter().any(|value| value.is_empty()) {
            v.error(
                codes::SETTING_ENUM,
                format!("{path}.enum"),
                "enum values must not be empty",
            );
        }

        let default = parse_setting_default(v, section, &path, &kind, &enum_values);
        let min = v.opt_f64(section, "min", &path);
        let max = v.opt_f64(section, "max", &path);
        if (min.is_some() || max.is_some()) && !matches!(kind.as_str(), "int" | "float" | "") {
            v.error(
                codes::SETTING_RANGE,
                format!("{path}.min"),
                "`min`/`max` are only allowed for int and float settings",
            );
        }
        if let (Some(min), Some(max)) = (min, max) {
            if min > max {
                v.error(
                    codes::SETTING_RANGE,
                    format!("{path}.min"),
                    format!("`min` ({min}) must not be greater than `max` ({max})"),
                );
            }
        }

        let label = v.opt_string(section, "label", &path);
        let description = v.opt_string(section, "description", &path);
        let tab = v.opt_string(section, "tab", &path);
        let order = v.opt_i32(section, "order", &path).unwrap_or(0);
        let scope = match v.opt_string(section, "scope", &path) {
            Some(raw) => match SettingScope::parse(&raw) {
                Some(scope) => scope,
                None => {
                    v.error(
                        codes::SETTING_SCOPE,
                        format!("{path}.scope"),
                        format!("invalid setting scope '{raw}': expected saved, session or profile"),
                    );
                    SettingScope::Saved
                }
            },
            None => SettingScope::Saved,
        };
        let requires = v.opt_string_array(section, "requires", &path);
        for (j, requires_id) in requires.iter().enumerate() {
            if !simple_id_valid(requires_id) {
                v.error(
                    codes::SETTING_ID,
                    format!("{path}.requires[{j}]"),
                    format!("invalid setting id '{requires_id}' in `requires`"),
                );
            }
        }

        settings.push(SettingDef {
            id,
            kind,
            default,
            min,
            max,
            enum_values,
            label,
            description,
            tab,
            order,
            scope,
            requires,
        });
    }
    settings
}

fn parse_setting_default(
    v: &mut Validator,
    section: &Table,
    path: &str,
    kind: &str,
    enum_values: &[String],
) -> Option<SettingValue> {
    let Some(value) = section.get("default") else {
        return None;
    };
    let default_path = format!("{path}.default");
    let parsed = match value {
        Toml::Boolean(b) => SettingValue::Bool(*b),
        Toml::Integer(n) => SettingValue::Int(*n),
        Toml::Float(f) => SettingValue::Float(*f),
        Toml::String(s) => SettingValue::Str(s.clone()),
        other => {
            v.error(
                codes::SETTING_DEFAULT,
                default_path,
                format!(
                    "unsupported default value type {} (expected bool, int, float or string)",
                    toml_type_name(other)
                ),
            );
            return None;
        }
    };
    let matches = match (kind, &parsed) {
        ("bool", SettingValue::Bool(_)) => true,
        ("int", SettingValue::Int(_)) => true,
        ("float", SettingValue::Float(_)) => true,
        ("float", SettingValue::Int(_)) => true,
        ("string", SettingValue::Str(_)) => true,
        ("enum", SettingValue::Str(text)) => {
            if enum_values.is_empty() || enum_values.contains(text) {
                true
            } else {
                v.error(
                    codes::SETTING_DEFAULT,
                    default_path,
                    format!("default '{text}' is not one of the enum values"),
                );
                return None;
            }
        }
        ("", _) => true,
        _ => {
            v.error(
                codes::SETTING_DEFAULT,
                default_path,
                format!(
                    "default {} does not match setting type '{}'",
                    parsed.type_name(),
                    kind
                ),
            );
            return None;
        }
    };
    if !matches {
        return None;
    }
    match (kind, parsed) {
        ("float", SettingValue::Int(n)) => Some(SettingValue::Float(n as f64)),
        (_, value) => Some(value),
    }
}

pub(super) fn parse_save(v: &mut Validator, table: &Table) -> SaveSection {
    let mut save = SaveSection::default();
    let Some(value) = table.get("save") else {
        return save;
    };
    let Some(section) = v.expect_table(value, "save") else {
        return save;
    };
    v.check_unknown(section, "save", &["sections"]);
    save.sections = v.opt_string_array(section, "sections", "save");
    let mut seen: BTreeSet<String> = BTreeSet::new();
    for (i, name) in save.sections.iter().enumerate() {
        if !simple_id_valid(name) {
            v.error(
                codes::SAVE_SECTION,
                format!("save.sections[{i}]"),
                format!("invalid save section name '{name}': expected [a-z0-9_]{{1,64}}"),
            );
        }
    }
    check_duplicates(
        v,
        &mut seen,
        &save.sections,
        "save.sections",
        codes::SAVE_SECTION_DUPLICATE,
    );
    save
}

pub(super) fn parse_config(v: &mut Validator, table: &Table) -> Option<ConfigSection> {
    let value = table.get("config")?;
    let section = v.expect_table(value, "config")?;
    v.check_unknown(section, "config", &["patches", "schema"]);
    let mut config = ConfigSection::default();
    if let Some(value) = section.get("patches") {
        config.patches = string_or_string_array(v, value, "config.patches");
    }
    if let Some(value) = section.get("schema") {
        config.schema = string_or_string_array(v, value, "config.schema");
    }
    for (field, items) in [("patches", &config.patches), ("schema", &config.schema)] {
        for (i, path) in items.iter().enumerate() {
            if let Err(reason) = validate_relative_path(path) {
                v.error(
                    codes::CONTENT_PATH,
                    format!("config.{field}[{i}]"),
                    format!("invalid path '{path}': {reason}"),
                );
            }
        }
    }
    Some(config)
}

fn string_or_string_array(v: &mut Validator, value: &Toml, path: &str) -> Vec<String> {
    match value {
        Toml::String(s) => vec![s.clone()],
        Toml::Array(_) => v.string_array(value, path),
        other => {
            v.error(
                codes::FIELD_TYPE,
                path,
                format!(
                    "expected string or array of strings, got {}",
                    toml_type_name(other)
                ),
            );
            Vec::new()
        }
    }
}

pub(super) fn parse_locales(v: &mut Validator, table: &Table) -> Vec<String> {
    let mut languages = Vec::new();
    match table.get("locales") {
        None => {}
        Some(Toml::Array(_)) => {
            languages = v.string_array(&table["locales"], "locales");
        }
        Some(Toml::Table(section)) => {
            v.check_unknown(section, "locales", &["languages"]);
            match section.get("languages") {
                Some(_) => {
                    languages = v.opt_string_array(section, "languages", "locales");
                }
                None => v.error(
                    codes::FIELD_TYPE,
                    "locales.languages",
                    "missing required field `languages` in [locales]",
                ),
            }
        }
        Some(other) => v.error(
            codes::FIELD_TYPE,
            "locales",
            format!(
                "`locales` must be a table with `languages` or an array, got {}",
                toml_type_name(other)
            ),
        ),
    }
    for (i, lang) in languages.iter().enumerate() {
        let valid = !lang.is_empty()
            && lang.len() <= 16
            && lang
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'));
        if !valid {
            v.error(
                codes::LOCALE,
                format!("locales[{i}]"),
                format!("invalid language tag '{lang}': expected [A-Za-z0-9_-]{{1,16}}"),
            );
        }
    }
    languages
}

pub(super) fn parse_catalog(v: &mut Validator, table: &Table) -> Option<CatalogSection> {
    let value = table.get("catalog")?;
    let section = v.expect_table(value, "catalog")?;
    v.check_unknown(
        section,
        "catalog",
        &["tags", "homepage", "preview", "changelog", "released", "game"],
    );
    let tags = v.opt_string_array(section, "tags", "catalog");
    let homepage = v.opt_string(section, "homepage", "catalog");
    if let Some(url) = &homepage {
        if !(url.starts_with("http://") || url.starts_with("https://")) {
            v.error(
                codes::CATALOG_HOMEPAGE,
                "catalog.homepage",
                format!("invalid homepage '{url}': expected an http:// or https:// URL"),
            );
        }
    }
    let preview = v.opt_string(section, "preview", "catalog");
    let changelog = v.opt_string(section, "changelog", "catalog");
    let released = v.opt_string(section, "released", "catalog");
    let game = match section.get("game") {
        Some(Toml::String(s)) => vec![s.clone()],
        Some(Toml::Array(_)) => v.string_array(&section["game"], "catalog.game"),
        Some(other) => {
            v.error(
                codes::FIELD_TYPE,
                "catalog.game",
                format!("expected string or array of strings, got {}", toml_type_name(other)),
            );
            Vec::new()
        }
        None => Vec::new(),
    };
    Some(CatalogSection {
        tags,
        homepage,
        preview,
        changelog,
        released,
        game,
    })
}

pub(super) fn parse_integrity(v: &mut Validator, table: &Table) -> Option<IntegritySection> {
    let value = table.get("integrity")?;
    let section = v.expect_table(value, "integrity")?;
    v.check_unknown(
        section,
        "integrity",
        &["algorithm", "content_hash", "signature", "signed_by"],
    );
    let mut integrity = IntegritySection::default();
    if let Some(algorithm) = v.opt_string(section, "algorithm", "integrity") {
        if algorithm != "sha256" {
            // Only SHA-256 is implemented (`sha256.rs`). Known-but-unsupported
            // names (e.g. blake3) and unknown names are diagnosed explicitly
            // instead of silently accepting a hash that is never verified.
            let reason = if algorithm == "blake3" {
                "unsupported integrity algorithm 'blake3' (reserved, not implemented; supported: sha256)"
            } else {
                "unknown integrity algorithm"
            };
            v.warning(
                codes::INTEGRITY_ALGORITHM,
                "integrity.algorithm",
                format!("{reason}: '{algorithm}' — content_hash is not verified (supported: sha256)"),
            );
        }
        integrity.algorithm = algorithm;
    }
    if let Some(hash) = v.opt_string(section, "content_hash", "integrity") {
        if !hash.is_empty() {
            let expected = match integrity.algorithm.as_str() {
                "sha256" => Some(64usize),
                _ => None,
            };
            let is_hex = hash.bytes().all(|b| b.is_ascii_hexdigit());
            let length_ok = match expected {
                Some(len) => hash.len() == len,
                None => hash.len() >= 8 && hash.len() % 2 == 0,
            };
            if !is_hex || !length_ok {
                let detail = match expected {
                    Some(len) => format!("expected {len} hex characters for {}", integrity.algorithm),
                    None => "expected an even number of hex characters".to_string(),
                };
                v.error(
                    codes::INTEGRITY_HASH,
                    "integrity.content_hash",
                    format!("invalid content_hash '{hash}': {detail}"),
                );
            }
        }
        integrity.content_hash = hash;
    }
    integrity.signature = v.opt_string(section, "signature", "integrity");
    integrity.signed_by = v.opt_string(section, "signed_by", "integrity");
    Some(integrity)
}

pub(super) fn parse_pack(v: &mut Validator, table: &Table) -> Option<PackSection> {
    let value = table.get("pack")?;
    match value {
        Toml::Table(section) => Some(parse_pack_table(v, section, "pack")),
        other => {
            v.error(
                codes::FIELD_TYPE,
                "pack",
                format!("[pack] must be a table, got {}", toml_type_name(other)),
            );
            None
        }
    }
}

#[allow(dead_code)]
fn unreachable_join(path: &str, key: &str) -> String {
    join(path, key)
}
