//! X-Ray virtual file system facade of the Lua shim (plan 50 §6.3/§6.5/§10, W1).
//!
//! Serves three X-Ray surfaces over one path model:
//!
//! | Surface | Lua | Backed by |
//! |---|---|---|
//! | `getFS()` / `FS` | `update_path`, `exist`, `physical_path`, `file_copy`, `file_delete`, `file_list_open(_ex)`, `path_exist`, `rescan_path` | [`XrayVfs`] |
//! | `lfs` | `dir`, `attributes`, `currentdir`, `mkdir`, `touch`, `remove`, `rmdir` | [`XrayVfs`] |
//! | `ini_file` / `system_ini` | reads and writes of `.ltx` files | [`XrayVfs::read_loc`] / [`XrayVfs::write_loc`] |
//!
//! # Path model
//!
//! Virtual paths are `/`-separated and relative to the `gamedata` root (the
//! same convention as the asset layer). [`XrayVfs::resolve`] maps a path to a
//! [`Location`]:
//!
//! * `appdata/...` (also `configs/appdata/...`, what `ini_file_ex` builds from
//!   `update_path("$app_data_root$", name) .. name` with a leading
//!   `$game_config$` prefix) — the `appdata` overlay (`<write root>/...`);
//! * `configs/...`, `gamedata/configs/...` and bare GW config names
//!   (`system.ltx`, `misc/trade/x.ltx`) — `gamedata/configs`;
//! * `gamedata/...` (outside `configs`) and bare paths whose first component is
//!   a `gamedata` top-level directory (`scripts`, `levels`, `textures`, ...)
//!   that are not configs — any other game file, read-only;
//! * `$alias$/rel` — the alias table ([`ALIASES`]) resolves to one of the above.
//!
//! `..`, absolute paths, drive prefixes, NUL and empty names are rejected.
//!
//! # Writes
//!
//! `configs/...` writes follow [`LtxSaveMode`] (plan 50 §10 п.7):
//! [`LtxSaveMode::GamedataConfigs`] (the default, as GW), [`LtxSaveMode::AppData`]
//! (the overlay only) or [`LtxSaveMode::Both`]; `appdata/...` always writes the
//! overlay; other game files are read-only. Reads check the overlay first, then
//! the game tree, so a write is visible immediately (`AssetRoot` does not cache).
//! The write targets are `gwe-assets` (`AppDataTarget` / `GamedataConfigsTarget` /
//! `LtxSaveTarget`): atomic temp+rename, 8 MiB cap, path safety.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::UNIX_EPOCH;

use gwe_assets::{
    AppDataTarget, AssetRoot, GamedataConfigsTarget, LtxSaveMode, LtxSaveTarget, LtxWriteTarget,
};

/// `FS.FS_ListFiles`: list files.
pub(crate) const FS_LIST_FILES: i64 = 1;
/// `FS.FS_ListFolders`: list directories.
pub(crate) const FS_LIST_FOLDERS: i64 = 2;
/// `FS.FS_ClampExt`: strip the extension from listed names.
pub(crate) const FS_CLAMP_EXT: i64 = 4;
/// `FS.FS_RootOnly`: do not descend into sub-directories.
pub(crate) const FS_ROOT_ONLY: i64 = 8;

/// X-Ray path aliases (the `update_path(alias, rel)` table): alias → virtual
/// prefix. `$game_config$` is `gamedata/configs` (GW `ini_file` paths are
/// relative to it), `$app_data_root$` / `$game_saves$` are the writable overlay.
pub(crate) const ALIASES: &[(&str, &str)] = &[
    ("$game_config$", "configs/"),
    ("$game_data$", ""),
    ("$app_data_root$", "appdata/"),
    ("$game_saves$", "appdata/saves/"),
    ("$logs$", "appdata/logs/"),
    ("$game_sounds$", "sounds/"),
    ("$game_textures$", "textures/"),
    ("$textures_ui$", "textures/ui/"),
    ("$game_anims$", "anims/"),
    ("$game_scripts$", "scripts/"),
    ("$game_meshes$", "meshes/"),
    ("$game_levels$", "levels/"),
    ("$game_ai$", "ai/"),
    ("$game_spawns$", "spawns/"),
];

/// Top-level `gamedata` directories of the GlobalWar tree: a bare path that
/// starts with one of them (and is not a config) is a game file, not a config.
const ASSET_DIRS: &[&str] = &[
    "ai", "anims", "fonts", "helpers", "levels", "meshes", "objects", "scripts", "shaders",
    "sounds", "spawns", "textures", "tools",
];

/// Where a virtual path lives.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Root {
    /// `gamedata/configs` (writable through the save mode).
    Config,
    /// Any other `gamedata` file (read-only).
    Asset,
    /// The `appdata` overlay (`<write root>`).
    AppData,
}

/// A resolved virtual path: the tree and the path relative to it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Location {
    /// Tree the path lives in.
    pub root: Root,
    /// Path relative to the tree root, `/`-separated.
    pub rel: String,
}

impl Location {
    /// Canonical virtual key (`configs/...`, `appdata/...`, `scripts/...`).
    pub fn key(&self) -> String {
        match self.root {
            Root::Config => format!("configs/{}", self.rel),
            Root::Asset => self.rel.clone(),
            Root::AppData => format!("appdata/{}", self.rel),
        }
    }
}

/// A directory entry of the merged view (overlay + game tree).
#[derive(Clone, Debug)]
pub(crate) struct Entry {
    /// Name relative to the listed directory (`\`-separated when nested).
    pub name: String,
    /// Size in bytes (0 for directories).
    pub size: u64,
    /// Modification time, seconds since the Unix epoch (0 when unknown).
    pub modif: i64,
}

/// Metadata of a virtual file or directory.
#[derive(Clone, Debug)]
pub(crate) struct Stat {
    /// `"file"` or `"directory"`.
    pub mode: &'static str,
    /// Size in bytes.
    pub size: u64,
    /// Modification time, seconds since the Unix epoch.
    pub modif: i64,
}

/// Shared X-Ray virtual file system (one per VM with the shim installed).
#[derive(Clone)]
pub(crate) struct XrayVfs {
    inner: Arc<VfsInner>,
}

struct VfsInner {
    assets: AssetRoot,
    write_root: Option<PathBuf>,
    game_root: PathBuf,
    mode: LtxSaveMode,
}

/// Case-insensitive alias lookup.
fn alias_prefix(alias: &str) -> Option<&'static str> {
    let lower = alias.trim().to_ascii_lowercase();
    ALIASES
        .iter()
        .find(|(name, _)| *name == lower)
        .map(|(_, prefix)| *prefix)
}

/// Normalises the relative part of `update_path(alias, rel)`: `/` separators,
/// no leading separator, no empty or `.` components.
fn normalize_rel(rel: &str) -> String {
    rel.replace('\\', "/")
        .split('/')
        .filter(|c| !c.is_empty() && *c != ".")
        .collect::<Vec<_>>()
        .join("/")
}

fn is_asset_dir(first: &str) -> bool {
    ASSET_DIRS.iter().any(|d| d.eq_ignore_ascii_case(first))
}

/// Wildcard match (`*` crosses `/` and `\`, `?` is one character),
/// case-insensitive, as the engine's `PatternMatch`.
fn wildcard_match(pattern: &str, text: &str) -> bool {
    let p: Vec<char> = pattern.to_ascii_lowercase().chars().collect();
    let t: Vec<char> = text.to_ascii_lowercase().chars().collect();
    let mut dp = vec![vec![false; t.len() + 1]; p.len() + 1];
    dp[0][0] = true;
    for i in 0..p.len() {
        if p[i] == '*' && dp[i][0] {
            dp[i + 1][0] = true;
        }
    }
    for i in 1..=p.len() {
        for j in 1..=t.len() {
            dp[i][j] = match p[i - 1] {
                '*' => dp[i - 1][j] || dp[i][j - 1],
                '?' => dp[i - 1][j - 1],
                c => dp[i - 1][j - 1] && c == t[j - 1],
            };
        }
    }
    dp[p.len()][t.len()]
}

fn mask_matches(masks: &[String], name: &str) -> bool {
    if masks.is_empty() {
        return true;
    }
    let unified = name.replace('\\', "/");
    let base = unified.rsplit('/').next().unwrap_or(&unified);
    masks
        .iter()
        .any(|m| wildcard_match(m, &unified) || wildcard_match(m, base))
}

fn unix_secs(time: std::io::Result<std::time::SystemTime>) -> i64 {
    time.ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

impl XrayVfs {
    /// Creates the file system over `assets`; `write_root` is the `appdata`
    /// directory of the overlay (`None` = overlay writes are disabled),
    /// `game_root` the root handed to [`crate::LuaApi::open`] (the game
    /// directory or its `gamedata`), `mode` where config writes go.
    pub fn new(
        assets: AssetRoot,
        write_root: Option<PathBuf>,
        game_root: PathBuf,
        mode: LtxSaveMode,
    ) -> Self {
        Self {
            inner: Arc::new(VfsInner {
                assets,
                write_root,
                game_root,
                mode,
            }),
        }
    }

    /// `update_path(alias, rel)`: the virtual path of `rel` under `alias`
    /// (`$game_config$` → `configs/`; an empty `rel` keeps the trailing `/`).
    /// Unknown aliases are joined literally with a warning.
    pub fn update_path(&self, alias: &str, rel: &str) -> String {
        let rel = normalize_rel(rel);
        match alias_prefix(alias) {
            Some(prefix) => {
                if rel.is_empty() {
                    prefix.to_owned()
                } else {
                    format!("{prefix}{rel}")
                }
            }
            None => {
                let base = alias.replace('\\', "/");
                let base = base.trim_end_matches('/');
                if rel.is_empty() {
                    format!("{base}/")
                } else {
                    format!("{base}/{rel}")
                }
            }
        }
    }

    /// Resolves a directory path for listing / `lfs`: a bare path whose first
    /// component is a `gamedata` top-level directory names that game directory
    /// (`lfs.dir("scripts")` is `gamedata/scripts`, not `configs/scripts`).
    pub fn resolve_dir(&self, path: &str) -> Result<Location, String> {
        if let Ok(comps) = AssetRoot::normalize(path) {
            if let Some(first) = comps.first() {
                let lower = first.to_ascii_lowercase();
                if !lower.starts_with('$') && is_asset_dir(&lower) {
                    return Ok(Location {
                        root: Root::Asset,
                        rel: comps.join("/"),
                    });
                }
            }
        }
        self.resolve(path)
    }

    /// Resolves a virtual path (see the module documentation). A directory
    /// root (`configs`, `appdata`, `$game_config$`, `$game_data$`) resolves to
    /// a location with an empty `rel`; file operations reject it themselves.
    pub fn resolve(&self, path: &str) -> Result<Location, String> {
        let comps = AssetRoot::normalize(path).map_err(|e| e.to_string())?;
        if comps.is_empty() {
            return Ok(Location {
                root: Root::Asset,
                rel: String::new(),
            });
        }
        let first = comps[0].to_ascii_lowercase();
        if first.starts_with('$') {
            let Some(prefix) = alias_prefix(&comps[0]) else {
                return Err(format!("'{path}': unknown file system alias '{}'", comps[0]));
            };
            let joined = if comps.len() > 1 {
                format!("{prefix}{}", comps[1..].join("/"))
            } else {
                prefix.to_owned()
            };
            return self.resolve(&joined);
        }
        let rest = |from: usize| comps[from..].join("/");
        let root_of = |root: Root, rel: String| Ok(Location { root, rel });
        match first.as_str() {
            "appdata" => root_of(Root::AppData, rest(1)),
            "configs" => {
                if comps.len() >= 2 && comps[1].eq_ignore_ascii_case("appdata") {
                    root_of(Root::AppData, rest(2))
                } else {
                    root_of(Root::Config, rest(1))
                }
            }
            "gamedata" => match comps.get(1).map(|c| c.to_ascii_lowercase()) {
                Some(second) if second == "configs" => root_of(Root::Config, rest(2)),
                Some(second) if second == "appdata" => root_of(Root::AppData, rest(2)),
                Some(_) => root_of(Root::Asset, rest(1)),
                None => root_of(Root::Asset, String::new()),
            },
            _ => {
                // A bare GW path: a config name (relative to `$game_config$`)
                // unless it names a game file of a `gamedata` top-level dir.
                let rel = rest(0);
                let config = Location {
                    root: Root::Config,
                    rel: rel.clone(),
                };
                if self.exists_loc(&config) {
                    return Ok(config);
                }
                if is_asset_dir(&first) {
                    return root_of(Root::Asset, rel);
                }
                Ok(config)
            }
        }
    }
    /// Overlay path of a location (`None` without a write root or for assets).
    pub(crate) fn overlay_path(&self, loc: &Location) -> Option<PathBuf> {
        let root = self.inner.write_root.as_ref()?;
        match loc.root {
            Root::AppData => Some(join_rel(root, &loc.rel)),
            Root::Config => Some(join_rel(&root.join("configs"), &loc.rel)),
            Root::Asset => None,
        }
    }

    /// Game tree path of a location (`None` for the overlay).
    fn game_path(&self, loc: &Location) -> Option<Result<PathBuf, String>> {
        match loc.root {
            Root::AppData => None,
            Root::Config => Some(
                self.inner
                    .assets
                    .find(&format!("configs/{}", loc.rel))
                    .map_err(|e| e.to_string()),
            ),
            Root::Asset => Some(self.inner.assets.find(&loc.rel).map_err(|e| e.to_string())),
        }
    }

    /// Whether a file or directory exists at `loc` (overlay first).
    pub fn exists_loc(&self, loc: &Location) -> bool {
        if let Some(path) = self.overlay_path(loc) {
            if path.exists() {
                return true;
            }
        }
        matches!(self.game_path(loc), Some(Ok(path)) if path.exists())
    }

    /// Whether `loc` is a directory.
    pub fn is_dir_loc(&self, loc: &Location) -> bool {
        if let Some(path) = self.overlay_path(loc) {
            if path.is_dir() {
                return true;
            }
        }
        matches!(self.game_path(loc), Some(Ok(path)) if path.is_dir())
    }

    /// Whether a file or directory exists at `path` (alias-resolved).
    pub fn exists(&self, path: &str) -> bool {
        match self.resolve(path) {
            Ok(loc) => self.exists_loc(&loc),
            Err(_) => false,
        }
    }

    /// Reads the bytes of `loc`: the overlay copy first, then the game tree.
    pub fn read_loc(&self, loc: &Location) -> Option<Vec<u8>> {
        if let Some(path) = self.overlay_path(loc) {
            if path.is_file() {
                return std::fs::read(&path).ok();
            }
        }
        match loc.root {
            Root::Config => self.inner.assets.read(&format!("configs/{}", loc.rel)).ok(),
            Root::Asset => self.inner.assets.read(&loc.rel).ok(),
            Root::AppData => None,
        }
    }

    /// Virtual directory of `loc` (the base of `#include` directives).
    fn base_dir(loc: &Location) -> String {
        let key = loc.key();
        match key.rfind('/') {
            Some(pos) => key[..pos].to_owned(),
            None => String::new(),
        }
    }

    /// Parses `text` as the content of `loc`, resolving `#include` against the
    /// game tree (as `CInifile::Load` does).
    pub fn parse_document(&self, text: &str, loc: &Location) -> gwe_assets::LtxDocument {
        gwe_assets::LtxDocument::parse_with_root(text, &self.inner.assets, &Self::base_dir(loc))
    }

    /// Parses LTX text of an in-memory document (`create_ini_file`): includes
    /// are resolved relative to `$game_config$` (as the engine does).
    pub fn parse_config_text(&self, text: &str) -> gwe_assets::LtxDocument {
        gwe_assets::LtxDocument::parse_with_root(text, &self.inner.assets, "configs")
    }

    /// Reads and parses the file at `loc` (overlay first; `#include` resolved).
    pub fn read_document(&self, loc: &Location) -> gwe_assets::LtxDocument {
        match self.read_loc(loc) {
            Some(bytes) => {
                let (text, _) = gwe_assets::decode_ltx_bytes(&bytes);
                self.parse_document(&text, loc)
            }
            None => gwe_assets::LtxDocument::default(),
        }
    }

    /// Writes `bytes` to `loc` following the save mode (see the module docs).
    pub fn write_loc(&self, loc: &Location, bytes: &[u8]) -> Result<(), String> {
        match loc.root {
            Root::AppData => self.write_overlay(&loc.rel, bytes),
            Root::Config => {
                let vpath = format!("configs/{}", loc.rel);
                match self.inner.mode {
                    LtxSaveMode::AppData => self.write_overlay(&vpath, bytes),
                    LtxSaveMode::GamedataConfigs => self.write_gamedata(&vpath, bytes),
                    LtxSaveMode::Both => {
                        let Some(appdata) = self.inner.write_root.clone() else {
                            return Err(overlay_missing(&vpath));
                        };
                        let target =
                            LtxSaveTarget::new(appdata, self.inner.game_root.clone(), LtxSaveMode::Both)
                                .map_err(|e| e.to_string())?;
                        target.write(&vpath, bytes).map_err(|e| e.to_string())
                    }
                }
            }
            Root::Asset => Err(format!(
                "'{}' is read-only: only configs/... and appdata/... are writable",
                loc.key()
            )),
        }
    }

    /// Writes `bytes` straight into the concrete tree the location names,
    /// ignoring the save mode (`save_as_direct`): configs → `gamedata/configs`,
    /// appdata → the overlay.
    pub fn write_loc_direct(&self, loc: &Location, bytes: &[u8]) -> Result<(), String> {
        match loc.root {
            Root::AppData => self.write_overlay(&loc.rel, bytes),
            Root::Config => self.write_gamedata(&format!("configs/{}", loc.rel), bytes),
            Root::Asset => Err(format!(
                "'{}' is read-only: only configs/... and appdata/... are writable",
                loc.key()
            )),
        }
    }

    fn write_overlay(&self, rel: &str, bytes: &[u8]) -> Result<(), String> {
        let Some(root) = self.inner.write_root.clone() else {
            return Err(overlay_missing(rel));
        };
        let target = AppDataTarget::new(root).map_err(|e| e.to_string())?;
        target.write(rel, bytes).map_err(|e| e.to_string())
    }

    fn write_gamedata(&self, vpath: &str, bytes: &[u8]) -> Result<(), String> {
        let target =
            GamedataConfigsTarget::new(self.inner.game_root.clone()).map_err(|e| e.to_string())?;
        target.write(vpath, bytes).map_err(|e| e.to_string())
    }

    /// Deletes the file at `loc`: the overlay copy always, the game file when
    /// the save mode allows writing `gamedata/configs`. Returns whether
    /// something was removed.
    pub fn delete_loc(&self, loc: &Location) -> Result<bool, String> {
        let mut removed = false;
        if let Some(path) = self.overlay_path(loc) {
            if path.is_file() {
                std::fs::remove_file(&path).map_err(|e| format!("cannot delete '{}': {e}", loc.key()))?;
                removed = true;
            }
        }
        if loc.root == Root::Config && self.inner.mode != LtxSaveMode::AppData {
            if let Ok(target) = GamedataConfigsTarget::new(self.inner.game_root.clone()) {
                if let Ok(path) = target.resolve(&format!("configs/{}", loc.rel)) {
                    if path.is_file() {
                        std::fs::remove_file(&path)
                            .map_err(|e| format!("cannot delete '{}': {e}", loc.key()))?;
                        removed = true;
                    }
                }
            }
        }
        if loc.root == Root::Asset {
            return Err(format!("'{}' is read-only: cannot delete", loc.key()));
        }
        Ok(removed)
    }

    /// Copies `src` to `dst` (both alias-resolved); the write follows the save
    /// mode of `dst`.
    pub fn copy(&self, src: &str, dst: &str) -> Result<(), String> {
        let from = self.resolve(src)?;
        let Some(bytes) = self.read_loc(&from) else {
            return Err(format!("'{src}' not found"));
        };
        let to = self.resolve(dst)?;
        self.write_loc(&to, &bytes)
    }

    /// Metadata of `loc` (overlay first, then the game tree).
    pub fn stat_loc(&self, loc: &Location) -> Option<Stat> {
        let meta_of = |path: &Path| -> Option<Stat> {
            let meta = std::fs::metadata(path).ok()?;
            Some(Stat {
                mode: if meta.is_dir() { "directory" } else { "file" },
                size: if meta.is_dir() { 0 } else { meta.len() },
                modif: unix_secs(meta.modified()),
            })
        };
        if let Some(path) = self.overlay_path(loc) {
            if let Some(stat) = meta_of(&path) {
                return Some(stat);
            }
        }
        match self.game_path(loc) {
            Some(Ok(path)) => meta_of(&path),
            _ => None,
        }
    }

    /// Directory entries of `loc` (merged overlay + game tree, sorted, names
    /// unique case-insensitively; directories carry no trailing `/`).
    fn entries_of(&self, loc: &Location) -> Vec<(String, bool)> {
        let mut seen: Vec<(String, bool)> = Vec::new();
        let mut push = |name: String, is_dir: bool| {
            let key = name.to_ascii_lowercase();
            if !seen.iter().any(|(n, _)| n.eq_ignore_ascii_case(&key)) {
                seen.push((name, is_dir));
            }
        };
        if let Some(path) = self.overlay_path(loc) {
            if let Ok(rd) = std::fs::read_dir(&path) {
                for entry in rd.flatten() {
                    let is_dir = entry.file_type().map(|t| t.is_dir()).unwrap_or(false);
                    push(entry.file_name().to_string_lossy().into_owned(), is_dir);
                }
            }
        }
        let asset_dir = match loc.root {
            Root::Config => Some(format!("configs/{}", loc.rel)),
            Root::Asset => Some(loc.rel.clone()),
            Root::AppData => None,
        };
        if let Some(dir) = asset_dir {
            let listing = if dir.is_empty() {
                self.inner.assets.list_dir("")
            } else {
                self.inner.assets.list_dir(&dir)
            };
            if let Ok(entries) = listing {
                for entry in entries {
                    match entry.strip_suffix('/') {
                        Some(name) => push(name.to_owned(), true),
                        None => push(entry, false),
                    }
                }
            }
        }
        seen.sort_by(|a, b| a.0.to_ascii_lowercase().cmp(&b.0.to_ascii_lowercase()).then(a.0.cmp(&b.0)));
        seen
    }

    /// Entries of the virtual directory at `path` (names; directories without
    /// a trailing `/`). `"."` / `""` list the `gamedata` root.
    pub fn list(&self, path: &str) -> Result<Vec<String>, String> {
        let trimmed = path.trim();
        let loc = if trimmed.is_empty() || trimmed == "." || trimmed == "./" || trimmed == "/" {
            Location {
                root: Root::Asset,
                rel: String::new(),
            }
        } else {
            self.resolve_dir(trimmed)?
        };
        if !self.is_dir_loc(&loc) {
            return Err(format!("'{path}': no such directory"));
        }
        let mut names: Vec<String> = self.entries_of(&loc).into_iter().map(|(n, _)| n).collect();
        if loc.rel.is_empty() && loc.root == Root::Asset {
            // The overlay root is visible as `appdata/`.
            if self.inner.write_root.is_some() && !names.iter().any(|n| n.eq_ignore_ascii_case("appdata")) {
                names.push("appdata".to_owned());
            }
            names.sort_by(|a, b| a.to_ascii_lowercase().cmp(&b.to_ascii_lowercase()).then(a.cmp(b)));
        }
        Ok(names)
    }

    /// `file_list_open_ex` / `file_list_open`: entries under `path` filtered by
    /// the `FS_List*` flags and the comma-separated `mask` (`*`/`?`).
    pub fn list_ex(&self, path: &str, flags: i64, mask: &str) -> Result<Vec<Entry>, String> {
        let trimmed = path.trim();
        let loc = if trimmed.is_empty() || trimmed == "." || trimmed == "./" || trimmed == "/" {
            Location {
                root: Root::Asset,
                rel: String::new(),
            }
        } else {
            self.resolve_dir(trimmed)?
        };
        if !self.is_dir_loc(&loc) {
            return Err(format!("'{path}': no such directory"));
        }
        let masks: Vec<String> = mask
            .split(',')
            .map(|m| m.trim().to_ascii_lowercase())
            .filter(|m| !m.is_empty())
            .collect();
        let want_files = flags & FS_LIST_FILES != 0 || flags & FS_LIST_FOLDERS == 0;
        let want_dirs = flags & FS_LIST_FOLDERS != 0;
        let root_only = flags & FS_ROOT_ONLY != 0;
        let clamp = flags & FS_CLAMP_EXT != 0;
        let mut out = Vec::new();
        self.walk(&loc, "", want_files, want_dirs, root_only, clamp, &masks, &mut out);
        Ok(out)
    }

    #[allow(clippy::too_many_arguments)]
    fn walk(
        &self,
        dir: &Location,
        prefix: &str,
        want_files: bool,
        want_dirs: bool,
        root_only: bool,
        clamp: bool,
        masks: &[String],
        out: &mut Vec<Entry>,
    ) {
        for (name, is_dir) in self.entries_of(dir) {
            let rel = if prefix.is_empty() {
                name.clone()
            } else {
                format!("{prefix}\\{name}")
            };
            let child = Location {
                root: dir.root,
                rel: if dir.rel.is_empty() {
                    name.clone()
                } else {
                    format!("{}/{name}", dir.rel)
                },
            };
            let stat = self.stat_loc(&child);
            if is_dir {
                if want_dirs && mask_matches(masks, &rel) {
                    out.push(Entry {
                        name: rel.clone(),
                        size: 0,
                        modif: stat.as_ref().map(|s| s.modif).unwrap_or(0),
                    });
                }
                if !root_only {
                    self.walk(&child, &rel, want_files, want_dirs, root_only, clamp, masks, out);
                }
            } else if want_files && mask_matches(masks, &rel) {
                let shown = if clamp {
                    match rel.rfind('.') {
                        Some(dot) if dot > rel.rfind('\\').map(|i| i + 1).unwrap_or(0) => {
                            rel[..dot].to_owned()
                        }
                        _ => rel.clone(),
                    }
                } else {
                    rel.clone()
                };
                out.push(Entry {
                    name: shown,
                    size: stat.as_ref().map(|s| s.size).unwrap_or(0),
                    modif: stat.as_ref().map(|s| s.modif).unwrap_or(0),
                });
            }
        }
    }
}

fn join_rel(root: &Path, rel: &str) -> PathBuf {
    let mut path = root.to_path_buf();
    for comp in rel.split('/').filter(|c| !c.is_empty()) {
        path.push(comp);
    }
    path
}

fn overlay_missing(path: &str) -> String {
    format!("'{path}' is not writable: the appdata overlay is not configured")
}

