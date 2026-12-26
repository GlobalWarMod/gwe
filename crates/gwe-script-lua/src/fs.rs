//! File view handed to the X-Ray-compatible script loader (`require`, `dofile`,
//! `loadfile`, `io` and the lazy `gamedata/scripts/<name>.script` namespaces).
//!
//! The adapter deliberately does not depend on `gwe-assets`: the host passes
//! its own [`ScriptFs`] implementation (`gwe-lua-api` wraps its `AssetRoot`),
//! so all path validation, write restrictions and limits live in one place.
//! [`MemoryFs`] is a small in-memory implementation for tests.

use std::collections::BTreeMap;
use std::sync::Mutex;

/// Default maximum size of one file written through the script loader
/// (4 MiB): `io.open(path, "w")` / `file:write` refuse to grow a file beyond it.
pub const MAX_WRITE_FILE_BYTES: usize = 4 * 1024 * 1024;

/// Default maximum number of bytes written through the script loader over the
/// lifetime of one VM (16 MiB).
pub const MAX_WRITE_TOTAL_BYTES: usize = 16 * 1024 * 1024;

/// Result of a [`ScriptFs`] operation; the error is a human-readable message
/// that is surfaced to Lua as `nil, message` (Lua convention for `io`/`loadfile`).
pub type FsResult<T> = Result<T, String>;

/// Virtual file system seen by the script loader.
///
/// Paths are virtual, `/`-separated and relative to the `gamedata` root (the
/// same convention as the asset layer: `scripts/db.script`,
/// `configs/system.ltx`). Implementations must reject traversal outside their
/// root (`..`, absolute paths, drive prefixes) and must restrict writes to
/// their writable area.
pub trait ScriptFs: Send + Sync + 'static {
    /// Reads the whole file at `path`.
    fn read(&self, path: &str) -> FsResult<Vec<u8>>;

    /// Whether a regular file exists at `path`.
    fn exists(&self, path: &str) -> bool {
        self.read(path).is_ok()
    }

    /// Replaces the file at `path` with `data` (writable area only).
    fn write(&self, path: &str, data: &[u8]) -> FsResult<()>;

    /// Appends `data` to the file at `path` (writable area only).
    fn append(&self, path: &str, data: &[u8]) -> FsResult<()> {
        let mut current = self.read(path).unwrap_or_default();
        current.extend_from_slice(data);
        self.write(path, &current)
    }

    /// Lists a directory: entry names, sub-directories suffixed with `/`.
    fn list_dir(&self, path: &str) -> FsResult<Vec<String>>;

    /// Whether `path` is inside the writable area (a write would be accepted).
    fn writable(&self, path: &str) -> bool {
        let _ = path;
        false
    }

    /// Removes the file at `path` (writable area only).
    fn remove(&self, path: &str) -> FsResult<()> {
        let _ = path;
        Err("removing files is not supported by this script file system".to_owned())
    }
}

/// In-memory [`ScriptFs`] for tests and standalone embedding.
///
/// Writes are only accepted under [`MemoryFs::writable_prefix`] (`appdata/` by
/// default) and obey [`MemoryFs::max_file_bytes`] / [`MemoryFs::max_total_bytes`].
pub struct MemoryFs {
    files: Mutex<BTreeMap<String, Vec<u8>>>,
    writable_prefix: String,
    max_file_bytes: usize,
    max_total_bytes: usize,
    written: Mutex<usize>,
}

impl Default for MemoryFs {
    fn default() -> Self {
        Self::new()
    }
}

impl MemoryFs {
    /// Creates an empty in-memory file system (`appdata/` is writable).
    pub fn new() -> Self {
        Self {
            files: Mutex::new(BTreeMap::new()),
            writable_prefix: "appdata/".to_owned(),
            max_file_bytes: MAX_WRITE_FILE_BYTES,
            max_total_bytes: MAX_WRITE_TOTAL_BYTES,
            written: Mutex::new(0),
        }
    }

    /// Adds (or replaces) a file without going through the write limits.
    pub fn insert(&self, path: &str, data: impl Into<Vec<u8>>) -> &Self {
        let path = normalize(path).expect("test path must be a valid virtual path");
        self.files().insert(path, data.into());
        self
    }

    /// Adds a text file (see [`MemoryFs::insert`]).
    pub fn insert_str(&self, path: &str, text: &str) -> &Self {
        self.insert(path, text.as_bytes().to_vec())
    }

    /// Reads a file as text (`None` when absent).
    pub fn get(&self, path: &str) -> Option<String> {
        let path = normalize(path).ok()?;
        let files = self.files();
        let bytes = files.get(&path)?;
        Some(String::from_utf8_lossy(bytes).into_owned())
    }

    /// Paths of every file currently stored, sorted.
    pub fn paths(&self) -> Vec<String> {
        self.files().keys().cloned().collect()
    }

    /// Sets the writable prefix (virtual path prefix, e.g. `"appdata/"`).
    pub fn set_writable_prefix(&mut self, prefix: &str) -> &mut Self {
        self.writable_prefix = prefix.to_owned();
        self
    }

    /// Sets the per-file and total write limits.
    pub fn set_limits(&mut self, max_file_bytes: usize, max_total_bytes: usize) -> &mut Self {
        self.max_file_bytes = max_file_bytes;
        self.max_total_bytes = max_total_bytes;
        self
    }

    /// Writable prefix of this file system.
    pub fn writable_prefix(&self) -> &str {
        &self.writable_prefix
    }

    fn files(&self) -> std::sync::MutexGuard<'_, BTreeMap<String, Vec<u8>>> {
        self.files
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }
}

/// Normalises a virtual path the same way the asset layer does: `/` and `\`
/// separators, no empty/`.` components, `..`, NUL bytes or drive prefixes.
fn normalize(path: &str) -> FsResult<String> {
    if path.contains('\0') {
        return Err(format!("invalid path '{path}': contains NUL"));
    }
    let unified = path.replace('\\', "/");
    if unified.len() >= 2 && unified.as_bytes()[1] == b':' {
        return Err(format!(
            "invalid path '{path}': drive prefixes are not allowed"
        ));
    }
    let mut parts: Vec<&str> = Vec::new();
    for component in unified.split('/') {
        match component {
            "" | "." => continue,
            ".." => {
                return Err(format!(
                    "invalid path '{path}': '..' is not allowed (the path must stay inside the root)"
                ))
            }
            other => parts.push(other),
        }
    }
    Ok(parts.join("/"))
}

impl ScriptFs for MemoryFs {
    fn read(&self, path: &str) -> FsResult<Vec<u8>> {
        let path = normalize(path)?;
        let files = self.files();
        files
            .get(&path)
            .cloned()
            .ok_or_else(|| format!("'{path}' not found"))
    }

    fn write(&self, path: &str, data: &[u8]) -> FsResult<()> {
        let path = normalize(path)?;
        if !path.starts_with(&self.writable_prefix) {
            return Err(format!(
                "'{path}' is outside the writable area ('{}')",
                self.writable_prefix
            ));
        }
        if data.len() > self.max_file_bytes {
            return Err(format!(
                "'{path}' is {} bytes: the file limit is {} bytes",
                data.len(),
                self.max_file_bytes
            ));
        }
        let mut written = self
            .written
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let previous = self.files().get(&path).map(Vec::len).unwrap_or(0);
        let growth = data.len().saturating_sub(previous);
        if *written + growth > self.max_total_bytes {
            return Err(format!(
                "write limit exceeded: {} more bytes would pass the {} byte budget",
                growth, self.max_total_bytes
            ));
        }
        *written += growth;
        drop(written);
        self.files().insert(path, data.to_vec());
        Ok(())
    }

    fn list_dir(&self, path: &str) -> FsResult<Vec<String>> {
        let dir = normalize(path)?;
        let prefix = if dir.is_empty() {
            String::new()
        } else {
            format!("{dir}/")
        };
        let mut entries: Vec<String> = Vec::new();
        for key in self.files().keys() {
            let Some(rest) = key.strip_prefix(&prefix) else {
                continue;
            };
            if rest.is_empty() {
                continue;
            }
            match rest.split_once('/') {
                Some((name, _)) => {
                    let dir_name = format!("{name}/");
                    if !entries.contains(&dir_name) {
                        entries.push(dir_name);
                    }
                }
                None => entries.push(rest.to_owned()),
            }
        }
        entries.sort_by(|a, b| a.to_ascii_lowercase().cmp(&b.to_ascii_lowercase()));
        Ok(entries)
    }

    fn writable(&self, path: &str) -> bool {
        match normalize(path) {
            Ok(path) => path.starts_with(&self.writable_prefix),
            Err(_) => false,
        }
    }

    fn remove(&self, path: &str) -> FsResult<()> {
        let path = normalize(path)?;
        if !path.starts_with(&self.writable_prefix) {
            return Err(format!(
                "'{path}' is outside the writable area ('{}')",
                self.writable_prefix
            ));
        }
        match self.files().remove(&path) {
            Some(_) => Ok(()),
            None => Err(format!("'{path}' not found")),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalisation_rejects_escapes() {
        assert!(normalize("scripts/db.script").is_ok());
        assert!(normalize("scripts\\db.script").unwrap() == "scripts/db.script");
        assert!(normalize("../secret.txt").is_err());
        assert!(normalize("scripts/../../secret.txt").is_err());
        assert!(normalize("C:/Windows/win.ini").is_err());
        assert!(normalize("a\0b").is_err());
    }

    #[test]
    fn memory_fs_enforces_the_writable_area_and_limits() {
        let mut fs = MemoryFs::new();
        fs.set_limits(16, 24);
        fs.insert_str("scripts/x.script", "return 1");
        assert_eq!(fs.read("scripts/x.script").unwrap(), b"return 1");
        assert!(fs.write("scripts/x.script", b"nope").is_err());
        fs.write("appdata/a.txt", b"0123456789").unwrap();
        assert_eq!(fs.get("appdata/a.txt").as_deref(), Some("0123456789"));
        // Per-file limit.
        assert!(fs.write("appdata/big.txt", &[b'x'; 17]).is_err());
        // Total budget (10 already written, 14 left).
        assert!(fs.write("appdata/big.txt", &[b'x'; 15]).is_err());
        assert!(fs.write("appdata/b.txt", &[b'x'; 14]).is_ok());
        assert!(fs.list_dir("appdata").unwrap().contains(&"a.txt".to_owned()));
        fs.remove("appdata/a.txt").unwrap();
        assert!(fs.read("appdata/a.txt").is_err());
        assert!(fs.remove("scripts/x.script").is_err());
    }
}
