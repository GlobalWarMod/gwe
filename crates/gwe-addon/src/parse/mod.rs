//! `addon.toml` parser and validator (plan 45 §3.1, schema 1).
//!
//! Entry points: [`parse_manifest`], [`parse_manifest_with`] and
//! [`Manifest::parse_str`]. TOML syntax is handled by the `toml` crate; the
//! semantic layer validates every field, reports structured [`Diagnostic`]s
//! with paths and returns `None` as the manifest when any error is present
//! (the addon is then `failed`, plan 45 §3.1). Warnings do not invalidate the
//! manifest.

mod addon;
mod sections;

use std::collections::BTreeSet;

use toml::{Table, Value as Toml};

use crate::diagnostic::{codes, Diagnostic, ValidateOptions};
use crate::manifest::{Manifest, SUPPORTED_SCHEMA};
use crate::version::VersionRange;

/// Result of parsing a manifest: the manifest (only when there are no errors)
/// and every diagnostic collected.
#[derive(Clone, Debug, Default)]
pub struct ParseOutcome {
    /// Validated manifest; `None` when at least one error was reported.
    pub manifest: Option<Manifest>,
    /// All errors and warnings in source order.
    pub diagnostics: Vec<Diagnostic>,
}

impl ParseOutcome {
    /// Iterate over errors.
    pub fn errors(&self) -> impl Iterator<Item = &Diagnostic> {
        self.diagnostics.iter().filter(|d| d.is_error())
    }

    /// Iterate over warnings.
    pub fn warnings(&self) -> impl Iterator<Item = &Diagnostic> {
        self.diagnostics.iter().filter(|d| d.is_warning())
    }

    /// True when at least one error was reported (manifest is `None`).
    pub fn has_errors(&self) -> bool {
        self.diagnostics.iter().any(|d| d.is_error())
    }

    /// True when the manifest is valid.
    pub fn is_valid(&self) -> bool {
        self.manifest.is_some()
    }

    /// True when any diagnostic has the given code.
    pub fn has_code(&self, code: &str) -> bool {
        self.diagnostics.iter().any(|d| d.code == code)
    }

    /// Diagnostic codes in order.
    pub fn codes(&self) -> Vec<&'static str> {
        self.diagnostics.iter().map(|d| d.code).collect()
    }
}

/// Parse and validate an `addon.toml` with relaxed defaults.
pub fn parse_manifest(src: &str) -> ParseOutcome {
    parse_manifest_with(src, &ValidateOptions::default())
}

/// Parse and validate an `addon.toml` with explicit options.
pub fn parse_manifest_with(src: &str, options: &ValidateOptions) -> ParseOutcome {
    let table: Table = match toml::from_str(src) {
        Ok(table) => table,
        Err(err) => {
            return ParseOutcome {
                manifest: None,
                diagnostics: vec![Diagnostic::error(
                    codes::TOML_SYNTAX,
                    "<root>",
                    format!("TOML syntax error: {err}"),
                )],
            };
        }
    };
    parse_table(&table, options)
}

impl Manifest {
    /// Parse a manifest, returning either the valid manifest or every
    /// diagnostic (errors and warnings) when validation failed.
    pub fn parse_str(src: &str) -> Result<Manifest, Vec<Diagnostic>> {
        Self::parse_str_with(src, &ValidateOptions::default())
    }

    /// [`Manifest::parse_str`] with explicit options.
    pub fn parse_str_with(src: &str, options: &ValidateOptions) -> Result<Manifest, Vec<Diagnostic>> {
        let outcome = parse_manifest_with(src, options);
        match outcome.manifest {
            Some(manifest) => Ok(manifest),
            None => Err(outcome.diagnostics),
        }
    }
}

/// Parse an already decoded TOML table.
pub fn parse_table(table: &Table, options: &ValidateOptions) -> ParseOutcome {
    let mut v = Validator::new(options);
    let schema = match table.get("schema") {
        None => {
            v.error(
                codes::SCHEMA_MISSING,
                "schema",
                "missing required field `schema` (expected 1)",
            );
            return finish(None, v);
        }
        Some(Toml::Integer(n)) => *n,
        Some(other) => {
            v.error(
                codes::SCHEMA_MISSING,
                "schema",
                format!("`schema` must be an integer, got {}", toml_type_name(other)),
            );
            return finish(None, v);
        }
    };
    if schema != i64::from(SUPPORTED_SCHEMA) {
        v.error(
            codes::SCHEMA_VERSION,
            "schema",
            format!(
                "unsupported manifest schema {schema}; this build supports schema {SUPPORTED_SCHEMA}"
            ),
        );
        return finish(None, v);
    }

    v.check_unknown(table, "", TOP_LEVEL_KEYS);
    if table.keys().any(|key| key == "wasm") {
        v.note_wasm_excluded("wasm");
    }

    let (addon_info, addon_pack) = addon::parse_addon(&mut v, table);
    let dependencies = addon::parse_dependencies(&mut v, table);
    let content = addon::parse_content(&mut v, table);
    let lua = addon::parse_lua(&mut v, table, &addon_info.id);
    let plugin = addon::parse_plugin(&mut v, table);
    if (lua.is_some() || plugin.is_some()) && addon_info.api_min.is_none() && !v.has_error_at("addon.api_min") {
        v.error(
            codes::API_MIN_REQUIRED,
            "addon.api_min",
            "[addon] api_min is required when [lua] or [plugin] is present",
        );
    }
    let capabilities = sections::parse_capabilities(&mut v, table, plugin.is_some());
    let settings = sections::parse_settings(&mut v, table);
    let save = sections::parse_save(&mut v, table);
    let config = sections::parse_config(&mut v, table);
    let locales = sections::parse_locales(&mut v, table);
    let catalog = sections::parse_catalog(&mut v, table);
    let integrity = sections::parse_integrity(&mut v, table);
    let pack_table = sections::parse_pack(&mut v, table);
    let pack = pack_table.or(addon_pack);

    let manifest = Manifest {
        schema: SUPPORTED_SCHEMA,
        addon: addon_info,
        dependencies,
        content,
        lua,
        plugin,
        capabilities,
        settings,
        save,
        config,
        locales,
        catalog,
        integrity,
        pack,
    };
    finish(Some(manifest), v)
}

fn finish(manifest: Option<Manifest>, v: Validator) -> ParseOutcome {
    let has_errors = v.diagnostics.iter().any(Diagnostic::is_error);
    ParseOutcome {
        manifest: if has_errors { None } else { manifest },
        diagnostics: v.diagnostics,
    }
}

const TOP_LEVEL_KEYS: &[&str] = &[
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
];

/// Validator state shared by the section parsers.
pub(crate) struct Validator {
    diagnostics: Vec<Diagnostic>,
    options: ValidateOptions,
}

impl Validator {
    fn new(options: &ValidateOptions) -> Self {
        Self {
            diagnostics: Vec::new(),
            options: *options,
        }
    }

    pub(crate) fn is_strict(&self) -> bool {
        self.options.strict
    }

    pub(crate) fn error(&mut self, code: &'static str, path: impl Into<String>, message: impl Into<String>) {
        self.diagnostics.push(Diagnostic::error(code, path, message));
    }

    pub(crate) fn warning(&mut self, code: &'static str, path: impl Into<String>, message: impl Into<String>) {
        self.diagnostics.push(Diagnostic::warning(code, path, message));
    }

    pub(crate) fn has_error_at(&self, path: &str) -> bool {
        self.diagnostics
            .iter()
            .any(|d| d.is_error() && d.path == path)
    }

    fn note_wasm_excluded(&mut self, path: &str) {
        let message = "the `wasm` section is not supported (decision Q4: native C ABI only)";
        let already_reported = self
            .diagnostics
            .iter_mut()
            .find(|d| d.path == path)
            .map(|existing| {
                existing.message = message.to_string();
            })
            .is_some();
        if !already_reported {
            self.unknown_field(path);
        }
    }

    pub(crate) fn unknown_field(&mut self, path: &str) {
        if self.options.strict {
            self.error(codes::UNKNOWN_FIELD, path, "unknown field");
        } else {
            self.warning(
                codes::UNKNOWN_FIELD_WARNING,
                path,
                "unknown field (ignored in relaxed mode)",
            );
        }
    }

    pub(crate) fn check_unknown(&mut self, table: &Table, path: &str, known: &[&str]) {
        let unknown: Vec<String> = table
            .keys()
            .filter(|key| !known.contains(&key.as_str()))
            .cloned()
            .collect();
        for key in unknown {
            self.unknown_field(&join(path, &key));
        }
    }

    pub(crate) fn expect_table<'a>(&mut self, value: &'a Toml, path: &str) -> Option<&'a Table> {
        match value {
            Toml::Table(table) => Some(table),
            other => {
                self.error(
                    codes::FIELD_TYPE,
                    path,
                    format!("expected table, got {}", toml_type_name(other)),
                );
                None
            }
        }
    }

    pub(crate) fn expect_array<'a>(&mut self, value: &'a Toml, path: &str) -> Option<&'a Vec<Toml>> {
        match value {
            Toml::Array(array) => Some(array),
            other => {
                self.error(
                    codes::FIELD_TYPE,
                    path,
                    format!("expected array, got {}", toml_type_name(other)),
                );
                None
            }
        }
    }

    pub(crate) fn opt_string(&mut self, table: &Table, key: &str, path: &str) -> Option<String> {
        let value = table.get(key)?;
        let field = join(path, key);
        match value {
            Toml::String(s) => Some(s.clone()),
            other => {
                self.error(
                    codes::FIELD_TYPE,
                    field,
                    format!("expected string, got {}", toml_type_name(other)),
                );
                None
            }
        }
    }

    pub(crate) fn string_value(&mut self, value: &Toml, path: &str) -> Option<String> {
        match value {
            Toml::String(s) => Some(s.clone()),
            other => {
                self.error(
                    codes::FIELD_TYPE,
                    path,
                    format!("expected string, got {}", toml_type_name(other)),
                );
                None
            }
        }
    }

    pub(crate) fn string_array(&mut self, value: &Toml, path: &str) -> Vec<String> {
        let Some(array) = self.expect_array(value, path) else {
            return Vec::new();
        };
        let mut out = Vec::new();
        for (i, item) in array.iter().enumerate() {
            match item {
                Toml::String(s) => out.push(s.clone()),
                other => self.error(
                    codes::ARRAY_ELEMENT,
                    format!("{path}[{i}]"),
                    format!("expected string, got {}", toml_type_name(other)),
                ),
            }
        }
        out
    }

    pub(crate) fn opt_string_array(&mut self, table: &Table, key: &str, path: &str) -> Vec<String> {
        let Some(value) = table.get(key) else {
            return Vec::new();
        };
        let field = join(path, key);
        if value.is_array() {
            self.string_array(value, &field)
        } else {
            self.error(
                codes::FIELD_TYPE,
                field,
                format!("expected array of strings, got {}", toml_type_name(value)),
            );
            Vec::new()
        }
    }

    pub(crate) fn opt_int(&mut self, table: &Table, key: &str, path: &str) -> Option<i64> {
        let value = table.get(key)?;
        let field = join(path, key);
        match value {
            Toml::Integer(n) => Some(*n),
            other => {
                self.error(
                    codes::FIELD_TYPE,
                    field,
                    format!("expected integer, got {}", toml_type_name(other)),
                );
                None
            }
        }
    }

    pub(crate) fn opt_i32(&mut self, table: &Table, key: &str, path: &str) -> Option<i32> {
        let n = self.opt_int(table, key, path)?;
        match i32::try_from(n) {
            Ok(value) => Some(value),
            Err(_) => {
                self.error(
                    codes::FIELD_RANGE,
                    join(path, key),
                    format!("integer {n} is out of i32 range"),
                );
                None
            }
        }
    }

    pub(crate) fn opt_u32(&mut self, table: &Table, key: &str, path: &str) -> Option<u32> {
        let n = self.opt_int(table, key, path)?;
        match u32::try_from(n) {
            Ok(value) => Some(value),
            Err(_) => {
                self.error(
                    codes::FIELD_RANGE,
                    join(path, key),
                    format!("integer {n} is out of u32 range"),
                );
                None
            }
        }
    }

    pub(crate) fn opt_bool(&mut self, table: &Table, key: &str, path: &str) -> Option<bool> {
        let value = table.get(key)?;
        let field = join(path, key);
        match value {
            Toml::Boolean(b) => Some(*b),
            other => {
                self.error(
                    codes::FIELD_TYPE,
                    field,
                    format!("expected boolean, got {}", toml_type_name(other)),
                );
                None
            }
        }
    }

    pub(crate) fn opt_f64(&mut self, table: &Table, key: &str, path: &str) -> Option<f64> {
        let value = table.get(key)?;
        let field = join(path, key);
        match value {
            Toml::Float(f) => Some(*f),
            Toml::Integer(n) => Some(*n as f64),
            other => {
                self.error(
                    codes::FIELD_TYPE,
                    field,
                    format!("expected number, got {}", toml_type_name(other)),
                );
                None
            }
        }
    }

    pub(crate) fn req_string(
        &mut self,
        table: &Table,
        key: &str,
        path: &str,
        code: &'static str,
    ) -> Option<String> {
        match table.get(key) {
            None => {
                self.error(code, join(path, key), "missing required field");
                None
            }
            Some(value) => self.string_value(value, &join(path, key)),
        }
    }
}

pub(crate) fn join(path: &str, key: &str) -> String {
    if path.is_empty() {
        key.to_string()
    } else {
        format!("{path}.{key}")
    }
}

pub(crate) fn toml_type_name(value: &Toml) -> &'static str {
    match value {
        Toml::String(_) => "string",
        Toml::Integer(_) => "integer",
        Toml::Float(_) => "float",
        Toml::Boolean(_) => "boolean",
        Toml::Datetime(_) => "datetime",
        Toml::Array(_) => "array",
        Toml::Table(_) => "table",
    }
}

fn fallback_id() -> gwe_registry::AddonId {
    gwe_registry::AddonId::parse("invalid").expect("static fallback id is valid")
}

pub(crate) fn fallback_range() -> VersionRange {
    VersionRange::parse(">=0.0.0").expect("static fallback range is valid")
}

/// True when `s` is a valid setting/save id (`[a-z0-9_]{1,64}`).
pub(crate) fn simple_id_valid(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 64
        && s.bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
}

/// Report duplicate entries of a string list.
pub(crate) fn check_duplicates(
    v: &mut Validator,
    seen: &mut BTreeSet<String>,
    items: &[String],
    path: &str,
    code: &'static str,
) {
    for (i, item) in items.iter().enumerate() {
        if !seen.insert(item.clone()) {
            v.error(code, format!("{path}[{i}]"), format!("duplicate entry '{item}'"));
        }
    }
}

/// Fallback helper used by `parse_addon` when the id is invalid.
pub(crate) fn invalid_addon_id() -> gwe_registry::AddonId {
    fallback_id()
}
