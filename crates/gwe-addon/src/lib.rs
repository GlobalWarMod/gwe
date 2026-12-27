//! GWE addon package model, discovery, resolver, profile/lock, data patches
//! and the `import-xray` converter (plan 45, stages API-0 and API-1a).
//!
//! | module | contents |
//! |---|---|
//! | [`version`] | [`Version`] (semver `MAJOR.MINOR.PATCH[-pre][+build]`), [`VersionRange`] (`>=1.0 <2`, `^0.2`, ...) |
//! | [`manifest`] | data model of `addon.toml` schema 1 |
//! | [`parse`] | TOML parser + validator with structured [`Diagnostic`]s (`code`, `path`, `message`) |
//! | [`diagnostic`] | [`Diagnostic`], [`Severity`], [`ValidateOptions`], stable [`codes`] |
//! | [`schema`] | embedded JSON Schema artifact (`schema/addon.schema.json`) |
//! | [`profile`] | `profile.toml` (addon list, priority, trust, slots, conflicts, pack) |
//! | [`discovery`] | addon discovery from explicit dirs and profile |
//! | [`resolve`] | deterministic semver dependency resolver + load order (`rank`) |
//! | [`hash`] / [`sha256`] | deterministic `content_hash` (pure-Rust streaming SHA-256; the only supported `[integrity]` algorithm) |
//! | [`lock`] | deterministic `addon.lock` (`write_lock`/`verify_lock`) |
//! | [`patches`] | declarative `patches/*.patch.toml` → [`gwe_registry::PatchLayer`] |
//! | [`package`] | package layout validation (`validate_package`) |
//! | [`import`] | legacy X-Ray/gw-site addon → package converter (`import_xray`) |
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
//! ```
//! let outcome = gwe_addon::parse_manifest("schema = 1\n[addon]\nid = \"demo\"\nname = \"Demo\"\nversion = \"1.0.0\"\nkind = \"script\"\nengine = \">=1.0 <2\"\n");
//! assert!(outcome.is_valid());
//! assert_eq!(outcome.manifest.unwrap().addon.id.as_str(), "demo");
//! ```

#![forbid(unsafe_code)]
#![warn(missing_docs)]
mod import_meta;
mod resolve_order;
pub mod diagnostic;
pub mod discovery;
pub mod hash;
pub mod import;
pub mod lock;
pub mod manifest;
pub mod package;
pub mod parse;
pub mod patches;
pub mod profile;
pub mod resolve;
pub mod schema;
pub mod sha256;
pub mod target;
pub mod version;

pub use diagnostic::{codes, Diagnostic, Severity, ValidateOptions};
pub use discovery::{
    discover, CandidateSource, DiscoveredAddon, Discovery, DiscoveryOptions,
};
pub use gwe_registry::{AddonId, AddonIdError, ADDON_ID_MAX_LEN};
pub use hash::{
    collect_content_files, content_hash_dir, content_hash_files, hash_bytes, hash_bytes_hex,
    hash_file_hex, is_ignored_dir_name, is_ignored_file_name, manifest_semantic_hash, HashError,
};
pub use import::{
    import_xray, ImportError, ImportFileKind, ImportOptions, ImportReport, ImportedFile,
    LEGACY_MANIFEST, PACKAGE_MANIFEST,
};
pub use lock::{
    verify_lock, write_lock, Lock, LockDiff, LockEntry, LockError, LockTarget, LockVerification,
    LEGACY_LOCK_SCHEMA, LOCK_SCHEMA,
};
pub use manifest::{
    AddonInfo, Capabilities, Capability, CatalogSection, ConfigSection, ContentLayer,
    Dependencies, DependencySpec, IntegritySection, LuaContext, LuaSection, Manifest,
    PackSection, PluginSection, ProvidesSpec, SaveSection, SettingDef, SettingScope, SettingValue,
    Side, KNOWN_KINDS, SUPPORTED_SCHEMA,
};
pub use package::{
    find_case_duplicates, validate_package, validate_package_for_target, PackageValidation,
};
pub use parse::{parse_manifest, parse_manifest_with, parse_table, ParseOutcome};
pub use patches::{
    extend_patch_layer, load_addon_patches, parse_patch_file, parse_patches, toml_to_value,
    PatchCollection, PatchDef, PatchOutcome,
};
pub use profile::{
    parse_profile, Profile, ProfileAddon, ProfileOutcome, Trust,
};
pub use resolve::{
    resolve, resolve_for_target, AddonState, Admission, DependencyConflict, EdgeKind, GraphEdge,
    Resolution, ResolvedAddon,
};
pub use schema::{ADDON_SCHEMA_JSON, ADDON_SCHEMA_PATH};
pub use sha256::{sha256, sha256_hex, Sha256};
pub use target::{check_addon, native_variants, plugin_library_path, AddonCheck, Arch, Os, Target};
pub use version::{Comparator, ComparatorOp, Version, VersionError, VersionRange};
