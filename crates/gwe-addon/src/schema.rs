//! JSON Schema artifact of the `addon.toml` manifest (plan 45 §3.1, §11.2).
//!
//! The canonical file lives at `crates/gwe-addon/schema/addon.schema.json`
//! ([`ADDON_SCHEMA_PATH`]) and is embedded into the crate as
//! [`ADDON_SCHEMA_JSON`] for tools, IDE validation and documentation.

/// Repository-relative path of the JSON Schema artifact.
pub const ADDON_SCHEMA_PATH: &str = "crates/gwe-addon/schema/addon.schema.json";

/// Contents of the `addon.toml` JSON Schema (draft 2020-12, schema 1).
pub const ADDON_SCHEMA_JSON: &str = include_str!("../schema/addon.schema.json");
