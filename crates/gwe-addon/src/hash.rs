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

use crate::manifest::{Manifest, SettingValue};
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

/// Stream one file through SHA-256 with a bounded buffer and verify that its
/// size did not change while reading. Returns the lower-case hex digest.
pub fn hash_file_hex(path: &Path) -> Result<String, HashError> {
    let mut buffer = vec![0u8; HASH_BUFFER_SIZE];
    let (_, digest) = hash_file(path, &mut buffer)?;
    Ok(digest)
}

fn canonical_field(out: &mut String, key: &str, value: &str) {
    out.push_str(key);
    out.push(':');
    out.push_str(&value.len().to_string());
    out.push(':');
    out.push_str(value);
    out.push('\n');
}

fn canonical_opt(out: &mut String, key: &str, value: Option<&str>) {
    match value {
        Some(value) => canonical_field(out, key, value),
        None => canonical_field(out, key, "<none>"),
    }
}

fn canonical_setting_value(value: &SettingValue) -> String {
    match value {
        SettingValue::Bool(b) => format!("bool:{b}"),
        SettingValue::Int(n) => format!("int:{n}"),
        SettingValue::Float(f) => format!("float:{f:?}"),
        SettingValue::Str(s) => format!("str:{s}"),
    }
}

/// Canonical semantic hash of a parsed manifest (lock schema 2, plan 82 §3
/// A4): covers the parsed semantic fields (ids, versions, sides, priority,
/// dependencies with tags/ranges, provides, content layers, Lua entries and
/// contexts, plugin declaration, capabilities, settings, save/config/pack
/// metadata) and ignores TOML formatting, comments and `[integrity]`.
pub fn manifest_semantic_hash(manifest: &Manifest) -> String {
    let mut out = String::new();
    canonical_field(&mut out, "schema", &manifest.schema.to_string());
    let addon = &manifest.addon;
    canonical_field(&mut out, "addon.id", addon.id.as_str());
    canonical_field(&mut out, "addon.name", &addon.name);
    canonical_field(&mut out, "addon.version", &addon.version.to_string());
    canonical_field(&mut out, "addon.kind", &addon.kind);
    canonical_opt(&mut out, "addon.description", addon.description.as_deref());
    let mut authors = addon.authors.clone();
    authors.sort();
    canonical_field(&mut out, "addon.authors", &authors.join(","));
    canonical_opt(&mut out, "addon.license", addon.license.as_deref());
    canonical_opt(
        &mut out,
        "addon.api_min",
        addon.api_min.as_ref().map(|v| v.to_string()).as_deref(),
    );
    canonical_field(&mut out, "addon.engine", addon.engine.raw());
    canonical_field(&mut out, "addon.sides", addon.sides.name());
    canonical_field(&mut out, "addon.priority", &addon.priority.to_string());
    canonical_field(
        &mut out,
        "addon.save_compat",
        &addon.save_compat.to_string(),
    );
    canonical_field(&mut out, "addon.pack", &addon.pack.to_string());

    let deps = &manifest.dependencies;
    let dep_key = |d: &crate::manifest::DependencySpec| {
        format!(
            "{}@{} {}",
            d.id,
            d.tag.as_deref().unwrap_or(""),
            d.range.as_ref().map(|r| r.raw()).unwrap_or("")
        )
    };
    for (name, list) in [
        ("deps.required", &deps.required),
        ("deps.optional", &deps.optional),
        ("deps.conflicts", &deps.conflicts),
    ] {
        let mut keys: Vec<String> = list.iter().map(dep_key).collect();
        keys.sort();
        canonical_field(&mut out, name, &keys.join(","));
    }
    let mut load_after: Vec<&str> = deps.load_after.iter().map(|id| id.as_str()).collect();
    load_after.sort_unstable();
    canonical_field(&mut out, "deps.load_after", &load_after.join(","));
    let mut load_before: Vec<&str> = deps.load_before.iter().map(|id| id.as_str()).collect();
    load_before.sort_unstable();
    canonical_field(&mut out, "deps.load_before", &load_before.join(","));
    let mut provides: Vec<String> = deps
        .provides
        .iter()
        .map(|p| format!("{}@{}", p.name, p.tag.as_deref().unwrap_or("")))
        .collect();
    provides.sort();
    canonical_field(&mut out, "deps.provides", &provides.join(","));

    for (i, layer) in manifest.content.iter().enumerate() {
        let prefix = format!("content[{i}]");
        canonical_field(&mut out, &format!("{prefix}.path"), &layer.path);
        canonical_field(
            &mut out,
            &format!("{prefix}.priority"),
            &layer.priority.to_string(),
        );
        canonical_field(
            &mut out,
            &format!("{prefix}.private"),
            &layer.private.join(","),
        );
        canonical_field(
            &mut out,
            &format!("{prefix}.exclude"),
            &layer.exclude.join(","),
        );
    }
    match &manifest.lua {
        None => canonical_field(&mut out, "lua", "<none>"),
        Some(lua) => {
            canonical_opt(&mut out, "lua.entry", lua.entry.as_deref());
            canonical_field(&mut out, "lua.modules", &lua.modules.join(","));
            let mut contexts: Vec<String> = lua
                .contexts
                .iter()
                .map(|c| format!("{}:{}", c.side.name(), c.entry))
                .collect();
            contexts.sort();
            canonical_field(&mut out, "lua.contexts", &contexts.join(","));
        }
    }
    match &manifest.plugin {
        None => canonical_field(&mut out, "plugin", "<none>"),
        Some(plugin) => {
            canonical_field(&mut out, "plugin.name", &plugin.name);
            canonical_field(&mut out, "plugin.abi", &plugin.abi.to_string());
            canonical_opt(
                &mut out,
                "plugin.api_min",
                plugin.api_min.as_ref().map(|v| v.to_string()).as_deref(),
            );
            canonical_field(&mut out, "plugin.required", &plugin.required.to_string());
            canonical_field(&mut out, "plugin.entry", &plugin.entry);
        }
    }
    let mut capabilities: Vec<&str> = manifest
        .capabilities
        .iter()
        .map(|c| c.name())
        .collect();
    capabilities.sort_unstable();
    canonical_field(&mut out, "capabilities", &capabilities.join(","));

    for (i, setting) in manifest.settings.iter().enumerate() {
        let prefix = format!("settings[{i}]");
        canonical_field(&mut out, &format!("{prefix}.id"), &setting.id);
        canonical_field(&mut out, &format!("{prefix}.kind"), &setting.kind);
        canonical_opt(
            &mut out,
            &format!("{prefix}.default"),
            setting
                .default
                .as_ref()
                .map(canonical_setting_value)
                .as_deref(),
        );
        canonical_opt(
            &mut out,
            &format!("{prefix}.min"),
            setting.min.map(|v| format!("{v:?}")).as_deref(),
        );
        canonical_opt(
            &mut out,
            &format!("{prefix}.max"),
            setting.max.map(|v| format!("{v:?}")).as_deref(),
        );
        canonical_field(
            &mut out,
            &format!("{prefix}.enum"),
            &setting.enum_values.join(","),
        );
        canonical_opt(
            &mut out,
            &format!("{prefix}.label"),
            setting.label.as_deref(),
        );
        canonical_opt(
            &mut out,
            &format!("{prefix}.description"),
            setting.description.as_deref(),
        );
        canonical_opt(&mut out, &format!("{prefix}.tab"), setting.tab.as_deref());
        canonical_field(
            &mut out,
            &format!("{prefix}.order"),
            &setting.order.to_string(),
        );
        canonical_field(
            &mut out,
            &format!("{prefix}.scope"),
            setting.scope.name(),
        );
        canonical_field(
            &mut out,
            &format!("{prefix}.requires"),
            &setting.requires.join(","),
        );
    }
    let mut save_sections = manifest.save.sections.clone();
    save_sections.sort();
    canonical_field(&mut out, "save.sections", &save_sections.join(","));
    match &manifest.config {
        None => canonical_field(&mut out, "config", "<none>"),
        Some(config) => {
            canonical_field(&mut out, "config.patches", &config.patches.join(","));
            canonical_field(&mut out, "config.schema", &config.schema.join(","));
        }
    }
    let mut locales = manifest.locales.clone();
    locales.sort();
    canonical_field(&mut out, "locales", &locales.join(","));
    match &manifest.catalog {
        None => canonical_field(&mut out, "catalog", "<none>"),
        Some(catalog) => {
            canonical_field(&mut out, "catalog.tags", &catalog.tags.join(","));
            canonical_opt(&mut out, "catalog.homepage", catalog.homepage.as_deref());
            canonical_opt(&mut out, "catalog.preview", catalog.preview.as_deref());
            canonical_opt(&mut out, "catalog.changelog", catalog.changelog.as_deref());
            canonical_opt(&mut out, "catalog.released", catalog.released.as_deref());
            canonical_field(&mut out, "catalog.game", &catalog.game.join(","));
        }
    }
    match &manifest.pack {
        None => canonical_field(&mut out, "pack", "<none>"),
        Some(pack) => {
            canonical_opt(&mut out, "pack.name", pack.name.as_deref());
            canonical_opt(&mut out, "pack.description", pack.description.as_deref());
            canonical_opt(&mut out, "pack.preview", pack.preview.as_deref());
        }
    }
    sha256_hex(out.as_bytes())
}
