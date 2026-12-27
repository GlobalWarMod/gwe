//! Data model of `addon.toml` schema 1 (plan 45 §3.1, §4.11, Appendix A).
//!
//! The model covers every manifest section of the API-0 schema:
//! `[addon]`, `[dependencies]`, `[[content]]`, `[lua]` (`[[lua.context]]`),
//! `[plugin]`, `[capabilities]`, `[[settings]]`, `[save]`, `[config]`,
//! `[locales]`, `[catalog]`, `[integrity]`, `[pack]`.
//!
//! There is no `[wasm]` section and no `wasm/` package directory: Wasm is
//! excluded by owner decision Q4 (plan 45 §7.7). `trust` is never read from the
//! manifest (§9.1); it is assigned by the installer/profile.

use std::collections::BTreeSet;
use std::fmt;

use gwe_registry::AddonId;

use crate::version::{Version, VersionRange};

/// Schema version supported by this build (`schema = 1`).
pub const SUPPORTED_SCHEMA: u32 = 1;

/// Known `[addon] kind` values. Any other non-empty string is accepted as a
/// custom kind with a warning (plan 45 §3.1).
pub const KNOWN_KINDS: &[&str] = &[
    "content",
    "graphics",
    "audio",
    "script",
    "ui",
    "localization",
    "library",
    "location",
    "total_conversion",
    "custom",
];

/// Where the addon is loaded (plan 45 §3.1, §5.6).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Side {
    /// Loaded on both client and server (default).
    Shared,
    /// Loaded on the client / single-player only.
    Client,
    /// Loaded on the host / dedicated server only.
    Server,
}

impl Side {
    /// Parse `shared|client|server`.
    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "shared" => Some(Side::Shared),
            "client" => Some(Side::Client),
            "server" => Some(Side::Server),
            _ => None,
        }
    }

    /// Name of the side.
    pub fn name(&self) -> &'static str {
        match self {
            Side::Shared => "shared",
            Side::Client => "client",
            Side::Server => "server",
        }
    }
}

impl Default for Side {
    fn default() -> Self {
        Side::Shared
    }
}

impl fmt::Display for Side {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.name())
    }
}

/// Capabilities an addon may declare in `[capabilities]` (plan 45 §9.1/§9.2).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Capability {
    /// Write under `$addon_data$/<id>`.
    FsWrite,
    /// Read other addons' layers / `$profile$`.
    FsOutside,
    /// Network access beyond passive status reads.
    Net,
    /// Spawn OS processes.
    Process,
    /// LuaJIT FFI / `os.execute`.
    Ffi,
    /// Capture input.
    Input,
    /// Own windows/screens via `gwe.ui`.
    Ui,
    /// Register console commands and cvars.
    Console,
    /// Own save sections.
    Save,
    /// Background tasks/threads.
    Threads,
    /// Native plugin (`[plugin]`).
    Native,
    /// Render passes/post-effects/shaders.
    Render,
    /// SDK tools/editors.
    Tools,
}

impl Capability {
    /// All declared capability names in schema order.
    pub const ALL: &'static [Capability] = &[
        Capability::FsWrite,
        Capability::FsOutside,
        Capability::Net,
        Capability::Process,
        Capability::Ffi,
        Capability::Input,
        Capability::Ui,
        Capability::Console,
        Capability::Save,
        Capability::Threads,
        Capability::Native,
        Capability::Render,
        Capability::Tools,
    ];

    /// Parse a capability name from `[capabilities]`.
    pub fn parse(s: &str) -> Option<Self> {
        Some(match s {
            "fs_write" => Capability::FsWrite,
            "fs_outside" => Capability::FsOutside,
            "net" => Capability::Net,
            "process" => Capability::Process,
            "ffi" => Capability::Ffi,
            "input" => Capability::Input,
            "ui" => Capability::Ui,
            "console" => Capability::Console,
            "save" => Capability::Save,
            "threads" => Capability::Threads,
            "native" => Capability::Native,
            "render" => Capability::Render,
            "tools" => Capability::Tools,
            _ => return None,
        })
    }

    /// Manifest name of the capability.
    pub fn name(&self) -> &'static str {
        match self {
            Capability::FsWrite => "fs_write",
            Capability::FsOutside => "fs_outside",
            Capability::Net => "net",
            Capability::Process => "process",
            Capability::Ffi => "ffi",
            Capability::Input => "input",
            Capability::Ui => "ui",
            Capability::Console => "console",
            Capability::Save => "save",
            Capability::Threads => "threads",
            Capability::Native => "native",
            Capability::Render => "render",
            Capability::Tools => "tools",
        }
    }
}

impl fmt::Display for Capability {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.name())
    }
}

/// Declared capabilities of an addon (the actual grant is decided by the
/// profile/trust policy, plan 45 §9.1).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Capabilities {
    declared: BTreeSet<Capability>,
}

impl Capabilities {
    /// Empty set.
    pub fn new() -> Self {
        Self::default()
    }

    /// Declare a capability (`true` in `[capabilities]`).
    pub fn insert(&mut self, capability: Capability) {
        self.declared.insert(capability);
    }

    /// True when the capability is declared.
    pub fn contains(&self, capability: Capability) -> bool {
        self.declared.contains(&capability)
    }

    /// Declared capabilities in schema order.
    pub fn iter(&self) -> impl Iterator<Item = Capability> + '_ {
        self.declared.iter().copied()
    }

    /// Number of declared capabilities.
    pub fn len(&self) -> usize {
        self.declared.len()
    }

    /// True when nothing is declared.
    pub fn is_empty(&self) -> bool {
        self.declared.is_empty()
    }
}

/// `[addon]` section.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AddonInfo {
    /// Unique addon id (`[a-z0-9_]{1,64}`).
    pub id: AddonId,
    /// Display name or localization id.
    pub name: String,
    /// Addon version.
    pub version: Version,
    /// Addon kind (one of [`KNOWN_KINDS`] or a custom string).
    pub kind: String,
    /// Optional description or localization id.
    pub description: Option<String>,
    /// Authors.
    pub authors: Vec<String>,
    /// SPDX license identifier or name.
    pub license: Option<String>,
    /// Minimum Addon API version (required when `[lua]` or `[plugin]` is
    /// present).
    pub api_min: Option<Version>,
    /// Compatible engine range (e.g. `>=1.0 <2`).
    pub engine: VersionRange,
    /// Where the addon is loaded.
    pub sides: Side,
    /// Load priority tie-breaker (`i32`, default 0).
    pub priority: i32,
    /// Data format version for saves (`u32`, default 1).
    pub save_compat: u32,
    /// `true` when `[addon] pack = true` (or the `[pack]` table is present).
    pub pack: bool,
}

/// `[pack]` metadata (world/location pack marker).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PackSection {
    /// Pack name (display/localization id).
    pub name: Option<String>,
    /// Pack description.
    pub description: Option<String>,
    /// Preview image path (e.g. `ui/demo_addon_preview`).
    pub preview: Option<String>,
}

/// One dependency/conflict requirement `id[@tag][ range]`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DependencySpec {
    /// Referenced addon id or virtual package name.
    pub id: String,
    /// Optional capability tag after `@` (matched against `provides` tags).
    pub tag: Option<String>,
    /// Optional version range.
    pub range: Option<VersionRange>,
    /// Original string from the manifest.
    pub raw: String,
}

/// One `provides` entry `name[@tag]`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProvidesSpec {
    /// Provided package/capability name (e.g. `demo.api`).
    pub name: String,
    /// Optional tag after `@` (e.g. `1`).
    pub tag: Option<String>,
    /// Original string from the manifest.
    pub raw: String,
}

/// `[dependencies]` section.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Dependencies {
    /// Hard dependencies: missing/incompatible => `failed`.
    pub required: Vec<DependencySpec>,
    /// Soft dependencies: used if installed.
    pub optional: Vec<DependencySpec>,
    /// Incompatible addons.
    pub conflicts: Vec<DependencySpec>,
    /// Soft ordering: load after these addons.
    pub load_after: Vec<AddonId>,
    /// Soft ordering: load before these addons.
    pub load_before: Vec<AddonId>,
    /// Virtual packages/capabilities provided by this addon.
    pub provides: Vec<ProvidesSpec>,
}

/// One `[[content]]` layer.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ContentLayer {
    /// Relative directory of the layer (default `content`).
    pub path: String,
    /// Order inside one addon (default 0).
    pub priority: i32,
    /// Private file masks (hidden from the global VFS, visible via the
    /// addon's own layer/alias).
    pub private: Vec<String>,
    /// Masks excluded from the layer.
    pub exclude: Vec<String>,
}

impl Default for ContentLayer {
    fn default() -> Self {
        Self {
            path: "content".to_string(),
            priority: 0,
            private: Vec::new(),
            exclude: Vec::new(),
        }
    }
}

/// One `[[lua.context]]` entry point for a specific side.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LuaContext {
    /// Side of the context (`client` or `server`).
    pub side: Side,
    /// Module name of the entry point.
    pub entry: String,
}

/// `[lua]` section.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct LuaSection {
    /// Entry module (default `<id>_main` by convention).
    pub entry: Option<String>,
    /// Extra modules loaded after the entry.
    pub modules: Vec<String>,
    /// Per-side entry points (`[[lua.context]]`).
    pub contexts: Vec<LuaContext>,
}

/// `[plugin]` section (native plugin metadata; loading is API-4).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PluginSection {
    /// Library name without extension in `native/<os>/<arch>/`.
    pub name: String,
    /// ABI version (must be 1).
    pub abi: u32,
    /// Minimum Plugin API version (defaults to `[addon] api_min`).
    pub api_min: Option<Version>,
    /// `true`: a missing/failed plugin marks the addon `failed`.
    pub required: bool,
    /// Exported entry symbol (default `gwe_plugin_init`).
    pub entry: String,
}

impl PluginSection {
    /// Default exported entry symbol.
    pub const DEFAULT_ENTRY: &'static str = "gwe_plugin_init";
    /// Supported plugin ABI version.
    pub const SUPPORTED_ABI: u32 = 1;
}

/// Scope of a setting value (`[settings] scope`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum SettingScope {
    /// Saved in the profile/config.
    Saved,
    /// Lives for the session only.
    Session,
    /// Saved per profile.
    Profile,
}

impl SettingScope {
    /// Parse `saved|session|profile`.
    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "saved" => Some(SettingScope::Saved),
            "session" => Some(SettingScope::Session),
            "profile" => Some(SettingScope::Profile),
            _ => None,
        }
    }

    /// Name of the scope.
    pub fn name(&self) -> &'static str {
        match self {
            SettingScope::Saved => "saved",
            SettingScope::Session => "session",
            SettingScope::Profile => "profile",
        }
    }
}

impl Default for SettingScope {
    fn default() -> Self {
        SettingScope::Saved
    }
}

/// Typed default value of a setting.
#[derive(Clone, Debug, PartialEq)]
pub enum SettingValue {
    /// Boolean value.
    Bool(bool),
    /// Integer value.
    Int(i64),
    /// Float value.
    Float(f64),
    /// String value.
    Str(String),
}

impl SettingValue {
    /// Type name (`bool`, `int`, `float`, `string`).
    pub fn type_name(&self) -> &'static str {
        match self {
            SettingValue::Bool(_) => "bool",
            SettingValue::Int(_) => "int",
            SettingValue::Float(_) => "float",
            SettingValue::Str(_) => "string",
        }
    }
}

/// One `[[settings]]` entry (an option in the options window, plan 45 §4.11).
#[derive(Clone, Debug, PartialEq)]
pub struct SettingDef {
    /// Option id (`[a-z0-9_]{1,64}`), unique within the manifest.
    pub id: String,
    /// Option type: `bool|int|float|string|enum`.
    pub kind: String,
    /// Default value (matches `kind`).
    pub default: Option<SettingValue>,
    /// Minimum for numeric options.
    pub min: Option<f64>,
    /// Maximum for numeric options.
    pub max: Option<f64>,
    /// Allowed values for `enum` options.
    pub enum_values: Vec<String>,
    /// Label or localization id.
    pub label: Option<String>,
    /// Description or localization id.
    pub description: Option<String>,
    /// Options-window tab.
    pub tab: Option<String>,
    /// Order inside the tab.
    pub order: i32,
    /// Value persistence scope.
    pub scope: SettingScope,
    /// Other setting ids this option depends on.
    pub requires: Vec<String>,
}

/// `[save]` section.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SaveSection {
    /// Save section names (final names are `addon.<id>.<name>`).
    pub sections: Vec<String>,
}

/// `[config]` section.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ConfigSection {
    /// Config patch files declared by the addon.
    pub patches: Vec<String>,
    /// Config schema files declared by the addon.
    pub schema: Vec<String>,
}

/// `[catalog]` metadata for the addon catalog (plan 45 §10.4).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CatalogSection {
    /// Catalog tags.
    pub tags: Vec<String>,
    /// Homepage URL (`http(s)://`).
    pub homepage: Option<String>,
    /// Preview image path.
    pub preview: Option<String>,
    /// Changelog text or path.
    pub changelog: Option<String>,
    /// Release date string.
    pub released: Option<String>,
    /// Target game releases (strings).
    pub game: Vec<String>,
}

/// `[integrity]` section (content hash + signature placeholder, Q11).
///
/// Only `sha256` is implemented by this build (see [`crate::sha256`]);
/// `blake3` and any other value are diagnosed as unsupported
/// (`W_INTEGRITY_ALGORITHM`) and their `content_hash` is not verified.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct IntegritySection {
    /// Hash algorithm (`sha256` supported; `blake3` reserved, unsupported).
    pub algorithm: String,
    /// Content hash (empty until `gwe-addon pack` fills it).
    pub content_hash: String,
    /// Optional signature (future ed25519, Q11).
    pub signature: Option<String>,
    /// Optional signer id (future).
    pub signed_by: Option<String>,
}

impl Default for IntegritySection {
    fn default() -> Self {
        Self {
            algorithm: "sha256".to_string(),
            content_hash: String::new(),
            signature: None,
            signed_by: None,
        }
    }
}

/// Validated `addon.toml` manifest (schema 1).
#[derive(Clone, Debug, PartialEq)]
pub struct Manifest {
    /// Schema version (always [`SUPPORTED_SCHEMA`]).
    pub schema: u32,
    /// `[addon]` section.
    pub addon: AddonInfo,
    /// `[dependencies]` section.
    pub dependencies: Dependencies,
    /// `[[content]]` layers (empty = the loader defaults to `content/`).
    pub content: Vec<ContentLayer>,
    /// `[lua]` section.
    pub lua: Option<LuaSection>,
    /// `[plugin]` section.
    pub plugin: Option<PluginSection>,
    /// Declared capabilities.
    pub capabilities: Capabilities,
    /// `[[settings]]` entries.
    pub settings: Vec<SettingDef>,
    /// `[save]` section.
    pub save: SaveSection,
    /// `[config]` section.
    pub config: Option<ConfigSection>,
    /// Supported languages (`[locales] languages` or top-level `locales`).
    pub locales: Vec<String>,
    /// `[catalog]` section.
    pub catalog: Option<CatalogSection>,
    /// `[integrity]` section.
    pub integrity: Option<IntegritySection>,
    /// `[pack]` metadata.
    pub pack: Option<PackSection>,
}
