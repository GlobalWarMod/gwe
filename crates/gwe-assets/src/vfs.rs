//! Virtual file system over a X-Ray / GlobalWar `gamedata` tree.
//!
//! The engine must be able to read game data from any root passed by the user.
//! A root may either be the directory that *contains* `gamedata/` (e.g.
//! `D:\Games\GlobalWarRust`) or the `gamedata/` directory itself.
//!
//! Virtual paths always use `/` (a `\` is accepted and normalised). Path
//! traversal outside the root (`..`) is rejected. Lookups are case-insensitive
//! (the original engine ran on Windows with case-insensitive paths), so a
//! virtual path that spells a component with different case still resolves.

use std::fs;
use std::path::{Path, PathBuf};

use thiserror::Error;

/// Errors returned by the asset layer.
#[derive(Debug, Error)]
pub enum AssetError {
    /// The asset root does not exist or is not a directory.
    #[error("asset root '{0}' does not exist or is not a directory")]
    RootNotFound(String),

    /// A virtual path was rejected (`..`, drive prefix, NUL, ...).
    #[error("virtual path '{0}' is invalid: {1}")]
    InvalidPath(String, &'static str),

    /// No file or directory exists at the virtual path.
    #[error("asset not found: '{0}'")]
    NotFound(String),

    /// A filesystem error with the physical path.
    #[error("i/o error on '{path}': {source}")]
    Io {
        /// Physical path.
        path: String,
        /// Underlying error.
        #[source]
        source: std::io::Error,
    },

    /// The file was found but is not valid LTX.
    #[error("ltx error in '{path}': {message}")]
    Ltx {
        /// Virtual or physical path.
        path: String,
        /// Parser message.
        message: String,
    },
}

/// Decode raw text bytes into a `String`.
///
/// X-Ray content is a mix of UTF-8 (modern GW files) and legacy single-byte
/// encodings (CP1251 in old `.ltx` comments/values). Valid UTF-8 (with or
/// without BOM) is decoded as UTF-8; any other byte stream is mapped
/// byte-for-byte to Unicode code points (latin-1 style) so no data is lost.
pub fn decode_text(bytes: &[u8]) -> String {
    let bytes = bytes.strip_prefix(&[0xEF, 0xBB, 0xBF]).unwrap_or(bytes);
    match std::str::from_utf8(bytes) {
        Ok(s) => s.to_owned(),
        Err(_) => bytes.iter().map(|&b| b as char).collect(),
    }
}

/// Resolves a user-supplied game root into its `gamedata` directory.
///
/// Shared by `gwe-net-session`'s `GameDataRoot` and the Lua spawn reader
/// (review 95 L3): the root may be the installation directory
/// (`.../GlobalWarRust`), the `gamedata` directory itself or a directory that
/// already holds `configs/` / `levels/`. Both `/` and `\` are accepted,
/// trailing separators are dropped and a trailing `gamedata` component is
/// matched case-insensitively, so every spelling of the same root resolves to
/// one directory and a second `gamedata` segment is never appended.
pub fn resolve_gamedata_dir(root: &str) -> PathBuf {
    let unified = root.replace('\\', "/");
    let trimmed = unified.trim_end_matches('/');
    let path = if trimmed.is_empty() && !unified.is_empty() {
        PathBuf::from("/")
    } else {
        PathBuf::from(trimmed)
    };
    let named_gamedata = path
        .file_name()
        .and_then(|name| name.to_str())
        .map(|name| name.eq_ignore_ascii_case("gamedata"))
        .unwrap_or(false);
    let nested = path.join("gamedata");
    if nested.is_dir() {
        nested
    } else if named_gamedata
        || path.join("configs").is_dir()
        || path.join("levels").is_dir()
    {
        path
    } else {
        nested
    }
}

/// Resolves a filesystem root (see [`resolve_gamedata_dir`]).
pub fn resolve_gamedata_path(root: &Path) -> PathBuf {
    resolve_gamedata_dir(&root.to_string_lossy())
}

/// An opened asset root (the `gamedata` directory).
#[derive(Debug, Clone)]
pub struct AssetRoot {
    root: PathBuf,
}

impl AssetRoot {
    /// Open an asset root.
    ///
    /// `path` may be a directory that contains `gamedata/` (the game install
    /// directory, e.g. `D:\Games\GlobalWarRust`) or the `gamedata/` directory
    /// itself. The actual root used is reported by [`AssetRoot::root_path`].
    pub fn open<P: AsRef<Path>>(path: P) -> Result<Self, AssetError> {
        let path = path.as_ref();
        let meta = fs::metadata(path).map_err(|_| AssetError::RootNotFound(path.display().to_string()))?;
        if !meta.is_dir() {
            return Err(AssetError::RootNotFound(path.display().to_string()));
        }
        let gamedata = path.join("gamedata");
        let root = if gamedata.is_dir() { gamedata } else { path.to_path_buf() };
        Ok(Self { root })
    }

    /// The resolved root directory on disk (normally `<requested>/gamedata`).
    pub fn root_path(&self) -> &Path {
        &self.root
    }

    /// Normalise a virtual path into its components.
    ///
    /// Accepts both `/` and `\` as separators, ignores leading separators,
    /// empty components and `.`. A drive prefix or `..` is rejected.
    pub fn normalize(virtual_path: &str) -> Result<Vec<String>, AssetError> {
        if virtual_path.contains('\0') {
            return Err(AssetError::InvalidPath(virtual_path.to_owned(), "contains NUL"));
        }
        let unified = virtual_path.replace('\\', "/");
        // Reject Windows drive prefixes like "C:" and URI schemes.
        if unified.len() >= 2 && unified.as_bytes()[1] == b':' {
            return Err(AssetError::InvalidPath(virtual_path.to_owned(), "drive prefix is not allowed"));
        }
        let mut out = Vec::new();
        for comp in unified.split('/') {
            match comp {
                "" | "." => continue,
                ".." => {
                    return Err(AssetError::InvalidPath(
                        virtual_path.to_owned(),
                        "'..' is not allowed (path must stay inside the root)",
                    ));
                }
                other => out.push(other.to_owned()),
            }
        }
        Ok(out)
    }

    /// Resolve a virtual path to an absolute filesystem path without checking
    /// whether it exists. `..` and absolute paths are rejected.
    pub fn resolve(&self, virtual_path: &str) -> Result<PathBuf, AssetError> {
        let comps = Self::normalize(virtual_path)?;
        let mut p = self.root.clone();
        for c in comps {
            p.push(c);
        }
        Ok(p)
    }

    /// Find an existing file or directory inside the root, matching path
    /// components case-insensitively (exact matches are preferred).
    pub fn find(&self, virtual_path: &str) -> Result<PathBuf, AssetError> {
        let comps = Self::normalize(virtual_path)?;
        if comps.is_empty() {
            return Ok(self.root.clone());
        }
        let exact = self.resolve(virtual_path)?;
        if exact.exists() {
            return Ok(exact);
        }
        // Case-insensitive walk.
        let mut cur = self.root.clone();
        for comp in &comps {
            let direct = cur.join(comp);
            if direct.exists() {
                cur = direct;
                continue;
            }
            let mut found: Option<std::ffi::OsString> = None;
            if let Ok(rd) = fs::read_dir(&cur) {
                for entry in rd.flatten() {
                    let name = entry.file_name();
                    if let Some(s) = name.to_str() {
                        if s.eq_ignore_ascii_case(comp) {
                            found = Some(name);
                            break;
                        }
                    }
                }
            }
            match found {
                Some(name) => cur.push(name),
                None => return Err(AssetError::NotFound(virtual_path.to_owned())),
            }
        }
        Ok(cur)
    }

    /// Whether a file or directory exists at the virtual path.
    pub fn exists(&self, virtual_path: &str) -> bool {
        self.find(virtual_path).is_ok()
    }

    /// Read a whole file as bytes.
    pub fn read(&self, virtual_path: &str) -> Result<Vec<u8>, AssetError> {
        let _z = gwe_profiler::tracy_zone!("assets/read");
        let path = self.find(virtual_path)?;
        fs::read(&path).map_err(|source| AssetError::Io {
            path: path.display().to_string(),
            source,
        })
    }

    /// Read a whole file as text (see [`decode_text`]).
    pub fn read_text(&self, virtual_path: &str) -> Result<String, AssetError> {
        Ok(decode_text(&self.read(virtual_path)?))
    }

    /// List a directory of the root.
    ///
    /// Returns entry names sorted case-insensitively; sub-directories are
    /// suffixed with `/`.
    pub fn list_dir(&self, virtual_dir: &str) -> Result<Vec<String>, AssetError> {
        let dir = self.find(virtual_dir)?;
        let rd = fs::read_dir(&dir).map_err(|source| AssetError::Io {
            path: dir.display().to_string(),
            source,
        })?;
        let mut out = Vec::new();
        for entry in rd {
            let entry = entry.map_err(|source| AssetError::Io {
                path: dir.display().to_string(),
                source,
            })?;
            let name = entry.file_name().to_string_lossy().into_owned();
            let is_dir = entry.file_type().map(|t| t.is_dir()).unwrap_or(false);
            if is_dir {
                out.push(format!("{name}/"));
            } else {
                out.push(name);
            }
        }
        out.sort_by(|a, b| a.to_ascii_lowercase().cmp(&b.to_ascii_lowercase()).then(a.cmp(b)));
        Ok(out)
    }
}
