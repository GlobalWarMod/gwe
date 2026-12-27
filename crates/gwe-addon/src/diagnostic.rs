//! Structured diagnostics of the `addon.toml` manifest validator (plan 45 §3.1).
//!
//! Every problem is reported as a [`Diagnostic`] with a stable code, the path
//! of the offending field (`addon.id`, `settings[0].type`, ...) and a
//! human-readable message. Errors make the manifest `failed`; warnings are
//! informational (unknown fields in relaxed mode, custom `kind`, unknown
//! capabilities, ...). In strict mode (`--addon-strict`) unknown fields become
//! errors.

use std::fmt;

/// Severity of a manifest diagnostic.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub enum Severity {
    /// The manifest is invalid and the addon must be marked `failed`.
    Error,
    /// Informational; the manifest is still accepted.
    Warning,
}

/// Stable diagnostic codes produced by the manifest validator.
pub mod codes {
    /// TOML syntax error.
    pub const TOML_SYNTAX: &str = "E_TOML_SYNTAX";
    /// `schema` is missing or has the wrong type.
    pub const SCHEMA_MISSING: &str = "E_SCHEMA_MISSING";
    /// `schema` is not 1 (unsupported schema version).
    pub const SCHEMA_VERSION: &str = "E_SCHEMA_VERSION";
    /// Unknown field in strict mode.
    pub const UNKNOWN_FIELD: &str = "E_UNKNOWN_FIELD";
    /// Unknown field in relaxed mode.
    pub const UNKNOWN_FIELD_WARNING: &str = "W_UNKNOWN_FIELD";
    /// `[addon]` table is missing or not a table.
    pub const ADDON_SECTION: &str = "E_ADDON_SECTION";
    /// `[addon] id` is invalid (`[a-z0-9_]{1,64}`).
    pub const ADDON_ID: &str = "E_ADDON_ID";
    /// `[addon] name` is missing or empty.
    pub const ADDON_NAME: &str = "E_ADDON_NAME";
    /// `[addon] version` is not a semver `MAJOR.MINOR.PATCH`.
    pub const ADDON_VERSION: &str = "E_ADDON_VERSION";
    /// `[addon] kind` is missing, not a string or empty.
    pub const ADDON_KIND: &str = "E_ADDON_KIND";
    /// `[addon] kind` is a custom value outside the known list.
    pub const KIND_CUSTOM: &str = "W_KIND_CUSTOM";
    /// `[addon] api_min` is missing while `[lua]` or `[plugin]` is present.
    pub const API_MIN_REQUIRED: &str = "E_API_MIN_REQUIRED";
    /// `[addon] engine` is missing or is not a valid semver range.
    pub const ADDON_ENGINE: &str = "E_ADDON_ENGINE";
    /// `[addon] sides` is not `shared|client|server`.
    pub const ADDON_SIDES: &str = "E_ADDON_SIDES";
    /// A field has the wrong TOML type.
    pub const FIELD_TYPE: &str = "E_FIELD_TYPE";
    /// An integer field is out of range.
    pub const FIELD_RANGE: &str = "E_FIELD_RANGE";
    /// An array field contains a non-string element.
    pub const ARRAY_ELEMENT: &str = "E_ARRAY_ELEMENT";
    /// A dependency string is invalid (`id[ range]`).
    pub const DEPENDENCY: &str = "E_DEPENDENCY";
    /// A `provides` string is invalid (`name[@tag]`).
    pub const PROVIDES: &str = "E_PROVIDES";
    /// A content layer path is invalid (absolute, `..`, empty).
    pub const CONTENT_PATH: &str = "E_CONTENT_PATH";
    /// `[lua] entry` / `[[lua.context]] entry` violates the `<id>_*` rule.
    pub const LUA_ENTRY: &str = "E_LUA_ENTRY";
    /// A Lua module name is invalid.
    pub const LUA_MODULE: &str = "E_LUA_MODULE";
    /// `[[lua.context]] side` must be `client` or `server`.
    pub const LUA_CONTEXT_SIDE: &str = "E_LUA_CONTEXT_SIDE";
    /// `[plugin] name` is missing or invalid.
    pub const PLUGIN_NAME: &str = "E_PLUGIN_NAME";
    /// `[plugin] abi` is not the supported ABI version.
    pub const PLUGIN_ABI: &str = "E_PLUGIN_ABI";
    /// `[plugin] entry` is not a C identifier.
    pub const PLUGIN_ENTRY: &str = "E_PLUGIN_ENTRY";
    /// A capability value is not a boolean.
    pub const CAPABILITY_TYPE: &str = "E_CAPABILITY_TYPE";
    /// Unknown capability name.
    pub const CAPABILITY_UNKNOWN: &str = "W_UNKNOWN_CAPABILITY";
    /// `native` capability declared without a `[plugin]` section.
    pub const NATIVE_WITHOUT_PLUGIN: &str = "W_NATIVE_WITHOUT_PLUGIN";
    /// A setting id is missing or invalid.
    pub const SETTING_ID: &str = "E_SETTING_ID";
    /// Duplicate setting id.
    pub const SETTING_DUPLICATE: &str = "E_SETTING_DUPLICATE";
    /// A setting type is missing or unknown.
    pub const SETTING_TYPE: &str = "E_SETTING_TYPE";
    /// A setting default does not match its type.
    pub const SETTING_DEFAULT: &str = "E_SETTING_DEFAULT";
    /// A setting min/max is invalid or `min > max`.
    pub const SETTING_RANGE: &str = "E_SETTING_RANGE";
    /// `enum` values of a setting are missing or invalid.
    pub const SETTING_ENUM: &str = "E_SETTING_ENUM";
    /// A setting scope is not `saved|session|profile`.
    pub const SETTING_SCOPE: &str = "E_SETTING_SCOPE";
    /// A save section name is invalid.
    pub const SAVE_SECTION: &str = "E_SAVE_SECTION";
    /// Duplicate save section name.
    pub const SAVE_SECTION_DUPLICATE: &str = "E_SAVE_SECTION_DUPLICATE";
    /// A locale tag is invalid.
    pub const LOCALE: &str = "E_LOCALE";
    /// `catalog.homepage` is not an `http(s)://` URL.
    pub const CATALOG_HOMEPAGE: &str = "E_CATALOG_HOMEPAGE";
    /// Unknown integrity algorithm.
    pub const INTEGRITY_ALGORITHM: &str = "W_INTEGRITY_ALGORITHM";
    /// `integrity.content_hash` is not valid hex of the expected length.
    pub const INTEGRITY_HASH: &str = "E_INTEGRITY_HASH";
    /// Profile TOML syntax error.
    pub const PROFILE_SYNTAX: &str = "E_PROFILE_SYNTAX";
    /// Unsupported profile schema version.
    pub const PROFILE_SCHEMA: &str = "E_PROFILE_SCHEMA";
    /// Invalid profile addon id.
    pub const PROFILE_ADDON_ID: &str = "E_PROFILE_ADDON_ID";
    /// Duplicate addon entry in a profile.
    pub const PROFILE_DUPLICATE: &str = "E_PROFILE_DUPLICATE";
    /// Invalid profile trust level.
    pub const PROFILE_TRUST: &str = "E_PROFILE_TRUST";
    /// Wrong TOML type of a profile field.
    pub const PROFILE_FIELD_TYPE: &str = "E_PROFILE_FIELD_TYPE";
    /// `addon.toml` is missing or unreadable in an addon directory.
    pub const MANIFEST_MISSING: &str = "E_MANIFEST_MISSING";
    /// Addon directory named by a profile does not exist.
    pub const ADDON_DIR_MISSING: &str = "E_ADDON_DIR_MISSING";
    /// Package directory is missing or not a directory.
    pub const PACKAGE_DIR: &str = "E_PACKAGE_DIR";
    /// Legacy `gamedata/` directory in a package root is not mounted.
    pub const LEGACY_LAYOUT: &str = "W_LEGACY_LAYOUT";
    /// `wasm/` directory is not supported (decision Q4).
    pub const WASM_EXCLUDED: &str = "W_WASM_EXCLUDED";
    /// Declared `[[content]]` layer directory does not exist.
    pub const CONTENT_MISSING: &str = "W_CONTENT_MISSING";
    /// `[lua] entry` module file is missing under `scripts/`.
    pub const LUA_ENTRY_MISSING: &str = "E_LUA_ENTRY_MISSING";
    /// `[lua] modules` module file is missing under `scripts/`.
    pub const LUA_MODULE_MISSING: &str = "E_LUA_MODULE_MISSING";
    /// `scripts/` exists but `[lua]` is not declared.
    pub const SCRIPTS_UNUSED: &str = "W_SCRIPTS_UNUSED";
    /// Required plugin library is missing under `native/`.
    pub const PLUGIN_LIBRARY_MISSING: &str = "E_PLUGIN_LIBRARY_MISSING";
    /// Optional plugin library is missing under `native/`.
    pub const PLUGIN_LIBRARY_OPTIONAL: &str = "W_PLUGIN_LIBRARY_OPTIONAL";
    /// Patch TOML syntax error.
    pub const PATCH_SYNTAX: &str = "E_PATCH_SYNTAX";
    /// Invalid patch `target`.
    pub const PATCH_TARGET: &str = "E_PATCH_TARGET";
    /// Missing or conflicting patch operation.
    pub const PATCH_OP: &str = "E_PATCH_OP";
    /// Wrong type of a patch field.
    pub const PATCH_FIELD_TYPE: &str = "E_PATCH_FIELD_TYPE";
    /// Unknown key in a patch entry (ignored).
    pub const PATCH_UNKNOWN_KEY: &str = "W_PATCH_UNKNOWN_KEY";
    /// Patch file unreadable or missing.
    pub const PATCH_FILE_MISSING: &str = "E_PATCH_FILE_MISSING";
    /// Files differing only by case inside one content layer.
    pub const CASE_DUPLICATE: &str = "W_CASE_DUPLICATE";
    /// `[integrity] content_hash` does not match the package content.
    pub const CONTENT_HASH_MISMATCH: &str = "E_CONTENT_HASH_MISMATCH";
    /// Package content cannot be hashed (unreadable file or directory).
    pub const CONTENT_HASH_IO: &str = "E_CONTENT_HASH_IO";
    /// Duplicate addon id during discovery (first one wins).
    pub const DUPLICATE_ID: &str = "W_DUPLICATE_ID";
    /// Required dependency is not installed.
    pub const RESOLVE_MISSING_DEPENDENCY: &str = "E_RESOLVE_MISSING_DEPENDENCY";
    /// Required dependency version does not satisfy the range.
    pub const RESOLVE_VERSION_MISMATCH: &str = "E_RESOLVE_VERSION_MISMATCH";
    /// Required dependency is disabled in the profile.
    pub const RESOLVE_DEPENDENCY_DISABLED: &str = "E_RESOLVE_DEPENDENCY_DISABLED";
    /// Required dependency failed earlier.
    pub const RESOLVE_DEPENDENCY_FAILED: &str = "E_RESOLVE_DEPENDENCY_FAILED";
    /// Dependency cycle.
    pub const RESOLVE_CYCLE: &str = "E_RESOLVE_CYCLE";
    /// Virtual package has multiple active providers.
    pub const RESOLVE_AMBIGUOUS_PROVIDER: &str = "E_RESOLVE_AMBIGUOUS_PROVIDER";
    /// Two active addons declare a conflict.
    pub const RESOLVE_CONFLICT: &str = "W_RESOLVE_CONFLICT";
    /// Optional dependency is not installed.
    pub const RESOLVE_OPTIONAL_MISSING: &str = "W_RESOLVE_OPTIONAL_MISSING";
    /// Optional dependency version does not satisfy the range.
    pub const RESOLVE_OPTIONAL_INCOMPATIBLE: &str = "W_RESOLVE_OPTIONAL_INCOMPATIBLE";
    /// `load_after`/`load_before` cycle broken deterministically.
    pub const RESOLVE_LOAD_CYCLE: &str = "W_RESOLVE_LOAD_CYCLE";
    /// Lock file TOML syntax error.
    pub const LOCK_SYNTAX: &str = "E_LOCK_SYNTAX";
    /// Unsupported lock schema version.
    pub const LOCK_SCHEMA: &str = "E_LOCK_SCHEMA";
    /// Invalid lock entry.
    pub const LOCK_INVALID: &str = "E_LOCK_INVALID";
    /// Legacy input file skipped or converted partially by `import-xray`.
    pub const IMPORT_SKIPPED: &str = "W_IMPORT_SKIPPED";
    /// Legacy feature not representable in the package format.
    pub const IMPORT_UNSUPPORTED: &str = "W_IMPORT_UNSUPPORTED";
    /// Legacy manifest field fallback applied by `import-xray`.
    pub const IMPORT_MANIFEST: &str = "W_IMPORT_MANIFEST";
    /// Profile entry id does not match the id declared by the package.
    pub const ADDON_ID_MISMATCH: &str = "E_ADDON_ID_MISMATCH";
    /// Package `[addon] engine` range does not accept the target engine.
    pub const TARGET_ENGINE_MISMATCH: &str = "E_TARGET_ENGINE_MISMATCH";
    /// Package `api_min` is newer than the target Addon API.
    pub const TARGET_API_UNSUPPORTED: &str = "E_TARGET_API_UNSUPPORTED";
    /// Package `[addon] sides` does not include the target side.
    pub const TARGET_SIDE_MISMATCH: &str = "E_TARGET_SIDE_MISMATCH";
    /// Required native plugin denied by the target trust policy.
    pub const PLUGIN_TRUST_DENIED: &str = "E_PLUGIN_TRUST_DENIED";
    /// Optional native plugin disabled by the target trust policy.
    pub const PLUGIN_TRUST_DISABLED: &str = "W_PLUGIN_TRUST_DISABLED";
    /// Virtual package provider exists, but none declares the requested tag.
    pub const RESOLVE_TAG_MISMATCH: &str = "E_RESOLVE_TAG_MISMATCH";
    /// Active profile pack is not installed or not active.
    pub const PROFILE_PACK_MISSING: &str = "W_PROFILE_PACK_MISSING";
}

/// One validator diagnostic.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Diagnostic {
    /// Error or warning.
    pub severity: Severity,
    /// Stable code (see [`codes`]).
    pub code: &'static str,
    /// Path of the offending field (`addon.id`, `settings[0].type`, `<root>`).
    pub path: String,
    /// Human-readable message.
    pub message: String,
}

impl Diagnostic {
    /// Build an error diagnostic.
    pub fn error(code: &'static str, path: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            severity: Severity::Error,
            code,
            path: path.into(),
            message: message.into(),
        }
    }

    /// Build a warning diagnostic.
    pub fn warning(code: &'static str, path: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            severity: Severity::Warning,
            code,
            path: path.into(),
            message: message.into(),
        }
    }

    /// True for errors.
    pub fn is_error(&self) -> bool {
        self.severity == Severity::Error
    }

    /// True for warnings.
    pub fn is_warning(&self) -> bool {
        self.severity == Severity::Warning
    }
}

impl fmt::Display for Diagnostic {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let level = match self.severity {
            Severity::Error => "error",
            Severity::Warning => "warning",
        };
        write!(f, "{level}[{}] at {}: {}", self.code, self.path, self.message)
    }
}

/// Validation options.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub struct ValidateOptions {
    /// Strict mode (`--addon-strict`): unknown fields and unknown
    /// capabilities are errors instead of warnings.
    pub strict: bool,
}

impl ValidateOptions {
    /// Relaxed defaults (unknown fields become warnings, plan 45 §3.1).
    pub fn relaxed() -> Self {
        Self { strict: false }
    }

    /// Strict mode.
    pub fn strict() -> Self {
        Self { strict: true }
    }
}
