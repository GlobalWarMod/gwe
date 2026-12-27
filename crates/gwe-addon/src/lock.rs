//! Deterministic `addon.lock` (plan 45 §3.3, D45-5; plan 82 §3 A4).
//!
//! Schema 2 records the active addons with version, load rank, package
//! `content_hash` (bytes of the package without the manifest), canonical
//! `manifest_hash` (semantic manifest parameters such as entry, side,
//! priority, dependencies), selected target/slots/pack/enabled components and
//! the local native library variant fingerprint. Legacy schema 1 files remain
//! readable for diagnostics but never verify as a complete match: the
//! verification reports that the lock must be recreated.
//!
//! ```toml
//! schema = 2
//!
//! [[addon]]
//! id = "content_a"
//! version = "1.0.0"
//! rank = 0
//! side = "shared"
//! content_hash = "…64 lowercase hex…"
//! manifest_hash = "…64 lowercase hex…"
//! ```
//!
//! Entries are ordered by `rank` (which is already unique and deterministic:
//! active addons `0..N-1` in load order). The file has LF line endings and
//! stable key order, so `write_lock` produces byte-identical output for the
//! same input tree.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::fs;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use gwe_registry::AddonId;
use toml::{Table, Value as Toml};

use crate::diagnostic::codes;
use crate::hash::{content_hash_dir, hash_file_hex, manifest_semantic_hash, HashError};
use crate::manifest::Side;
use crate::profile::quote;
use crate::resolve::Resolution;
use crate::version::Version;

static TEMP_SEQ: AtomicU64 = AtomicU64::new(0);

/// Schema version written by this build (`schema = 2`, plan 82 §3 A4).
pub const LOCK_SCHEMA: u32 = 2;
/// Legacy schema still readable for diagnostics only.
pub const LEGACY_LOCK_SCHEMA: u32 = 1;

/// Target environment recorded in a schema 2 lock.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LockTarget {
    /// Engine version used for target validation.
    pub engine: String,
    /// Addon API version used for target validation.
    pub api: String,
    /// Target side (`client`/`server`).
    pub side: String,
    /// Target OS (`windows`/`linux`/`macos`).
    pub os: String,
    /// Target architecture (`x64`/`arm64`/`x86`).
    pub arch: String,
    /// Trust profile of the resolved addons.
    pub trust: String,
}

/// One active addon recorded in the lock file.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LockEntry {
    /// Addon id.
    pub id: AddonId,
    /// Resolved addon version.
    pub version: Version,
    /// Load rank (`0..N-1`, greater = higher priority).
    pub rank: u16,
    /// Deterministic content hash of the addon package (manifest excluded).
    pub content_hash: String,
    /// Canonical semantic manifest hash (schema 2; empty for legacy schema 1).
    pub manifest_hash: String,
    /// Declared addon side (schema 2).
    pub side: Option<Side>,
    /// Effective Lua entry module for the target side (schema 2).
    pub lua_entry: Option<String>,
    /// Selected native library relative path (schema 2).
    pub plugin_library: Option<String>,
    /// SHA-256 of the local native library bytes (schema 2).
    pub native_hash: Option<String>,
}

impl LockEntry {
    fn native_fingerprint(&self) -> String {
        match (&self.plugin_library, &self.native_hash) {
            (Some(path), Some(hash)) => format!("{path}@{hash}"),
            (Some(path), None) => path.clone(),
            (None, Some(hash)) => format!("@{hash}"),
            (None, None) => String::new(),
        }
    }
}

/// Parsed `addon.lock`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Lock {
    /// Schema version (`2` for current, `1` for legacy files).
    pub schema: u32,
    /// Active world pack (schema 2).
    pub pack: Option<String>,
    /// Target environment (schema 2; `None` for graph-only resolution).
    pub target: Option<LockTarget>,
    /// Applied profile slot choices (schema 2).
    pub slots: BTreeMap<String, String>,
    /// Active addons in ascending rank order.
    pub addons: Vec<LockEntry>,
}

impl Default for Lock {
    fn default() -> Self {
        Self {
            schema: LOCK_SCHEMA,
            pack: None,
            target: None,
            slots: BTreeMap::new(),
            addons: Vec::new(),
        }
    }
}

/// Error of reading/writing/parsing a lock file or hashing a package.
#[derive(Debug)]
pub enum LockError {
    /// Filesystem error.
    Io {
        /// Offending path.
        path: PathBuf,
        /// Underlying error.
        source: std::io::Error,
    },
    /// Content hashing failed.
    Hash(HashError),
    /// Resolution has failed addons; a working lock must not be published.
    ResolutionFailed {
        /// Number of addons in the `failed` state.
        failed: usize,
    },
    /// Lock syntax/schema error with a diagnostic code.
    Invalid {
        /// Stable code (`E_LOCK_*`).
        code: &'static str,
        /// Field path.
        path: String,
        /// Human-readable message.
        message: String,
    },
}

impl fmt::Display for LockError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            LockError::Io { path, source } => {
                write!(f, "i/o error on '{}': {source}", path.display())
            }
            LockError::Hash(err) => write!(f, "{err}"),
            LockError::ResolutionFailed { failed } => write!(
                f,
                "resolution failed ({failed} failed addon(s)); the lock file is not written"
            ),
            LockError::Invalid {
                code,
                path,
                message,
            } => write!(f, "[{code}] at {path}: {message}"),
        }
    }
}

impl std::error::Error for LockError {}

impl From<HashError> for LockError {
    fn from(err: HashError) -> Self {
        LockError::Hash(err)
    }
}

/// Difference between a recorded lock and a freshly resolved set.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LockDiff {
    /// The lock uses a legacy schema and must be recreated.
    LegacySchema {
        /// Recorded schema.
        found: u32,
        /// Expected schema.
        expected: u32,
    },
    /// Target environment mismatch.
    Target {
        /// Expected target (`""` when resolved without a target).
        expected: String,
        /// Recorded target.
        actual: String,
    },
    /// Active pack mismatch.
    Pack {
        /// Expected pack (`""` when none).
        expected: String,
        /// Recorded pack.
        actual: String,
    },
    /// Profile slot choice mismatch.
    Slot {
        /// Slot name.
        name: String,
        /// Expected provider (`""` when unset).
        expected: String,
        /// Recorded provider.
        actual: String,
    },
    /// Active addon missing from the lock.
    Missing {
        /// Addon id.
        id: String,
    },
    /// Lock records an addon that is no longer active.
    Extra {
        /// Addon id.
        id: String,
    },
    /// Version mismatch.
    Version {
        /// Addon id.
        id: String,
        /// Hash/version from resolution.
        expected: String,
        /// Recorded version.
        actual: String,
    },
    /// Rank mismatch.
    Rank {
        /// Addon id.
        id: String,
        /// Resolution rank.
        expected: u16,
        /// Recorded rank.
        actual: u16,
    },
    /// Content hash mismatch (package bytes).
    ContentHash {
        /// Addon id.
        id: String,
        /// Resolution hash.
        expected: String,
        /// Recorded hash.
        actual: String,
    },
    /// Semantic manifest hash mismatch (entry, side, priority, dependencies).
    ManifestHash {
        /// Addon id.
        id: String,
        /// Resolution hash.
        expected: String,
        /// Recorded hash.
        actual: String,
    },
    /// Declared side mismatch.
    Side {
        /// Addon id.
        id: String,
        /// Resolution side.
        expected: String,
        /// Recorded side.
        actual: String,
    },
    /// Effective Lua entry mismatch.
    LuaEntry {
        /// Addon id.
        id: String,
        /// Resolution entry.
        expected: String,
        /// Recorded entry.
        actual: String,
    },
    /// Local native library variant (path and bytes) mismatch.
    NativeHash {
        /// Addon id.
        id: String,
        /// Resolution fingerprint.
        expected: String,
        /// Recorded fingerprint.
        actual: String,
    },
}

impl fmt::Display for LockDiff {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            LockDiff::LegacySchema { found, expected } => write!(
                f,
                "lock schema {found} is legacy (current schema {expected}); recreate the lock"
            ),
            LockDiff::Target { expected, actual } => {
                write!(f, "target {actual}, expected {expected}")
            }
            LockDiff::Pack { expected, actual } => {
                write!(f, "pack {actual}, expected {expected}")
            }
            LockDiff::Slot {
                name,
                expected,
                actual,
            } => write!(f, "slot '{name}': {actual}, expected {expected}"),
            LockDiff::Missing { id } => write!(f, "missing addon '{id}' in lock"),
            LockDiff::Extra { id } => write!(f, "extra addon '{id}' in lock"),
            LockDiff::Version {
                id,
                expected,
                actual,
            } => write!(f, "addon '{id}': version {actual}, expected {expected}"),
            LockDiff::Rank {
                id,
                expected,
                actual,
            } => write!(f, "addon '{id}': rank {actual}, expected {expected}"),
            LockDiff::ContentHash {
                id,
                expected,
                actual,
            } => write!(f, "addon '{id}': content_hash {actual}, expected {expected}"),
            LockDiff::ManifestHash {
                id,
                expected,
                actual,
            } => write!(f, "addon '{id}': manifest_hash {actual}, expected {expected}"),
            LockDiff::Side {
                id,
                expected,
                actual,
            } => write!(f, "addon '{id}': side {actual}, expected {expected}"),
            LockDiff::LuaEntry {
                id,
                expected,
                actual,
            } => write!(f, "addon '{id}': lua_entry {actual}, expected {expected}"),
            LockDiff::NativeHash {
                id,
                expected,
                actual,
            } => write!(f, "addon '{id}': native {actual}, expected {expected}"),
        }
    }
}

/// Result of [`Lock::verify`].
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct LockVerification {
    /// Differences in deterministic order.
    pub diffs: Vec<LockDiff>,
}

impl LockVerification {
    /// True when the lock matches the resolution exactly and uses the current
    /// schema.
    pub fn is_ok(&self) -> bool {
        self.diffs.is_empty()
    }

    /// Number of differences.
    pub fn len(&self) -> usize {
        self.diffs.len()
    }

    /// True when there are no differences.
    pub fn is_empty(&self) -> bool {
        self.diffs.is_empty()
    }
}

impl Lock {
    /// Build the lock for the active addons of a resolution, computing each
    /// package `content_hash`, manifest hash and native library fingerprint.
    pub fn from_resolution(resolution: &Resolution) -> Result<Self, LockError> {
        let mut addons = Vec::new();
        for addon in resolution.active() {
            let Some(id) = addon.id.clone() else {
                continue;
            };
            let Some(version) = addon.version.clone() else {
                continue;
            };
            let rank = addon.rank.unwrap_or(0);
            let content_hash = content_hash_dir(&addon.dir)?;
            let manifest_hash = addon
                .manifest
                .as_ref()
                .map(manifest_semantic_hash)
                .unwrap_or_default();
            let side = addon.manifest.as_ref().map(|m| m.addon.sides);
            let native_hash = match &addon.plugin_library {
                Some(rel) => Some(hash_file_hex(&addon.dir.join(rel))?),
                None => None,
            };
            addons.push(LockEntry {
                id,
                version,
                rank,
                content_hash,
                manifest_hash,
                side,
                lua_entry: addon.lua_entry.clone(),
                plugin_library: addon.plugin_library.clone(),
                native_hash,
            });
        }
        addons.sort_by(|a, b| (a.rank, a.id.as_str()).cmp(&(b.rank, b.id.as_str())));
        let target = resolution.target.as_ref().map(|t| LockTarget {
            engine: t.engine.to_string(),
            api: t.api.to_string(),
            side: t.side.name().to_string(),
            os: t.os.name().to_string(),
            arch: t.arch.name().to_string(),
            trust: t.trust.name().to_string(),
        });
        Ok(Self {
            schema: LOCK_SCHEMA,
            pack: resolution.pack.as_ref().map(|id| id.as_str().to_string()),
            target,
            slots: resolution.slots.clone(),
            addons,
        })
    }

    /// Render the lock as deterministic TOML (LF line endings).
    pub fn to_toml_string(&self) -> String {
        let mut out = String::new();
        out.push_str(&format!("schema = {}\n", self.schema));
        if let Some(pack) = &self.pack {
            out.push_str(&format!("pack = {}\n", quote(pack)));
        }
        if let Some(target) = &self.target {
            out.push_str("\n[target]\n");
            out.push_str(&format!("engine = {}\n", quote(&target.engine)));
            out.push_str(&format!("api = {}\n", quote(&target.api)));
            out.push_str(&format!("side = {}\n", quote(&target.side)));
            out.push_str(&format!("os = {}\n", quote(&target.os)));
            out.push_str(&format!("arch = {}\n", quote(&target.arch)));
            out.push_str(&format!("trust = {}\n", quote(&target.trust)));
        }
        if !self.slots.is_empty() {
            out.push_str("\n[slots]\n");
            for (slot, provider) in &self.slots {
                out.push_str(&format!("{} = {}\n", quote_slot_key(slot), quote(provider)));
            }
        }
        for entry in &self.addons {
            out.push_str("\n[[addon]]\n");
            out.push_str(&format!("id = {}\n", quote(entry.id.as_str())));
            out.push_str(&format!("version = {}\n", quote(&entry.version.to_string())));
            out.push_str(&format!("rank = {}\n", entry.rank));
            if let Some(side) = &entry.side {
                out.push_str(&format!("side = {}\n", quote(side.name())));
            }
            out.push_str(&format!("content_hash = {}\n", quote(&entry.content_hash)));
            if self.schema >= 2 {
                out.push_str(&format!(
                    "manifest_hash = {}\n",
                    quote(&entry.manifest_hash)
                ));
            }
            if let Some(lua_entry) = &entry.lua_entry {
                out.push_str(&format!("lua_entry = {}\n", quote(lua_entry)));
            }
            if let Some(plugin_library) = &entry.plugin_library {
                out.push_str(&format!("plugin_library = {}\n", quote(plugin_library)));
            }
            if let Some(native_hash) = &entry.native_hash {
                out.push_str(&format!("native_hash = {}\n", quote(native_hash)));
            }
        }
        out
    }

    /// Parse a lock from TOML text. Schema 2 is current; legacy schema 1 files
    /// are accepted for diagnostics only.
    pub fn parse_str(src: &str) -> Result<Self, LockError> {
        let table: Table = toml::from_str(src).map_err(|err| LockError::Invalid {
            code: codes::LOCK_SYNTAX,
            path: "<root>".to_string(),
            message: format!("TOML syntax error: {err}"),
        })?;
        let schema = match table.get("schema") {
            Some(Toml::Integer(n))
                if *n == i64::from(LOCK_SCHEMA) || *n == i64::from(LEGACY_LOCK_SCHEMA) =>
            {
                *n as u32
            }
            Some(Toml::Integer(n)) => {
                return Err(LockError::Invalid {
                    code: codes::LOCK_SCHEMA,
                    path: "schema".to_string(),
                    message: format!(
                        "unsupported lock schema {n}; this build supports schema {LOCK_SCHEMA} (legacy {LEGACY_LOCK_SCHEMA} is read-only)"
                    ),
                })
            }
            Some(_) => {
                return Err(LockError::Invalid {
                    code: codes::LOCK_SCHEMA,
                    path: "schema".to_string(),
                    message: "`schema` must be an integer".to_string(),
                })
            }
            None => {
                return Err(LockError::Invalid {
                    code: codes::LOCK_SCHEMA,
                    path: "schema".to_string(),
                    message: "missing required field `schema` (expected 2)".to_string(),
                })
            }
        };
        for key in table.keys() {
            let allowed = match key.as_str() {
                "schema" | "addon" => true,
                "pack" | "target" | "slots" => schema >= LOCK_SCHEMA,
                _ => false,
            };
            if !allowed {
                return Err(LockError::Invalid {
                    code: codes::LOCK_INVALID,
                    path: key.clone(),
                    message: "unknown lock field".to_string(),
                });
            }
        }
        let pack = match table.get("pack") {
            None => None,
            Some(Toml::String(s)) if !s.is_empty() => Some(s.clone()),
            Some(_) => {
                return Err(LockError::Invalid {
                    code: codes::LOCK_INVALID,
                    path: "pack".to_string(),
                    message: "`pack` must be a non-empty string".to_string(),
                })
            }
        };
        let target = match table.get("target") {
            None => None,
            Some(Toml::Table(t)) => Some(parse_target(t)?),
            Some(_) => {
                return Err(LockError::Invalid {
                    code: codes::LOCK_INVALID,
                    path: "target".to_string(),
                    message: "`target` must be a table".to_string(),
                })
            }
        };
        let mut slots = BTreeMap::new();
        match table.get("slots") {
            None => {}
            Some(Toml::Table(t)) => {
                for (key, value) in t {
                    match value {
                        Toml::String(s) => {
                            slots.insert(key.clone(), s.clone());
                        }
                        _ => {
                            return Err(LockError::Invalid {
                                code: codes::LOCK_INVALID,
                                path: format!("slots.{key}"),
                                message: "slot provider must be a string".to_string(),
                            })
                        }
                    }
                }
            }
            Some(_) => {
                return Err(LockError::Invalid {
                    code: codes::LOCK_INVALID,
                    path: "slots".to_string(),
                    message: "`slots` must be a table of strings".to_string(),
                })
            }
        }
        let mut addons = Vec::new();
        if let Some(value) = table.get("addon") {
            let Toml::Array(array) = value else {
                return Err(LockError::Invalid {
                    code: codes::LOCK_INVALID,
                    path: "addon".to_string(),
                    message: "`addon` must be an array of tables".to_string(),
                });
            };
            let mut seen = BTreeSet::new();
            for (i, item) in array.iter().enumerate() {
                let base = format!("addon[{i}]");
                let Toml::Table(entry) = item else {
                    return Err(LockError::Invalid {
                        code: codes::LOCK_INVALID,
                        path: base,
                        message: "expected a table".to_string(),
                    });
                };
                for key in entry.keys() {
                    let allowed = match key.as_str() {
                        "id" | "version" | "rank" | "content_hash" => true,
                        "side" | "manifest_hash" | "lua_entry" | "plugin_library" | "native_hash" => {
                            schema >= LOCK_SCHEMA
                        }
                        _ => false,
                    };
                    if !allowed {
                        return Err(LockError::Invalid {
                            code: codes::LOCK_INVALID,
                            path: format!("{base}.{key}"),
                            message: "unknown lock addon field".to_string(),
                        });
                    }
                }
                let id = required_string(entry, "id", &base)?;
                let id = AddonId::parse(&id).map_err(|err| LockError::Invalid {
                    code: codes::LOCK_INVALID,
                    path: format!("{base}.id"),
                    message: format!("invalid addon id: {err}"),
                })?;
                if !seen.insert(id.clone()) {
                    return Err(LockError::Invalid {
                        code: codes::LOCK_INVALID,
                        path: format!("{base}.id"),
                        message: format!("duplicate addon id '{}'", id.as_str()),
                    });
                }
                let version_raw = required_string(entry, "version", &base)?;
                let version = Version::parse(&version_raw).map_err(|err| LockError::Invalid {
                    code: codes::LOCK_INVALID,
                    path: format!("{base}.version"),
                    message: err.to_string(),
                })?;
                let rank = match entry.get("rank") {
                    Some(Toml::Integer(n)) if (0..=i64::from(u16::MAX)).contains(n) => {
                        *n as u16
                    }
                    Some(_) => {
                        return Err(LockError::Invalid {
                            code: codes::LOCK_INVALID,
                            path: format!("{base}.rank"),
                            message: "`rank` must be an integer in 0..65535".to_string(),
                        })
                    }
                    None => {
                        return Err(LockError::Invalid {
                            code: codes::LOCK_INVALID,
                            path: format!("{base}.rank"),
                            message: "missing required field `rank`".to_string(),
                        })
                    }
                };
                let content_hash = required_hash(entry, "content_hash", &base)?;
                let manifest_hash = if schema >= LOCK_SCHEMA {
                    required_hash(entry, "manifest_hash", &base)?
                } else {
                    String::new()
                };
                let side = match entry.get("side") {
                    None => None,
                    Some(Toml::String(s)) => match Side::parse(s) {
                        Some(side) => Some(side),
                        None => {
                            return Err(LockError::Invalid {
                                code: codes::LOCK_INVALID,
                                path: format!("{base}.side"),
                                message: format!("invalid side '{s}'"),
                            })
                        }
                    },
                    Some(_) => {
                        return Err(LockError::Invalid {
                            code: codes::LOCK_INVALID,
                            path: format!("{base}.side"),
                            message: "`side` must be a string".to_string(),
                        })
                    }
                };
                let lua_entry = optional_string(entry, "lua_entry", &base)?;
                let plugin_library = optional_string(entry, "plugin_library", &base)?;
                let native_hash = match entry.get("native_hash") {
                    None => None,
                    Some(_) => Some(required_hash(entry, "native_hash", &base)?),
                };
                addons.push(LockEntry {
                    id,
                    version,
                    rank,
                    content_hash,
                    manifest_hash,
                    side,
                    lua_entry,
                    plugin_library,
                    native_hash,
                });
            }
        }
        addons.sort_by(|a, b| (a.rank, a.id.as_str()).cmp(&(b.rank, b.id.as_str())));
        Ok(Self {
            schema,
            pack,
            target,
            slots,
            addons,
        })
    }

    /// Load a lock file from disk.
    pub fn load(path: &Path) -> Result<Self, LockError> {
        let src = fs::read_to_string(path).map_err(|source| LockError::Io {
            path: path.to_path_buf(),
            source,
        })?;
        Self::parse_str(&src)
    }

    /// Write the lock file atomically (creates parent directories when
    /// needed): the rendered lock is written to a temporary file in the same
    /// directory, flushed, read back and verified, then renamed over `path`.
    ///
    /// Any failure leaves an existing lock file byte-for-byte intact and
    /// removes the temporary file.
    pub fn write(&self, path: &Path) -> Result<(), LockError> {
        atomic_write(path, self.to_toml_string().as_bytes())
    }

    /// Compare this lock against a freshly resolved set (recomputes content
    /// hashes, manifest hashes and native fingerprints from disk).
    pub fn verify(&self, resolution: &Resolution) -> Result<LockVerification, LockError> {
        let expected = Lock::from_resolution(resolution)?;
        let legacy = self.schema < LOCK_SCHEMA;
        let mut diffs = Vec::new();
        if legacy {
            diffs.push(LockDiff::LegacySchema {
                found: self.schema,
                expected: LOCK_SCHEMA,
            });
        } else {
            let expected_target = format_target(expected.target.as_ref());
            let actual_target = format_target(self.target.as_ref());
            if expected_target != actual_target {
                diffs.push(LockDiff::Target {
                    expected: expected_target,
                    actual: actual_target,
                });
            }
            let expected_pack = expected.pack.clone().unwrap_or_default();
            let actual_pack = self.pack.clone().unwrap_or_default();
            if expected_pack != actual_pack {
                diffs.push(LockDiff::Pack {
                    expected: expected_pack,
                    actual: actual_pack,
                });
            }
            let slot_keys: BTreeSet<&String> = expected
                .slots
                .keys()
                .chain(self.slots.keys())
                .collect();
            for key in slot_keys {
                let exp = expected.slots.get(key).cloned().unwrap_or_default();
                let act = self.slots.get(key).cloned().unwrap_or_default();
                if exp != act {
                    diffs.push(LockDiff::Slot {
                        name: key.clone(),
                        expected: exp,
                        actual: act,
                    });
                }
            }
        }
        let actual_by_id: BTreeMap<&str, &LockEntry> =
            self.addons.iter().map(|e| (e.id.as_str(), e)).collect();
        let mut expected_ids = BTreeSet::new();
        for exp in &expected.addons {
            expected_ids.insert(exp.id.as_str().to_string());
            match actual_by_id.get(exp.id.as_str()) {
                None => diffs.push(LockDiff::Missing {
                    id: exp.id.as_str().to_string(),
                }),
                Some(act) => {
                    if exp.version != act.version {
                        diffs.push(LockDiff::Version {
                            id: exp.id.as_str().to_string(),
                            expected: exp.version.to_string(),
                            actual: act.version.to_string(),
                        });
                    }
                    if exp.rank != act.rank {
                        diffs.push(LockDiff::Rank {
                            id: exp.id.as_str().to_string(),
                            expected: exp.rank,
                            actual: act.rank,
                        });
                    }
                    if exp.content_hash != act.content_hash {
                        diffs.push(LockDiff::ContentHash {
                            id: exp.id.as_str().to_string(),
                            expected: exp.content_hash.clone(),
                            actual: act.content_hash.clone(),
                        });
                    }
                    if legacy {
                        continue;
                    }
                    if exp.manifest_hash != act.manifest_hash {
                        diffs.push(LockDiff::ManifestHash {
                            id: exp.id.as_str().to_string(),
                            expected: exp.manifest_hash.clone(),
                            actual: act.manifest_hash.clone(),
                        });
                    }
                    let exp_side = exp.side.map(|s| s.name().to_string()).unwrap_or_default();
                    let act_side = act.side.map(|s| s.name().to_string()).unwrap_or_default();
                    if exp_side != act_side {
                        diffs.push(LockDiff::Side {
                            id: exp.id.as_str().to_string(),
                            expected: exp_side,
                            actual: act_side,
                        });
                    }
                    let exp_lua = exp.lua_entry.clone().unwrap_or_default();
                    let act_lua = act.lua_entry.clone().unwrap_or_default();
                    if exp_lua != act_lua {
                        diffs.push(LockDiff::LuaEntry {
                            id: exp.id.as_str().to_string(),
                            expected: exp_lua,
                            actual: act_lua,
                        });
                    }
                    let exp_native = exp.native_fingerprint();
                    let act_native = act.native_fingerprint();
                    if exp_native != act_native {
                        diffs.push(LockDiff::NativeHash {
                            id: exp.id.as_str().to_string(),
                            expected: exp_native,
                            actual: act_native,
                        });
                    }
                }
            }
        }
        for act in &self.addons {
            if !expected_ids.contains(act.id.as_str()) {
                diffs.push(LockDiff::Extra {
                    id: act.id.as_str().to_string(),
                });
            }
        }
        Ok(LockVerification { diffs })
    }
}

fn format_target(target: Option<&LockTarget>) -> String {
    match target {
        None => String::new(),
        Some(t) => format!(
            "engine={},api={},side={},os={},arch={},trust={}",
            t.engine, t.api, t.side, t.os, t.arch, t.trust
        ),
    }
}

fn parse_target(table: &Table) -> Result<LockTarget, LockError> {
    for key in table.keys() {
        if !matches!(
            key.as_str(),
            "engine" | "api" | "side" | "os" | "arch" | "trust"
        ) {
            return Err(LockError::Invalid {
                code: codes::LOCK_INVALID,
                path: format!("target.{key}"),
                message: "unknown target field".to_string(),
            });
        }
    }
    let mut values = Vec::new();
    for key in ["engine", "api", "side", "os", "arch", "trust"] {
        values.push(required_string(table, key, "target")?);
    }
    Ok(LockTarget {
        engine: values.remove(0),
        api: values.remove(0),
        side: values.remove(0),
        os: values.remove(0),
        arch: values.remove(0),
        trust: values.remove(0),
    })
}

fn quote_slot_key(key: &str) -> String {
    crate::profile::quote_key(key)
}

fn required_string(entry: &Table, key: &str, base: &str) -> Result<String, LockError> {
    match entry.get(key) {
        Some(Toml::String(s)) if !s.is_empty() => Ok(s.clone()),
        Some(Toml::String(_)) => Err(LockError::Invalid {
            code: codes::LOCK_INVALID,
            path: format!("{base}.{key}"),
            message: format!("`{key}` must not be empty"),
        }),
        Some(_) => Err(LockError::Invalid {
            code: codes::LOCK_INVALID,
            path: format!("{base}.{key}"),
            message: format!("`{key}` must be a string"),
        }),
        None => Err(LockError::Invalid {
            code: codes::LOCK_INVALID,
            path: format!("{base}.{key}"),
            message: format!("missing required field `{key}`"),
        }),
    }
}

fn optional_string(entry: &Table, key: &str, base: &str) -> Result<Option<String>, LockError> {
    match entry.get(key) {
        None => Ok(None),
        Some(Toml::String(s)) if !s.is_empty() => Ok(Some(s.clone())),
        Some(_) => Err(LockError::Invalid {
            code: codes::LOCK_INVALID,
            path: format!("{base}.{key}"),
            message: format!("`{key}` must be a non-empty string"),
        }),
    }
}

fn required_hash(entry: &Table, key: &str, base: &str) -> Result<String, LockError> {
    let value = required_string(entry, key, base)?;
    let valid = value.len() == 64 && value.bytes().all(|b| b.is_ascii_hexdigit());
    if !valid {
        return Err(LockError::Invalid {
            code: codes::LOCK_INVALID,
            path: format!("{base}.{key}"),
            message: format!("`{key}` must be 64 hex characters"),
        });
    }
    Ok(value.to_ascii_lowercase())
}

/// Build and write the lock file for a resolution.
///
/// Refuses to publish a lock when the resolution has failed addons: the
/// previous lock file (if any) is left untouched.
pub fn write_lock(path: &Path, resolution: &Resolution) -> Result<Lock, LockError> {
    let failed = resolution
        .addons
        .iter()
        .filter(|a| a.state == crate::resolve::AddonState::Failed)
        .count();
    if failed > 0 {
        return Err(LockError::ResolutionFailed { failed });
    }
    let lock = Lock::from_resolution(resolution)?;
    lock.write(path)?;
    Ok(lock)
}

/// Write `data` to `path` through a temporary file in the same directory:
/// create (exclusive) → write → flush + sync → read back and validate as a
/// lock → rename over the destination. On failure the temporary file is
/// removed and any existing destination file is untouched.
fn atomic_write(path: &Path, data: &[u8]) -> Result<(), LockError> {
    let parent: PathBuf = match path.parent() {
        Some(p) if !p.as_os_str().is_empty() => p.to_path_buf(),
        _ => PathBuf::from("."),
    };
    if !parent.is_dir() {
        fs::create_dir_all(&parent).map_err(|source| LockError::Io {
            path: parent.clone(),
            source,
        })?;
    }
    let Some(file_name) = path.file_name() else {
        return Err(LockError::Io {
            path: path.to_path_buf(),
            source: std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "lock path has no file name",
            ),
        });
    };
    let mut tmp = PathBuf::new();
    let mut file = None;
    for _ in 0..16 {
        let seq = TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let candidate = parent.join(format!(
            ".{}.tmp-{}-{}",
            file_name.to_string_lossy(),
            std::process::id(),
            seq
        ));
        match fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&candidate)
        {
            Ok(handle) => {
                tmp = candidate;
                file = Some(handle);
                break;
            }
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(source) => {
                return Err(LockError::Io {
                    path: candidate,
                    source,
                })
            }
        }
    }
    let Some(file) = file else {
        return Err(LockError::Io {
            path: parent,
            source: std::io::Error::new(
                std::io::ErrorKind::AlreadyExists,
                "cannot allocate a temporary lock file",
            ),
        });
    };
    let outcome = finish_atomic_write(file, &tmp, path, data);
    if outcome.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    outcome
}

fn finish_atomic_write(
    mut file: fs::File,
    tmp: &Path,
    path: &Path,
    data: &[u8],
) -> Result<(), LockError> {
    file.write_all(data).map_err(|source| LockError::Io {
        path: tmp.to_path_buf(),
        source,
    })?;
    file.flush().map_err(|source| LockError::Io {
        path: tmp.to_path_buf(),
        source,
    })?;
    file.sync_all().map_err(|source| LockError::Io {
        path: tmp.to_path_buf(),
        source,
    })?;
    drop(file);
    let read_back = fs::read(tmp).map_err(|source| LockError::Io {
        path: tmp.to_path_buf(),
        source,
    })?;
    if read_back != data {
        return Err(LockError::Io {
            path: tmp.to_path_buf(),
            source: std::io::Error::new(
                std::io::ErrorKind::Other,
                "temporary lock read-back does not match written content",
            ),
        });
    }
    let text = String::from_utf8(read_back).map_err(|err| LockError::Io {
        path: tmp.to_path_buf(),
        source: std::io::Error::new(std::io::ErrorKind::InvalidData, err),
    })?;
    Lock::parse_str(&text)?;
    fs::rename(tmp, path).map_err(|source| LockError::Io {
        path: path.to_path_buf(),
        source,
    })
}

/// Load a lock file and verify it against a resolution.
pub fn verify_lock(path: &Path, resolution: &Resolution) -> Result<LockVerification, LockError> {
    let lock = Lock::load(path)?;
    lock.verify(resolution)
}
