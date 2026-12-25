//! GWE addon package model (plan 45 "Addon & Plugin API foundations", stage
//! API-0).
//!
//! This crate is the manifest part of `gwe-addon` only: the loader, VFS layer
//! mounting, dependency resolver, `AddonHost` and plugin/Lua hosts arrive in
//! API-1…API-4. API-0 provides:
//!
//! | module | contents |
//! |---|---|
//! | [`version`] | [`Version`] (semver `MAJOR.MINOR.PATCH[-pre][+build]`), [`VersionRange`] (`>=1.0 <2`, `^0.2`, ...) |
//! | [`manifest`] | data model of `addon.toml` schema 1: [`Manifest`], [`AddonInfo`], [`Dependencies`], [`ContentLayer`], [`LuaSection`], [`PluginSection`], [`SettingDef`], ... |
//! | [`parse`] | TOML parser + validator with structured [`Diagnostic`]s (`code`, `path`, `message`) |
//! | [`diagnostic`] | [`Diagnostic`], [`Severity`], [`ValidateOptions`], stable [`codes`] |
//! | [`schema`] | embedded JSON Schema artifact (`schema/addon.schema.json`) |
//!
//! # Manifest (`addon.toml`, schema 1)
//!
//! `schema = 1` is mandatory; a different schema is a clear error
//! (`E_SCHEMA_VERSION`). The package layout is (plan 45 §3.1, decision Q2):
//! `content/`, `patches/`, `scripts/`, `native/<os>/<arch>/`, `loc/`,
//! `docs/`. There is **no** `wasm/` directory and no `[wasm]` section: Wasm
//! is excluded by owner decision Q4 (§7.7). `trust` is never declared in the
//! manifest; it is assigned by the installer/profile (§9.1).
//!
//! Unknown fields are warnings in relaxed mode and errors in strict mode
//! (`--addon-strict`, [`ValidateOptions::strict`]). [`AddonId`] is validated
//! (`[a-z0-9_]{1,64}`) and shared with `gwe-registry` (re-exported here).
//!
//! # Example
//!
//! ```rust
//! let outcome = gwe_addon::parse_manifest("schema = 1\n[addon]\nid = \"demo\"\nname = \"Demo\"\nversion = \"1.0.0\"\nkind = \"script\"\nengine = \">=1.0 <2\"\n");
//! assert!(outcome.is_valid());
//! assert_eq!(outcome.manifest.unwrap().addon.id.as_str(), "demo");
//! ```

#![forbid(unsafe_code)]
#![warn(missing_docs)]

pub mod diagnostic;
pub mod manifest;
pub mod parse;
pub mod schema;
pub mod version;

pub use diagnostic::{codes, Diagnostic, Severity, ValidateOptions};
pub use gwe_registry::{AddonId, AddonIdError, ADDON_ID_MAX_LEN};
pub use manifest::{
    AddonInfo, Capabilities, Capability, CatalogSection, ConfigSection, ContentLayer,
    Dependencies, DependencySpec, IntegritySection, LuaContext, LuaSection, Manifest,
    PackSection, PluginSection, ProvidesSpec, SaveSection, SettingDef, SettingScope, SettingValue,
    Side, KNOWN_KINDS, SUPPORTED_SCHEMA,
};
pub use parse::{parse_manifest, parse_manifest_with, parse_table, ParseOutcome};
pub use schema::{ADDON_SCHEMA_JSON, ADDON_SCHEMA_PATH};
pub use version::{Comparator, ComparatorOp, Version, VersionError, VersionRange};
