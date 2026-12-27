//! Deterministic `addon.lock` (plan 45 §3.3, D45-5): records the resolved
//! active addons with their version, load rank and `content_hash`.
//!
//! ```toml
//! schema = 1
//!
//! [[addon]]
//! id = "content_a"
//! version = "1.0.0"
//! rank = 0
//! content_hash = "…64 lowercase hex…"
//! ```
//!
//! Entries are ordered by `rank` (which is already unique and deterministic:
//! active addons `0..N-1` in load order). The file has LF line endings and
//! stable key order, so `write_lock` produces byte-identical output for the
//! same input tree.

use std::collections::BTreeMap;
use std::fmt;
use std::fs;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use gwe_registry::AddonId;
use toml::{Table, Value as Toml};

use crate::diagnostic::codes;
use crate::hash::{content_hash_dir, HashError};
use crate::profile::quote;
use crate::resolve::Resolution;
use crate::version::Version;

static TEMP_SEQ: AtomicU64 = AtomicU64::new(0);

/// Schema version written and accepted by this build (`schema = 1`).
pub const LOCK_SCHEMA: u32 = 1;

/// One active addon recorded in the lock file.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LockEntry {
    /// Addon id.
    pub id: AddonId,
    /// Resolved addon version.
    pub version: Version,
    /// Load rank (`0..N-1`, greater = higher priority).
    pub rank: u16,
    /// Deterministic content hash of the addon package.
    pub content_hash: String,
}

/// Parsed `addon.lock`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Lock {
    /// Schema version (always [`LOCK_SCHEMA`]).
    pub schema: u32,
    /// Active addons in ascending rank order.
    pub addons: Vec<LockEntry>,
}

impl Default for Lock {
    fn default() -> Self {
        Self {
            schema: LOCK_SCHEMA,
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
    /// Content hash mismatch.
    ContentHash {
        /// Addon id.
        id: String,
        /// Resolution hash.
        expected: String,
        /// Recorded hash.
        actual: String,
    },
}

impl fmt::Display for LockDiff {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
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
    /// True when the lock matches the resolution exactly.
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
    /// package `content_hash` from disk.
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
            addons.push(LockEntry {
                id,
                version,
                rank,
                content_hash,
            });
        }
        addons.sort_by(|a, b| (a.rank, a.id.as_str()).cmp(&(b.rank, b.id.as_str())));
        Ok(Self {
            schema: LOCK_SCHEMA,
            addons,
        })
    }

    /// Render the lock as deterministic TOML (LF line endings).
    pub fn to_toml_string(&self) -> String {
        let mut out = String::new();
        out.push_str(&format!("schema = {}\n", self.schema));
        for entry in &self.addons {
            out.push_str("\n[[addon]]\n");
            out.push_str(&format!("id = {}\n", quote(entry.id.as_str())));
            out.push_str(&format!("version = {}\n", quote(&entry.version.to_string())));
            out.push_str(&format!("rank = {}\n", entry.rank));
            out.push_str(&format!("content_hash = {}\n", quote(&entry.content_hash)));
        }
        out
    }

    /// Parse a lock from TOML text.
    pub fn parse_str(src: &str) -> Result<Self, LockError> {
        let table: Table = toml::from_str(src).map_err(|err| LockError::Invalid {
            code: codes::LOCK_SYNTAX,
            path: "<root>".to_string(),
            message: format!("TOML syntax error: {err}"),
        })?;
        let schema = match table.get("schema") {
            Some(Toml::Integer(n)) if *n == i64::from(LOCK_SCHEMA) => LOCK_SCHEMA,
            Some(Toml::Integer(n)) => {
                return Err(LockError::Invalid {
                    code: codes::LOCK_SCHEMA,
                    path: "schema".to_string(),
                    message: format!(
                        "unsupported lock schema {n}; this build supports schema {LOCK_SCHEMA}"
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
                    message: "missing required field `schema` (expected 1)".to_string(),
                })
            }
        };
        for key in table.keys() {
            if key != "schema" && key != "addon" {
                return Err(LockError::Invalid {
                    code: codes::LOCK_INVALID,
                    path: key.clone(),
                    message: "unknown lock field".to_string(),
                });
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
            let mut seen = std::collections::BTreeSet::new();
            for (i, item) in array.iter().enumerate() {
                let base = format!("addon[{i}]");
                let Toml::Table(entry) = item else {
                    return Err(LockError::Invalid {
                        code: codes::LOCK_INVALID,
                        path: base,
                        message: "expected a table".to_string(),
                    });
                };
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
                let content_hash = required_string(entry, "content_hash", &base)?;
                let valid_hash = content_hash.len() == 64
                    && content_hash.bytes().all(|b| b.is_ascii_hexdigit());
                if !valid_hash {
                    return Err(LockError::Invalid {
                        code: codes::LOCK_INVALID,
                        path: format!("{base}.content_hash"),
                        message: "`content_hash` must be 64 hex characters".to_string(),
                    });
                }
                addons.push(LockEntry {
                    id,
                    version,
                    rank,
                    content_hash: content_hash.to_ascii_lowercase(),
                });
            }
        }
        addons.sort_by(|a, b| (a.rank, a.id.as_str()).cmp(&(b.rank, b.id.as_str())));
        Ok(Self { schema, addons })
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
    /// hashes from the addon directories).
    pub fn verify(&self, resolution: &Resolution) -> Result<LockVerification, LockError> {
        let expected = Lock::from_resolution(resolution)?;
        let mut diffs = Vec::new();
        let actual_by_id: BTreeMap<&str, &LockEntry> =
            self.addons.iter().map(|e| (e.id.as_str(), e)).collect();
        let mut expected_ids = std::collections::BTreeSet::new();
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
