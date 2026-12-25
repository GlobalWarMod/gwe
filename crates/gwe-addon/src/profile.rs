//! Addon profile (`profile.toml`) model and parser (plan 45 §3.3, D45-5).
//!
//! A profile lists installed addons in load order together with `enabled`,
//! `priority`/`order`, `path` (development folders) and `trust`, plus provider
//! slot choices (`[slots]`), player conflict rules (`[conflicts]`) and the
//! active pack (`pack = "<id>"`).
//!
//! ```toml
//! schema = 1
//! pack = "big_pack"
//!
//! [[addons]]
//! id = "content_a"
//! enabled = true
//! priority = 5
//! path = "../addons/content_a"   # optional; default is `<profile dir>/<id>`
//! trust = "local"
//!
//! [slots]
//! world = "content_a"
//!
//! [conflicts]
//! "pair:content_b" = "content_a"
//! ```
//!
//! List order is the discovery base: earlier entries load earlier (lower
//! `rank`), later entries have a higher `rank` and win files/registries (plan
//! 45 §3.3, Q3). `priority` (or its alias `order`) overrides the manifest
//! `[addon] priority` tie-breaker.

use std::collections::BTreeMap;
use std::fmt;
use std::fs;
use std::path::{Path, PathBuf};

use gwe_registry::AddonId;
use toml::{Table, Value as Toml};

use crate::diagnostic::{codes, Diagnostic};
use crate::manifest::SUPPORTED_SCHEMA;

/// Trust level assigned to an addon by the profile/installer (plan 45 §9.1).
/// Never read from `addon.toml`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Trust {
    /// Compiled into the engine.
    Builtin,
    /// Official GlobalWar addons shipped with the game/catalog.
    FirstParty,
    /// Signed by the catalog publisher (future ed25519).
    Signed,
    /// Installed from the addon catalog without a signature.
    Index,
    /// Developer folder (`--addon-dir`, `trust = local` profile).
    Local,
    /// Unverified third-party addon from an archive.
    Untrusted,
}

impl Trust {
    /// All trust levels in policy order.
    pub const ALL: &'static [Trust] = &[
        Trust::Builtin,
        Trust::FirstParty,
        Trust::Signed,
        Trust::Index,
        Trust::Local,
        Trust::Untrusted,
    ];

    /// Parse a trust level name.
    pub fn parse(s: &str) -> Option<Self> {
        Some(match s {
            "builtin" => Trust::Builtin,
            "first_party" => Trust::FirstParty,
            "signed" => Trust::Signed,
            "index" => Trust::Index,
            "local" => Trust::Local,
            "untrusted" => Trust::Untrusted,
            _ => return None,
        })
    }

    /// Profile name of the trust level.
    pub fn name(&self) -> &'static str {
        match self {
            Trust::Builtin => "builtin",
            Trust::FirstParty => "first_party",
            Trust::Signed => "signed",
            Trust::Index => "index",
            Trust::Local => "local",
            Trust::Untrusted => "untrusted",
        }
    }
}

impl Default for Trust {
    fn default() -> Self {
        Trust::Local
    }
}

impl fmt::Display for Trust {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.name())
    }
}

/// One `[[addons]]` entry of a profile.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProfileAddon {
    /// Addon id.
    pub id: AddonId,
    /// Whether the addon is enabled (`true` by default).
    pub enabled: bool,
    /// Priority override (`priority` or its alias `order`).
    pub priority: Option<i32>,
    /// Alias of `priority` kept for spec wording (`priority/order`).
    pub order: Option<i32>,
    /// Explicit development folder path (relative to the profile directory
    /// unless absolute). When absent the folder `<profile dir>/<id>` is used.
    pub path: Option<String>,
    /// Trust level (defaults to [`Trust::Local`]).
    pub trust: Option<Trust>,
}

/// Parsed `profile.toml`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Profile {
    /// Schema version (always [`SUPPORTED_SCHEMA`]).
    pub schema: u32,
    /// Addons in load-order list order.
    pub addons: Vec<ProfileAddon>,
    /// Provider slot choices (`[slots]`), sorted by slot name.
    pub slots: BTreeMap<String, String>,
    /// Player conflict rules (`[conflicts]`), sorted by key.
    pub conflicts: BTreeMap<String, String>,
    /// Active world pack.
    pub pack: Option<String>,
    /// Directory containing the profile file (for relative `path`s).
    pub base_dir: Option<PathBuf>,
}

impl Default for Profile {
    fn default() -> Self {
        Self {
            schema: SUPPORTED_SCHEMA,
            addons: Vec::new(),
            slots: BTreeMap::new(),
            conflicts: BTreeMap::new(),
            pack: None,
            base_dir: None,
        }
    }
}

/// Result of parsing a profile: the profile (only without errors) and all
/// diagnostics.
#[derive(Clone, Debug, Default)]
pub struct ProfileOutcome {
    /// Parsed profile, `None` when at least one error was reported.
    pub profile: Option<Profile>,
    /// Errors and warnings in source order.
    pub diagnostics: Vec<Diagnostic>,
}

impl ProfileOutcome {
    /// Iterate errors.
    pub fn errors(&self) -> impl Iterator<Item = &Diagnostic> {
        self.diagnostics.iter().filter(|d| d.is_error())
    }

    /// Iterate warnings.
    pub fn warnings(&self) -> impl Iterator<Item = &Diagnostic> {
        self.diagnostics.iter().filter(|d| d.is_warning())
    }

    /// True when at least one error was reported.
    pub fn has_errors(&self) -> bool {
        self.diagnostics.iter().any(Diagnostic::is_error)
    }

    /// True when the profile parsed without errors.
    pub fn is_valid(&self) -> bool {
        self.profile.is_some()
    }
}

impl Profile {
    /// Parse a profile from TOML text.
    pub fn parse_str(src: &str) -> Result<Profile, Vec<Diagnostic>> {
        let outcome = parse_profile(src);
        match outcome.profile {
            Some(profile) => Ok(profile),
            None => Err(outcome.diagnostics),
        }
    }

    /// Load a profile file; `base_dir` is set to the file's parent directory.
    pub fn load(path: &Path) -> Result<ProfileOutcome, std::io::Error> {
        let src = fs::read_to_string(path)?;
        let mut outcome = parse_profile(&src);
        if let Some(profile) = outcome.profile.as_mut() {
            profile.base_dir = path.parent().map(Path::to_path_buf);
        }
        Ok(outcome)
    }

    /// Effective priority of a profile entry (profile override or manifest).
    pub fn effective_priority(&self, entry: &ProfileAddon, manifest_priority: i32) -> i32 {
        entry
            .priority
            .or(entry.order)
            .unwrap_or(manifest_priority)
    }

    /// Resolve the addon directory of a profile entry.
    pub fn resolve_addon_dir(&self, entry: &ProfileAddon) -> PathBuf {
        let base = self.base_dir.clone().unwrap_or_default();
        match &entry.path {
            Some(path) => {
                let p = PathBuf::from(path);
                if p.is_absolute() {
                    p
                } else {
                    base.join(p)
                }
            }
            None => base.join(entry.id.as_str()),
        }
    }

    /// Render the profile as deterministic TOML.
    pub fn to_toml_string(&self) -> String {
        let mut out = String::new();
        out.push_str(&format!("schema = {}\n", self.schema));
        if let Some(pack) = &self.pack {
            out.push_str(&format!("pack = {}\n", quote(pack)));
        }
        for entry in &self.addons {
            out.push_str("\n[[addons]]\n");
            out.push_str(&format!("id = {}\n", quote(entry.id.as_str())));
            out.push_str(&format!("enabled = {}\n", entry.enabled));
            if let Some(priority) = entry.priority {
                out.push_str(&format!("priority = {priority}\n"));
            }
            if let Some(order) = entry.order {
                out.push_str(&format!("order = {order}\n"));
            }
            if let Some(path) = &entry.path {
                out.push_str(&format!("path = {}\n", quote(path)));
            }
            if let Some(trust) = entry.trust {
                out.push_str(&format!("trust = {}\n", quote(trust.name())));
            }
        }
        if !self.slots.is_empty() {
            out.push_str("\n[slots]\n");
            for (slot, provider) in &self.slots {
                out.push_str(&format!("{} = {}\n", quote_key(slot), quote(provider)));
            }
        }
        if !self.conflicts.is_empty() {
            out.push_str("\n[conflicts]\n");
            for (rule, winner) in &self.conflicts {
                out.push_str(&format!("{} = {}\n", quote_key(rule), quote(winner)));
            }
        }
        out
    }
}

/// Parse `profile.toml` text into a [`ProfileOutcome`].
pub fn parse_profile(src: &str) -> ProfileOutcome {
    let mut diags: Vec<Diagnostic> = Vec::new();
    let table: Table = match toml::from_str(src) {
        Ok(table) => table,
        Err(err) => {
            diags.push(Diagnostic::error(
                codes::PROFILE_SYNTAX,
                "<root>",
                format!("TOML syntax error: {err}"),
            ));
            return ProfileOutcome {
                profile: None,
                diagnostics: diags,
            };
        }
    };
    let schema = match table.get("schema") {
        Some(Toml::Integer(n)) if *n == i64::from(SUPPORTED_SCHEMA) => SUPPORTED_SCHEMA,
        Some(Toml::Integer(n)) => {
            diags.push(Diagnostic::error(
                codes::PROFILE_SCHEMA,
                "schema",
                format!("unsupported profile schema {n}; this build supports schema {SUPPORTED_SCHEMA}"),
            ));
            return ProfileOutcome {
                profile: None,
                diagnostics: diags,
            };
        }
        Some(other) => {
            diags.push(Diagnostic::error(
                codes::PROFILE_SCHEMA,
                "schema",
                format!("`schema` must be an integer, got {}", toml_type(other)),
            ));
            return ProfileOutcome {
                profile: None,
                diagnostics: diags,
            };
        }
        None => {
            diags.push(Diagnostic::error(
                codes::PROFILE_SCHEMA,
                "schema",
                "missing required field `schema` (expected 1)",
            ));
            return ProfileOutcome {
                profile: None,
                diagnostics: diags,
            };
        }
    };
    for key in table.keys() {
        if !matches!(key.as_str(), "schema" | "pack" | "addons" | "slots" | "conflicts") {
            diags.push(Diagnostic::warning(
                codes::UNKNOWN_FIELD_WARNING,
                key.clone(),
                "unknown profile field (ignored)",
            ));
        }
    }
    let pack = match table.get("pack") {
        None => None,
        Some(Toml::String(s)) => Some(s.clone()),
        Some(other) => {
            diags.push(Diagnostic::error(
                codes::PROFILE_FIELD_TYPE,
                "pack",
                format!("`pack` must be a string, got {}", toml_type(other)),
            ));
            None
        }
    };
    let addons = parse_addons(&table, &mut diags);
    let slots = parse_string_map(&table, "slots", &mut diags);
    let conflicts = parse_string_map(&table, "conflicts", &mut diags);
    let has_errors = diags.iter().any(Diagnostic::is_error);
    ProfileOutcome {
        profile: if has_errors {
            None
        } else {
            Some(Profile {
                schema,
                addons,
                slots,
                conflicts,
                pack,
                base_dir: None,
            })
        },
        diagnostics: diags,
    }
}

fn parse_addons(table: &Table, diags: &mut Vec<Diagnostic>) -> Vec<ProfileAddon> {
    let mut out = Vec::new();
    let Some(value) = table.get("addons") else {
        return out;
    };
    let Toml::Array(array) = value else {
        diags.push(Diagnostic::error(
            codes::PROFILE_FIELD_TYPE,
            "addons",
            format!("`addons` must be an array of tables, got {}", toml_type(value)),
        ));
        return out;
    };
    let mut seen = std::collections::BTreeSet::new();
    for (i, item) in array.iter().enumerate() {
        let path_base = format!("addons[{i}]");
        let Toml::Table(entry) = item else {
            diags.push(Diagnostic::error(
                codes::PROFILE_FIELD_TYPE,
                path_base,
                format!("expected table, got {}", toml_type(item)),
            ));
            continue;
        };
        for key in entry.keys() {
            if !matches!(
                key.as_str(),
                "id" | "enabled" | "priority" | "order" | "path" | "trust"
            ) {
                diags.push(Diagnostic::warning(
                    codes::UNKNOWN_FIELD_WARNING,
                    format!("{path_base}.{key}"),
                    "unknown profile addon field (ignored)",
                ));
            }
        }
        let id = match entry.get("id") {
            Some(Toml::String(s)) => match AddonId::parse(s) {
                Ok(id) => id,
                Err(err) => {
                    diags.push(Diagnostic::error(
                        codes::PROFILE_ADDON_ID,
                        format!("{path_base}.id"),
                        format!("invalid addon id '{s}': {err}"),
                    ));
                    continue;
                }
            },
            Some(other) => {
                diags.push(Diagnostic::error(
                    codes::PROFILE_ADDON_ID,
                    format!("{path_base}.id"),
                    format!("`id` must be a string, got {}", toml_type(other)),
                ));
                continue;
            }
            None => {
                diags.push(Diagnostic::error(
                    codes::PROFILE_ADDON_ID,
                    format!("{path_base}.id"),
                    "missing required field `id`",
                ));
                continue;
            }
        };
        if !seen.insert(id.clone()) {
            diags.push(Diagnostic::error(
                codes::PROFILE_DUPLICATE,
                format!("{path_base}.id"),
                format!("duplicate addon id '{}' in profile", id.as_str()),
            ));
            continue;
        }
        let enabled = match entry.get("enabled") {
            None => true,
            Some(Toml::Boolean(b)) => *b,
            Some(other) => {
                diags.push(Diagnostic::error(
                    codes::PROFILE_FIELD_TYPE,
                    format!("{path_base}.enabled"),
                    format!("`enabled` must be a boolean, got {}", toml_type(other)),
                ));
                true
            }
        };
        let priority = int_field(entry, "priority", &path_base, diags);
        let order = int_field(entry, "order", &path_base, diags);
        let path = match entry.get("path") {
            None => None,
            Some(Toml::String(s)) if !s.is_empty() => Some(s.clone()),
            Some(Toml::String(_)) => {
                diags.push(Diagnostic::error(
                    codes::PROFILE_FIELD_TYPE,
                    format!("{path_base}.path"),
                    "`path` must not be empty",
                ));
                None
            }
            Some(other) => {
                diags.push(Diagnostic::error(
                    codes::PROFILE_FIELD_TYPE,
                    format!("{path_base}.path"),
                    format!("`path` must be a string, got {}", toml_type(other)),
                ));
                None
            }
        };
        let trust = match entry.get("trust") {
            None => None,
            Some(Toml::String(s)) => match Trust::parse(s) {
                Some(trust) => Some(trust),
                None => {
                    diags.push(Diagnostic::error(
                        codes::PROFILE_TRUST,
                        format!("{path_base}.trust"),
                        format!("invalid trust '{s}': expected builtin, first_party, signed, index, local or untrusted"),
                    ));
                    None
                }
            },
            Some(other) => {
                diags.push(Diagnostic::error(
                    codes::PROFILE_FIELD_TYPE,
                    format!("{path_base}.trust"),
                    format!("`trust` must be a string, got {}", toml_type(other)),
                ));
                None
            }
        };
        out.push(ProfileAddon {
            id,
            enabled,
            priority,
            order,
            path,
            trust,
        });
    }
    out
}

fn int_field(entry: &Table, key: &str, base: &str, diags: &mut Vec<Diagnostic>) -> Option<i32> {
    let value = entry.get(key)?;
    match value {
        Toml::Integer(n) => match i32::try_from(*n) {
            Ok(v) => Some(v),
            Err(_) => {
                diags.push(Diagnostic::error(
                    codes::PROFILE_FIELD_TYPE,
                    format!("{base}.{key}"),
                    format!("integer {n} is out of i32 range"),
                ));
                None
            }
        },
        other => {
            diags.push(Diagnostic::error(
                codes::PROFILE_FIELD_TYPE,
                format!("{base}.{key}"),
                format!("`{key}` must be an integer, got {}", toml_type(other)),
            ));
            None
        }
    }
}

fn parse_string_map(table: &Table, key: &str, diags: &mut Vec<Diagnostic>) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    let Some(value) = table.get(key) else {
        return out;
    };
    let Toml::Table(map) = value else {
        diags.push(Diagnostic::error(
            codes::PROFILE_FIELD_TYPE,
            key,
            format!("`{key}` must be a table of strings, got {}", toml_type(value)),
        ));
        return out;
    };
    for (k, v) in map {
        match v {
            Toml::String(s) => {
                out.insert(k.clone(), s.clone());
            }
            other => diags.push(Diagnostic::error(
                codes::PROFILE_FIELD_TYPE,
                format!("{key}.{k}"),
                format!("expected string, got {}", toml_type(other)),
            )),
        }
    }
    out
}

fn toml_type(value: &Toml) -> &'static str {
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

/// TOML basic-string quoting (deterministic).
pub fn quote(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for ch in s.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

/// Quote a TOML key when it contains characters outside `[A-Za-z0-9_-]`.
pub fn quote_key(key: &str) -> String {
    let bare = !key.is_empty()
        && key
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-');
    if bare {
        key.to_string()
    } else {
        quote(key)
    }
}
