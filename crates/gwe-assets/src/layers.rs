//! Layered virtual filesystem types and helpers (plan 45 §3.4, API-1a).
//!
//! The layered [`Vfs`] handle itself lives in [`crate::vfs_layered`]; this
//! module defines the layer/meta types, scoped path parsing (`$addon$`,
//! `$addon_data$`, `$profile$`) and case-insensitive glob masks.

use std::fs::{self, File};
use std::io::{self, Read};
use std::path::{Path, PathBuf};

use thiserror::Error;

use crate::vfs::{decode_text, AssetError, AssetRoot};

/// Errors returned by the layered virtual filesystem.
#[derive(Debug, Error)]
pub enum VfsError {
    /// Error from the single-root [`AssetRoot`] contract.
    #[error(transparent)]
    Asset(#[from] AssetError),
    /// Invalid virtual path (traversal, drive prefix, NUL, bad scope).
    #[error("virtual path '{0}' is invalid: {1}")]
    InvalidPath(String, &'static str),
    /// The path does not exist in any visible layer.
    #[error("not found in the virtual filesystem: '{0}'")]
    NotFound(String),
    /// A mount/unmount operation is invalid.
    #[error("cannot {action} layer '{layer}': {reason}")]
    Layer {
        /// Operation name (`mount`, `unmount`, `validate`).
        action: &'static str,
        /// Layer label.
        layer: String,
        /// Human-readable reason.
        reason: String,
    },
    /// Filesystem error with the physical path.
    #[error("i/o error on '{path}': {source}")]
    Io {
        /// Physical path.
        path: String,
        /// Underlying error.
        #[source]
        source: io::Error,
    },
    /// `$addon_data$` / `$profile$` used without a configured data root.
    #[error("scoped data access requires a configured data root")]
    NoDataRoot,
}

impl VfsError {
    pub(crate) fn io(path: &std::path::Path, source: io::Error) -> Self {
        Self::Io {
            path: path.display().to_string(),
            source,
        }
    }
}

/// Identity of a layer (provenance reported by [`VfsMeta`]).
#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum LayerId {
    /// The base game data (`gamedata`).
    Base,
    /// Content of an addon (`content/`, extra `[[content]]` layers, packs).
    Addon(String),
    /// Synthetic provenance for `$addon_data$`, `$profile$` or custom layers.
    Custom(String),
}

impl LayerId {
    /// Build an addon layer id.
    pub fn addon(id: impl Into<String>) -> Self {
        LayerId::Addon(id.into())
    }

    /// Addon id, when this is an addon layer.
    pub fn addon_id(&self) -> Option<&str> {
        match self {
            LayerId::Addon(id) => Some(id),
            _ => None,
        }
    }

    /// Human-readable label (`base`, `addon:<id>`, `<custom>`).
    pub fn label(&self) -> String {
        match self {
            LayerId::Base => "base".to_string(),
            LayerId::Addon(id) => format!("addon:{id}"),
            LayerId::Custom(name) => name.clone(),
        }
    }
}

impl std::fmt::Display for LayerId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.label())
    }
}

/// One layer of the layered virtual filesystem.
#[derive(Clone, Debug)]
pub struct Layer {
    /// Layer identity (base, addon id, custom).
    pub id: LayerId,
    /// Addon load rank; greater wins conflicts (plan 45 §3.3, Q3).
    pub rank: u32,
    /// Order inside one addon (`[[content]] priority`, declaration order).
    pub order_in_addon: u32,
    /// Physical directory on disk.
    pub root: PathBuf,
    /// Virtual prefix inside the `gamedata` namespace (`""` = root).
    pub virtual_prefix: String,
    /// Writable layers (data root overlays).
    pub writable: bool,
    /// Private glob masks relative to the layer root; hidden globally.
    pub private_masks: Vec<String>,
    /// Excluded glob masks relative to the layer root.
    pub exclude_masks: Vec<String>,
    /// Optional single-component alias prefix (e.g. `@my_addon`).
    pub alias: Option<String>,
    /// Mount sequence number assigned by [`crate::Vfs::mount`] (tie-break).
    pub mount_seq: u64,
}

impl Layer {
    /// Layer 0 built from an [`AssetRoot`].
    pub fn base(root: &AssetRoot) -> Self {
        Self {
            id: LayerId::Base,
            rank: 0,
            order_in_addon: 0,
            root: root.root_path().to_path_buf(),
            virtual_prefix: String::new(),
            writable: false,
            private_masks: Vec::new(),
            exclude_masks: Vec::new(),
            alias: None,
            mount_seq: 0,
        }
    }

    /// Addon layer with default alias `@<id>`.
    pub fn addon(id: impl Into<String>, root: impl Into<PathBuf>, rank: u32) -> Self {
        let id = id.into();
        let alias = format!("@{id}");
        Self {
            id: LayerId::Addon(id),
            rank,
            order_in_addon: 0,
            root: root.into(),
            virtual_prefix: String::new(),
            writable: false,
            private_masks: Vec::new(),
            exclude_masks: Vec::new(),
            alias: Some(alias),
            mount_seq: 0,
        }
    }

    /// Set the order inside one addon.
    pub fn with_order_in_addon(mut self, order: u32) -> Self {
        self.order_in_addon = order;
        self
    }

    /// Set a virtual prefix (`"/"`/`"\\"` accepted and normalized).
    pub fn with_prefix(mut self, prefix: impl AsRef<str>) -> Self {
        self.virtual_prefix = prefix.as_ref().replace('\\', "/");
        self
    }

    /// Mark the layer writable.
    pub fn with_writable(mut self, writable: bool) -> Self {
        self.writable = writable;
        self
    }

    /// Private glob masks.
    pub fn with_private<I, S>(mut self, masks: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.private_masks = masks.into_iter().map(Into::into).collect();
        self
    }

    /// Excluded glob masks.
    pub fn with_exclude<I, S>(mut self, masks: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.exclude_masks = masks.into_iter().map(Into::into).collect();
        self
    }

    /// Set or clear the alias prefix (`None` disables `@<id>`).
    pub fn with_alias(mut self, alias: Option<impl Into<String>>) -> Self {
        self.alias = alias.map(Into::into);
        self
    }
}

/// Provenance and metadata of a resolved virtual path or listing entry.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VfsMeta {
    /// Normalized virtual path (`/`-separated) as requested.
    pub virtual_path: String,
    /// Resolved physical path on disk.
    pub physical_path: PathBuf,
    /// File size in bytes (0 for directories).
    pub size: u64,
    /// Whether the path is a directory.
    pub is_dir: bool,
    /// Winning layer identity.
    pub layer: LayerId,
    /// Winning layer rank.
    pub rank: u32,
    /// Winning layer order inside the addon.
    pub order_in_addon: u32,
    /// Whether the layer is writable.
    pub writable: bool,
    /// Whether the winner path matches a private mask of its layer.
    pub private: bool,
}

/// One entry of a directory listing with provenance.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VfsEntry {
    /// Entry name as spelled by the winning layer.
    pub name: String,
    /// Normalized virtual path of the entry.
    pub path: String,
    /// Whether the entry is a directory.
    pub is_dir: bool,
    /// Winning layer identity.
    pub layer: LayerId,
    /// Winning layer rank.
    pub rank: u32,
    /// Winning layer order inside the addon.
    pub order_in_addon: u32,
    /// File size in bytes (0 for directories).
    pub size: u64,
}

/// An opened virtual file: metadata plus the OS file handle.
pub struct VfsFile {
    /// Provenance metadata of the opened file.
    pub meta: VfsMeta,
    file: File,
}

impl VfsFile {
    pub(crate) fn new(meta: VfsMeta, file: File) -> Self {
        Self { meta, file }
    }

    /// Length of the file in bytes.
    pub fn len(&self) -> u64 {
        self.meta.size
    }

    /// True when the file is empty.
    pub fn is_empty(&self) -> bool {
        self.meta.size == 0
    }

    /// Read the whole file.
    pub fn read_all(&mut self) -> Result<Vec<u8>, VfsError> {
        let mut buf = Vec::new();
        self.file
            .read_to_end(&mut buf)
            .map_err(|e| VfsError::io(&self.meta.physical_path, e))?;
        Ok(buf)
    }

    /// Read the whole file as text (see [`decode_text`]).
    pub fn read_text(&mut self) -> Result<String, VfsError> {
        Ok(decode_text(&self.read_all()?))
    }
}

impl Read for VfsFile {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.file.read(buf)
    }
}

impl std::fmt::Debug for VfsFile {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("VfsFile").field("meta", &self.meta).finish()
    }
}

/// Parsed scoped path (`$addon$`, `$addon_data$`, `$profile$` or a normal
/// virtual path).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ScopedPath {
    /// `$addon$/<id>[/<path>]`.
    Addon {
        /// Target addon id.
        id: String,
        /// Path inside the addon content (`""` = root).
        path: String,
    },
    /// `$addon_data$/<id>[/<path>]` (writable appdata directory of an addon).
    AddonData {
        /// Target addon id.
        id: String,
        /// Path inside `appdata/addons/<id>`.
        path: String,
    },
    /// `$profile$[/<path>]` (game `appdata` directory).
    Profile {
        /// Path inside `appdata`.
        path: String,
    },
    /// Normal path in the shared `gamedata` namespace.
    Virtual {
        /// Normalized path.
        path: String,
    },
}

/// Parse a virtual path into a [`ScopedPath`] without touching the disk.
///
/// Applies the same validation as [`AssetRoot::normalize`] (`..`, drive
/// prefixes and NUL are rejected); `@<id>/...` aliases are reported as
/// [`ScopedPath::Virtual`] and resolved by the VFS against mounted layers.
pub fn parse_scoped_path(vpath: &str) -> Result<ScopedPath, VfsError> {
    let comps = normalize_path(vpath)?;
    parse_scoped_comps(&comps)
}

pub(crate) fn parse_scoped_comps(comps: &[String]) -> Result<ScopedPath, VfsError> {
    match comps.first().map(String::as_str) {
        Some("$addon$") => {
            let id = comps.get(1).ok_or_else(|| {
                VfsError::InvalidPath(comps.join("/"), "$addon$ requires an addon id")
            })?;
            validate_scope_id(id, "addon")?;
            Ok(ScopedPath::Addon {
                id: id.clone(),
                path: comps[2..].join("/"),
            })
        }
        Some("$addon_data$") => {
            let id = comps.get(1).ok_or_else(|| {
                VfsError::InvalidPath(comps.join("/"), "$addon_data$ requires an addon id")
            })?;
            validate_scope_id(id, "addon data")?;
            Ok(ScopedPath::AddonData {
                id: id.clone(),
                path: comps[2..].join("/"),
            })
        }
        Some("$profile$") => Ok(ScopedPath::Profile {
            path: comps[1..].join("/"),
        }),
        _ => Ok(ScopedPath::Virtual {
            path: comps.join("/"),
        }),
    }
}

pub(crate) fn validate_scope_id(id: &str, what: &str) -> Result<(), VfsError> {
    let valid = !id.is_empty()
        && id.len() <= 64
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-');
    if valid {
        Ok(())
    } else {
        let reason = match what {
            "addon" => "$addon$ id must be [A-Za-z0-9_-]{1,64}",
            _ => "id must be [A-Za-z0-9_-]{1,64}",
        };
        Err(VfsError::InvalidPath(id.to_string(), reason))
    }
}

pub(crate) fn normalize_path(vpath: &str) -> Result<Vec<String>, VfsError> {
    match AssetRoot::normalize(vpath) {
        Ok(comps) => Ok(comps),
        Err(AssetError::InvalidPath(path, reason)) => Err(VfsError::InvalidPath(path, reason)),
        Err(other) => Err(VfsError::Asset(other)),
    }
}

pub(crate) fn normalize_layer_prefix(prefix: &str) -> Result<String, VfsError> {
    if prefix.trim().is_empty() {
        return Ok(String::new());
    }
    normalize_path(prefix).map(|comps| comps.join("/"))
}

/// Glob match against a virtual path (case-insensitive, `\` accepted in the
/// pattern). `*` matches any run of characters inside one path segment, `**`
/// crosses segments (`**/` also matches zero directories), `?` matches one
/// byte.
///
/// The matcher is iterative with `O(len(pattern) * len(path))` time and
/// `O(len(path))` memory; the former recursive implementation backtracked
/// exponentially on patterns like `**a**a**a**b` (plan 82 §3 A7).
pub fn glob_match(pattern: &str, path: &str) -> bool {
    let p = pattern.replace('\\', "/").to_lowercase();
    let s = path.replace('\\', "/").to_lowercase();
    glob_rows(p.as_bytes(), s.as_bytes())
}

/// Row-per-pattern-byte dynamic programming over the reachable path offsets.
///
/// `cur[j]` is true when the pattern prefix processed so far matches the
/// first `j` bytes of `s`. Transitions mirror the former recursive matcher
/// exactly:
/// * `**` (a run of two or more `*`) swallows any bytes, including `/`; the
///   following `/` may additionally be skipped so `**/` matches zero
///   directories. That second row is carried in `pending` (a run is followed
///   by at most one such skip, so a single slot is enough).
/// * `*` swallows a run of non-`/` bytes.
/// * `?` consumes one non-`/` byte, any other byte matches itself.
fn glob_rows(p: &[u8], s: &[u8]) -> bool {
    let (pn, sn) = (p.len(), s.len());
    let mut cur: Vec<bool> = vec![false; sn + 1];
    cur[0] = true;
    let mut pending: Option<(usize, Vec<bool>)> = None;
    let mut i = 0usize;
    while i < pn {
        if let Some((at, row)) = pending.take() {
            if at == i {
                for (c, extra) in cur.iter_mut().zip(row.iter()) {
                    *c |= *extra;
                }
            } else {
                pending = Some((at, row));
            }
        }
        if p[i] == b'*' && i + 1 < pn && p[i + 1] == b'*' {
            let mut e = i;
            while e < pn && p[e] == b'*' {
                e += 1;
            }
            // `**/` matches zero directories: the slash after `**` may be
            // skipped, but only while `**` itself consumed nothing (the old
            // recursive matcher tried `rest[1..]` against the whole remaining
            // path). `cur` still is the pre-`**` row, so it is the row to
            // inject at `e + 1`.
            let skip_slash = e < pn && p[e] == b'/';
            if skip_slash {
                pending = Some((e + 1, cur.clone()));
            }
            // `**` reaches every offset at or after the lowest reachable one.
            let mut d: Vec<bool> = vec![false; sn + 1];
            let mut seen = false;
            for j in 0..=sn {
                seen |= cur[j];
                d[j] = seen;
            }
            cur = d;
            i = e;
            continue;
        }
        if p[i] == b'*' {
            let mut next = cur.clone();
            for j in 1..=sn {
                if next[j - 1] && s[j - 1] != b'/' {
                    next[j] = true;
                }
            }
            cur = next;
            i += 1;
            continue;
        }
        let mut next: Vec<bool> = vec![false; sn + 1];
        if p[i] == b'?' {
            for j in 0..sn {
                if cur[j] && s[j] != b'/' {
                    next[j + 1] = true;
                }
            }
        } else {
            let c = p[i];
            for j in 0..sn {
                if cur[j] && s[j] == c {
                    next[j + 1] = true;
                }
            }
        }
        cur = next;
        i += 1;
    }
    if let Some((at, row)) = pending {
        if at == i {
            for (c, extra) in cur.iter_mut().zip(row.iter()) {
                *c |= *extra;
            }
        }
    }
    cur[sn]
}

pub(crate) fn normalize_masks(masks: &[String]) -> Vec<String> {
    masks
        .iter()
        .map(|m| m.replace('\\', "/").trim_start_matches('/').to_string())
        .filter(|m| !m.is_empty())
        .collect()
}

pub(crate) fn is_masked(layer: &Layer, comps: &[String]) -> bool {
    is_private(layer, comps) || is_excluded(layer, comps)
}

pub(crate) fn is_private(layer: &Layer, comps: &[String]) -> bool {
    if comps.is_empty() {
        return false;
    }
    let rel = comps.join("/");
    layer.private_masks.iter().any(|mask| glob_match(mask, &rel))
}

pub(crate) fn is_excluded(layer: &Layer, comps: &[String]) -> bool {
    if comps.is_empty() {
        return false;
    }
    let rel = comps.join("/");
    layer.exclude_masks.iter().any(|mask| glob_match(mask, &rel))
}

pub(crate) enum PrefixLookup {
    Relative(Vec<String>),
    Child(String),
    Outside,
}

pub(crate) fn prefix_relation(layer: &Layer, lookup: &[String]) -> PrefixLookup {
    if layer.virtual_prefix.is_empty() {
        return PrefixLookup::Relative(lookup.to_vec());
    }
    let prefix: Vec<&str> = layer.virtual_prefix.split('/').collect();
    let common = prefix.len().min(lookup.len());
    if !(0..common).all(|i| prefix[i].eq_ignore_ascii_case(&lookup[i])) {
        return PrefixLookup::Outside;
    }
    if lookup.len() >= prefix.len() {
        PrefixLookup::Relative(lookup[prefix.len()..].to_vec())
    } else {
        PrefixLookup::Child(prefix[lookup.len()].to_string())
    }
}

/// Components of `comps` inside the layer root after stripping the layer's
/// `virtual_prefix`; `None` when the path is outside the layer prefix.
pub(crate) fn relative_in_layer(layer: &Layer, comps: &[String]) -> Option<Vec<String>> {
    match prefix_relation(layer, comps) {
        PrefixLookup::Relative(rel) => Some(rel),
        _ => None,
    }
}

/// Case-insensitive directory listing: lowercased component name -> the
/// on-disk spelling to use. Only UTF-8 names are indexed, exactly like
/// [`match_case_insensitive`] (non-UTF-8 entries were ignored there too).
pub(crate) type DirIndex = std::collections::HashMap<String, String>;

/// Lazily caches [`DirIndex`] listings of the physical directories of a lookup
/// (plan 82 §3 A7). Implementations decide on caching/invalidation.
pub(crate) trait DirCache {
    fn dir_index(&mut self, dir: &Path) -> std::sync::Arc<DirIndex>;
}
/// Read one directory into a [`DirIndex`]. When several entries differ only by
/// case, the lexicographically smallest spelling wins (the old scan took the
/// first entry in an unspecified `read_dir` order).
pub(crate) fn read_dir_index(dir: &Path) -> DirIndex {
    let mut index: DirIndex = std::collections::HashMap::new();
    if let Ok(rd) = fs::read_dir(dir) {
        for entry in rd.flatten() {
            let candidate = entry.file_name();
            let Some(name) = candidate.to_str() else {
                continue;
            };
            let key = name.to_lowercase();
            match index.get(&key) {
                Some(existing) if existing.as_str() <= name => {}
                _ => {
                    index.insert(key, name.to_string());
                }
            }
        }
    }
    index
}

/// Resolve `comps` inside a layer root: exact path first (one `exists`), then
/// per-component exact match, then a case-insensitive lookup served from
/// `cache` instead of a fresh `read_dir` scan per component (plan 82 §3 A7).
pub(crate) fn find_in_root_cached(
    root: &Path,
    comps: &[String],
    cache: &mut dyn DirCache,
) -> Option<PathBuf> {
    if comps.is_empty() {
        return root.exists().then(|| root.to_path_buf());
    }
    let mut exact = root.to_path_buf();
    for c in comps {
        exact.push(c);
    }
    if exact.exists() {
        return Some(exact);
    }
    let mut cur = root.to_path_buf();
    for comp in comps {
        let direct = cur.join(comp);
        if direct.exists() {
            cur = direct;
            continue;
        }
        let index = cache.dir_index(&cur);
        match index.get(&comp.to_lowercase()) {
            Some(name) => cur.push(name),
            None => return None,
        }
    }
    Some(cur)
}

fn match_case_insensitive(dir: &Path, name: &str) -> Vec<std::ffi::OsString> {
    let mut matches: Vec<std::ffi::OsString> = Vec::new();
    if let Ok(rd) = fs::read_dir(dir) {
        for entry in rd.flatten() {
            let candidate = entry.file_name();
            if let Some(s) = candidate.to_str() {
                if s.eq_ignore_ascii_case(name) || s.to_lowercase() == name.to_lowercase() {
                    matches.push(candidate);
                }
            }
        }
    }
    matches.sort_by_key(|name| name.to_string_lossy().to_lowercase());
    matches
}

pub(crate) fn find_exact_or_case_insensitive(path: &Path) -> Option<PathBuf> {
    if path.exists() {
        return Some(path.to_path_buf());
    }
    let parent = path.parent()?;
    let name = path.file_name()?.to_str()?;
    if !parent.is_dir() {
        return None;
    }
    match_case_insensitive(parent, name)
        .first()
        .map(|found| parent.join(found))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The former recursive matcher, kept verbatim as the reference oracle of
    /// plan 82 §3 A7: the row-based matcher must accept exactly the same
    /// pattern/path pairs (it is only usable on short inputs).
    fn glob_rec_reference(p: &[u8], s: &[u8]) -> bool {
        if p.is_empty() {
            return s.is_empty();
        }
        if p.len() >= 2 && p[0] == b'*' && p[1] == b'*' {
            let mut rest = &p[2..];
            while rest.first() == Some(&b'*') {
                rest = &rest[1..];
            }
            if rest.first() == Some(&b'/') && glob_rec_reference(&rest[1..], s) {
                return true;
            }
            for i in 0..=s.len() {
                if glob_rec_reference(rest, &s[i..]) {
                    return true;
                }
            }
            return false;
        }
        match p[0] {
            b'*' => {
                let mut i = 0;
                loop {
                    if glob_rec_reference(&p[1..], &s[i..]) {
                        return true;
                    }
                    if i >= s.len() || s[i] == b'/' {
                        return false;
                    }
                    i += 1;
                }
            }
            b'?' => !s.is_empty() && s[0] != b'/' && glob_rec_reference(&p[1..], &s[1..]),
            c => !s.is_empty() && s[0] == c && glob_rec_reference(&p[1..], &s[1..]),
        }
    }

    fn all_strings(alphabet: &[u8], max_len: usize) -> Vec<Vec<u8>> {
        let mut out = vec![Vec::new()];
        let mut frontier: Vec<Vec<u8>> = vec![Vec::new()];
        for _ in 0..max_len {
            let mut next = Vec::new();
            for s in &frontier {
                for &c in alphabet {
                    let mut t = s.clone();
                    t.push(c);
                    next.push(t);
                }
            }
            out.extend(next.iter().cloned());
            frontier = next;
        }
        out
    }

    #[test]
    fn row_matcher_matches_recursive_reference_on_short_inputs() {
        let patterns = all_strings(b"a*?/", 4);
        let paths = all_strings(b"ab/", 5);
        let mut checked = 0usize;
        for p in &patterns {
            for s in &paths {
                assert_eq!(
                    glob_rows(p, s),
                    glob_rec_reference(p, s),
                    "pattern {:?} path {:?}",
                    String::from_utf8_lossy(p),
                    String::from_utf8_lossy(s)
                );
                checked += 1;
            }
        }
        assert!(checked > 50_000, "expected a dense matrix, got {checked}");
    }

    #[test]
    fn row_matcher_matches_recursive_reference_on_random_inputs() {
        struct Lcg(u64);
        impl Lcg {
            fn next(&mut self) -> u64 {
                self.0 = self
                    .0
                    .wrapping_mul(6364136223846793005)
                    .wrapping_add(1442695040888963407);
                self.0 >> 33
            }
        }
        let mut rng = Lcg(0x82_a7);
        let pattern_alphabet = b"ab*?/";
        let path_alphabet = b"abc/";
        for _ in 0..4000 {
            let plen = (rng.next() % 10) as usize;
            let slen = (rng.next() % 12) as usize;
            let p: Vec<u8> = (0..plen)
                .map(|_| pattern_alphabet[(rng.next() as usize) % pattern_alphabet.len()])
                .collect();
            let s: Vec<u8> = (0..slen)
                .map(|_| path_alphabet[(rng.next() as usize) % path_alphabet.len()])
                .collect();
            assert_eq!(
                glob_rows(&p, &s),
                glob_rec_reference(&p, &s),
                "pattern {:?} path {:?}",
                String::from_utf8_lossy(&p),
                String::from_utf8_lossy(&s)
            );
        }
    }

    #[test]
    fn pathological_star_pattern_stays_linear() {
        // The recursive matcher backtracks exponentially on this input; the
        // row-based matcher finishes in `O(len(pattern) * len(path))`.
        let mut pattern = String::new();
        for _ in 0..12 {
            pattern.push_str("**a");
        }
        pattern.push_str("**b");
        let path = "a".repeat(64);
        assert!(!glob_match(&pattern, &path));
        assert!(glob_match(&pattern, &format!("{path}b")));
    }
}
