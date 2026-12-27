//! Deterministic `content_hash` of an addon package (plan 45 §3.7).
//!
//! The hash covers every regular file of the package except the manifest
//! `addon.toml` (which itself may embed the hash) and VCS/junk entries
//! (`.git`, `.svn`, `target`, `Thumbs.db`, `.DS_Store`, `*.pdb`, `*.sln`).
//! Files are sorted by their `/`-separated relative path (byte order) and
//! hashed as the stream
//! `path NUL size_decimal NUL sha256_hex(file) LF` repeated;
//! the final value is the lower-case hex SHA-256 of that stream.
//!
//! SHA-256 is the only supported `[integrity]` algorithm. File contents are
//! read in bounded chunks (never `fs::read` of a whole file) and the size is
//! re-checked after reading: a file that changes while being hashed is an
//! explicit error (plan 82 §3 A6).

use std::fmt;
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};

use crate::sha256::{sha256, sha256_hex, to_hex, Sha256};

/// Chunk size used to stream file contents into SHA-256 (bounded memory).
const HASH_BUFFER_SIZE: usize = 64 * 1024;

/// Error of content hashing.
#[derive(Debug)]
pub enum HashError {
    /// The package directory or a file cannot be read.
    Io {
        /// Offending path.
        path: PathBuf,
        /// Underlying OS error.
        source: std::io::Error,
    },
}

impl fmt::Display for HashError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            HashError::Io { path, source } => {
                write!(f, "cannot hash '{}': {source}", path.display())
            }
        }
    }
}

impl std::error::Error for HashError {}

fn io_err(path: &Path, source: std::io::Error) -> HashError {
    HashError::Io {
        path: path.to_path_buf(),
        source,
    }
}

/// True for directory names skipped by the content hash and package copy.
pub fn is_ignored_dir_name(name: &str) -> bool {
    matches!(name, ".git" | ".svn" | ".hg" | "target")
}

/// True for file names skipped by the content hash and package copy.
pub fn is_ignored_file_name(name: &str) -> bool {
    if matches!(name, "Thumbs.db" | ".DS_Store" | "desktop.ini") {
        return true;
    }
    let lower = name.to_ascii_lowercase();
    lower.ends_with(".pdb") || lower.ends_with(".sln")
}

/// Hash a sorted list of `(relative virtual path, physical source file)`.
///
/// Duplicate destinations make the result ambiguous and are rejected via the
/// last-wins map semantics; callers pass unique destinations.
pub fn content_hash_files(mut entries: Vec<(String, PathBuf)>) -> Result<String, HashError> {
    entries.sort_by(|a, b| a.0.cmp(&b.0));
    let mut stream = Vec::new();
    let mut buffer = vec![0u8; HASH_BUFFER_SIZE];
    for (rel, path) in &entries {
        let (size, digest) = hash_file(path, &mut buffer)?;
        let norm = rel.replace('\\', "/");
        stream.extend_from_slice(norm.as_bytes());
        stream.push(0);
        stream.extend_from_slice(size.to_string().as_bytes());
        stream.push(0);
        stream.extend_from_slice(digest.as_bytes());
        stream.push(b'\n');
    }
    Ok(sha256_hex(&stream))
}

/// Stream a file through SHA-256 with a bounded buffer and verify that its
/// size did not change while reading (plan 82 §3 A6). Returns
/// `(bytes_read, lower-case hex digest)`.
fn hash_file(path: &Path, buffer: &mut [u8]) -> Result<(u64, String), HashError> {
    let mut file = fs::File::open(path).map_err(|e| io_err(path, e))?;
    let before = file.metadata().map_err(|e| io_err(path, e))?.len();
    let mut hasher = Sha256::new();
    let mut read_total: u64 = 0;
    loop {
        let n = file.read(buffer).map_err(|e| io_err(path, e))?;
        if n == 0 {
            break;
        }
        hasher.update(&buffer[..n]);
        read_total = read_total.saturating_add(n as u64);
    }
    let after = file.metadata().map_err(|e| io_err(path, e))?.len();
    if read_total != before || after != before {
        return Err(HashError::Io {
            path: path.to_path_buf(),
            source: std::io::Error::new(
                std::io::ErrorKind::Other,
                format!(
                    "file size changed while hashing: expected {before} bytes, read {read_total}, now {after}"
                ),
            ),
        });
    }
    Ok((read_total, to_hex(&hasher.finalize())))
}

/// Collect the files covered by the content hash of an addon package.
pub fn collect_content_files(dir: &Path) -> Result<Vec<(String, PathBuf)>, HashError> {
    let mut out = Vec::new();
    collect_recursive(dir, "", &mut out)?;
    out.sort_by(|a, b| a.0.cmp(&b.0));
    Ok(out)
}

fn collect_recursive(
    base: &Path,
    rel: &str,
    out: &mut Vec<(String, PathBuf)>,
) -> Result<(), HashError> {
    let dir_path = if rel.is_empty() {
        base.to_path_buf()
    } else {
        base.join(rel)
    };
    let rd = fs::read_dir(&dir_path).map_err(|e| io_err(&dir_path, e))?;
    let mut names: Vec<String> = Vec::new();
    for entry in rd {
        let entry = entry.map_err(|e| io_err(&dir_path, e))?;
        if let Some(name) = entry.file_name().to_str() {
            names.push(name.to_string());
        }
    }
    names.sort();
    for name in names {
        let child_rel = if rel.is_empty() {
            name.clone()
        } else {
            format!("{rel}/{name}")
        };
        let path = base.join(&child_rel);
        let meta = fs::metadata(&path).map_err(|e| io_err(&path, e))?;
        if meta.is_dir() {
            if is_ignored_dir_name(&name) {
                continue;
            }
            collect_recursive(base, &child_rel, out)?;
        } else if meta.is_file() {
            if rel.is_empty() && name == "addon.toml" {
                continue;
            }
            if is_ignored_file_name(&name) {
                continue;
            }
            out.push((child_rel, path));
        }
    }
    Ok(())
}

/// Compute the deterministic `content_hash` of an addon package directory.
pub fn content_hash_dir(dir: &Path) -> Result<String, HashError> {
    if !dir.is_dir() {
        return Err(HashError::Io {
            path: dir.to_path_buf(),
            source: std::io::Error::new(std::io::ErrorKind::NotFound, "package directory not found"),
        });
    }
    let files = collect_content_files(dir)?;
    content_hash_files(files)
}

/// SHA-256 of raw bytes as lower-case hex (re-exported for lock/import code).
pub fn hash_bytes_hex(bytes: &[u8]) -> String {
    sha256_hex(bytes)
}

/// Raw SHA-256 digest of bytes.
pub fn hash_bytes(bytes: &[u8]) -> [u8; 32] {
    sha256(bytes)
}
