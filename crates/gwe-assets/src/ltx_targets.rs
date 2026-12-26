//! On-disk and in-memory destinations of an LTX write (plan 50 §4.4, §10 п.7).
//!
//! * [`MemorySink`] — in-memory sink for tests and `create_ini_file`;
//! * [`AppDataTarget`] — the writable `appdata` overlay;
//! * [`GamedataConfigsTarget`] — the game's own `gamedata/configs` tree, as
//!   the GW scripts write it (the explicit opt-in to write inside `gamedata`);
//! * [`LtxSaveMode`] / [`LtxSaveTarget`] — explicit choice between the
//!   overlay, `gamedata/configs` or both.
//!
//! All types are re-exported from [`crate::ltx_write`] (and from the crate
//! root), so `gwe_assets::ltx_write::*` keeps its public API unchanged.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;

use crate::layers::validate_scope_id;
use crate::ltx_write::{
    normalize_write_path, LtxWriteError, LtxWriteTarget, MAX_LTX_WRITE_BYTES,
};
use crate::vfs::AssetRoot;

/// In-memory write target: keeps written files in a map keyed by the
/// normalised virtual path (tests, `create_ini_file`, dry runs).
#[derive(Debug, Default)]
pub struct MemorySink {
    files: Mutex<BTreeMap<String, Vec<u8>>>,
}

impl MemorySink {
    /// An empty sink.
    pub fn new() -> Self {
        Self::default()
    }

    /// Bytes written to `vpath`, if any.
    pub fn get(&self, vpath: &str) -> Option<Vec<u8>> {
        let key = AssetRoot::normalize(vpath).ok()?.join("/");
        self.files.lock().unwrap_or_else(|e| e.into_inner()).get(&key).cloned()
    }

    /// Text written to `vpath` (decoded like the reader, see
    /// [`crate::decode_text`]).
    pub fn get_text(&self, vpath: &str) -> Option<String> {
        self.get(vpath).map(|b| crate::decode_text(&b))
    }

    /// Whether anything was written to `vpath`.
    pub fn contains(&self, vpath: &str) -> bool {
        let Ok(comps) = AssetRoot::normalize(vpath) else {
            return false;
        };
        self.files
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .contains_key(&comps.join("/"))
    }

    /// Normalised paths of every written file, sorted.
    pub fn paths(&self) -> Vec<String> {
        self.files
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .keys()
            .cloned()
            .collect()
    }

    /// Number of files written.
    pub fn len(&self) -> usize {
        self.files.lock().unwrap_or_else(|e| e.into_inner()).len()
    }

    /// Whether nothing was written yet.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

impl LtxWriteTarget for MemorySink {
    fn label(&self) -> String {
        "memory".to_string()
    }

    fn write(&self, vpath: &str, bytes: &[u8]) -> Result<(), LtxWriteError> {
        let key = normalize_write_path(vpath)?.join("/");
        if bytes.len() > MAX_LTX_WRITE_BYTES {
            return Err(LtxWriteError::TooLarge {
                size: bytes.len(),
                limit: MAX_LTX_WRITE_BYTES,
            });
        }
        self.files
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(key, bytes.to_vec());
        Ok(())
    }
}

/// Writable `appdata` overlay: the on-disk overlay target for LTX saves.
///
/// Virtual paths are mapped inside the overlay root:
///
/// | virtual path | physical path |
/// |---|---|
/// | `configs/x.ltx` | `<root>/configs/x.ltx` |
/// | `$profile$/configs/x.ltx` | `<root>/configs/x.ltx` |
/// | `$addon_data$/<id>/x.ltx` | `<root>/addons/<id>/x.ltx` |
///
/// `$addon$`/`$game_config$`/any other `$alias$` and anything starting with a
/// `gamedata` component are rejected, as is a root that *is* a `gamedata`
/// directory. Writes are atomic: the bytes go to a temporary file next to the
/// destination and are renamed over it, so a failed save never truncates the
/// previous file.
#[derive(Debug, Clone)]
pub struct AppDataTarget {
    root: PathBuf,
}

impl AppDataTarget {
    /// Open a writable overlay root (the directory is created on demand).
    ///
    /// A root whose last path component is `gamedata` is refused: the game
    /// data tree is read-only.
    pub fn new(root: impl Into<PathBuf>) -> Result<Self, LtxWriteError> {
        let root = root.into();
        let last = root
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or_default();
        if last.eq_ignore_ascii_case("gamedata") {
            return Err(LtxWriteError::InvalidPath {
                path: root.display().to_string(),
                reason: "the gamedata tree is read-only, use an appdata overlay root".to_owned(),
            });
        }
        Ok(Self { root })
    }

    /// The overlay root on disk.
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Physical path of `vpath` inside the overlay (no I/O, no directory
    /// creation).
    pub fn resolve(&self, vpath: &str) -> Result<PathBuf, LtxWriteError> {
        let comps = normalize_write_path(vpath)?;
        let first = comps[0].as_str();
        let rel: Vec<String> = match first {
            "$profile$" => comps[1..].to_vec(),
            "$addon_data$" => {
                let id = comps.get(1).ok_or_else(|| LtxWriteError::InvalidPath {
                    path: vpath.to_owned(),
                    reason: "$addon_data$ requires an addon id".to_owned(),
                })?;
                validate_scope_id(id, "addon data").map_err(|e| LtxWriteError::InvalidPath {
                    path: vpath.to_owned(),
                    reason: e.to_string(),
                })?;
                let mut out = vec!["addons".to_owned(), id.clone()];
                out.extend_from_slice(&comps[2..]);
                out
            }
            "$addon$" => {
                return Err(LtxWriteError::InvalidPath {
                    path: vpath.to_owned(),
                    reason: "addon content is read-only".to_owned(),
                })
            }
            other if other.starts_with('$') => {
                return Err(LtxWriteError::InvalidPath {
                    path: vpath.to_owned(),
                    reason: format!("alias '{other}' is not writable (resolve it to a virtual path)"),
                })
            }
            other if other.eq_ignore_ascii_case("gamedata") => {
                return Err(LtxWriteError::InvalidPath {
                    path: vpath.to_owned(),
                    reason: "the gamedata tree is read-only".to_owned(),
                })
            }
            _ => comps.clone(),
        };
        if rel.is_empty() || rel.iter().all(|c| c.is_empty()) {
            return Err(LtxWriteError::InvalidPath {
                path: vpath.to_owned(),
                reason: "a file name is required".to_owned(),
            });
        }
        let mut path = self.root.clone();
        for c in rel {
            path.push(c);
        }
        Ok(path)
    }
}

impl LtxWriteTarget for AppDataTarget {
    fn label(&self) -> String {
        format!("appdata:{}", self.root.display())
    }

    fn write(&self, vpath: &str, bytes: &[u8]) -> Result<(), LtxWriteError> {
        if bytes.len() > MAX_LTX_WRITE_BYTES {
            return Err(LtxWriteError::TooLarge {
                size: bytes.len(),
                limit: MAX_LTX_WRITE_BYTES,
            });
        }
        let path = self.resolve(vpath)?;
        write_atomic(&path, bytes)
    }
}

/// Build an [`LtxWriteError::Io`] with the physical path attached.
fn io_error(path: &Path, source: std::io::Error) -> LtxWriteError {
    LtxWriteError::Io {
        path: path.display().to_string(),
        source,
    }
}

/// Write `bytes` atomically: a temporary file next to `path`, then a rename
/// over the destination. A failed write removes the temporary file and never
/// truncates the previous file.
fn write_atomic(path: &Path, bytes: &[u8]) -> Result<(), LtxWriteError> {
    static SEQ: AtomicU64 = AtomicU64::new(0);
    let io_err = |e: std::io::Error| io_error(path, e);
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(io_err)?;
    }
    let seq = SEQ.fetch_add(1, Ordering::Relaxed);
    let mut tmp_name = path.file_name().unwrap_or_default().to_os_string();
    tmp_name.push(format!(".tmp-{}-{}", std::process::id(), seq));
    let tmp = path.with_file_name(tmp_name);
    if let Err(e) = fs::write(&tmp, bytes) {
        let _ = fs::remove_file(&tmp);
        return Err(io_err(e));
    }
    if let Err(e) = fs::rename(&tmp, path) {
        let _ = fs::remove_file(&tmp);
        return Err(io_err(e));
    }
    Ok(())
}

/// Check one path component of a `gamedata/configs` write.
///
/// Rejects characters Windows cannot store in a file name (including `:`,
/// which would open an alternate data stream), trailing dots/spaces (silently
/// stripped by Windows, so they would alias another file) and reserved device
/// names (`CON`, `NUL`, `COM1`, ...).
fn validate_gamedata_component(comp: &str, vpath: &str) -> Result<(), LtxWriteError> {
    let invalid = |reason: String| LtxWriteError::InvalidPath {
        path: vpath.to_owned(),
        reason,
    };
    if comp.is_empty() {
        return Err(invalid("empty path component".to_owned()));
    }
    let bad_char = comp
        .chars()
        .any(|c| (c as u32) < 0x20 || matches!(c, '<' | '>' | ':' | '"' | '|' | '?' | '*'));
    if bad_char {
        return Err(invalid(format!(
            "component '{comp}' contains a character that is not allowed in a file name"
        )));
    }
    if comp.ends_with('.') || comp.ends_with(' ') {
        return Err(invalid(format!(
            "component '{comp}' ends with a dot or a space"
        )));
    }
    let stem = comp.split('.').next().unwrap_or(comp).to_ascii_uppercase();
    let reserved = matches!(stem.as_str(), "CON" | "PRN" | "AUX" | "NUL")
        || (stem.len() == 4
            && (stem.starts_with("COM") || stem.starts_with("LPT"))
            && stem.as_bytes()[3].is_ascii_digit()
            && stem.as_bytes()[3] != b'0');
    if reserved {
        return Err(invalid(format!(
            "component '{comp}' is a reserved device name"
        )));
    }
    Ok(())
}

/// Writable `gamedata/configs` tree: saves go next to the game configs, as the
/// original GW scripts do (`ini_file:save_as("system.ltx")`).
///
/// This is the explicit opt-in to write inside `gamedata` (plan 50 §10 п.7);
/// nothing outside `<root>/gamedata/configs` is ever written. `root` is the
/// game install directory (the one containing `gamedata/`, e.g.
/// `D:\Games\GlobalWarRust`) or the `gamedata/` directory itself.
///
/// Virtual paths are mapped inside the configs tree:
///
/// | virtual path | physical path |
/// |---|---|
/// | `system.ltx` | `<root>/gamedata/configs/system.ltx` |
/// | `misc/trade/trade_zat_vnz.ltx` | `<root>/gamedata/configs/misc/trade/trade_zat_vnz.ltx` |
/// | `configs/fonts.ltx` | `<root>/gamedata/configs/fonts.ltx` |
/// | `gamedata/configs/fonts.ltx` | `<root>/gamedata/configs/fonts.ltx` |
///
/// The `configs` and `gamedata/configs` prefixes are matched ASCII
/// case-insensitively; a bare path is a GW path relative to `gamedata/configs`
/// (what the engine's `$game_config$` alias resolves to).
///
/// Rejected: `..`, absolute paths, drive prefixes, NUL, an empty path,
/// `$game_config$`/`$game_data$`/`$addon$`/any other `$alias$` (the caller
/// resolves the alias to a virtual `configs/...` path first), any
/// `gamedata/...` path outside `gamedata/configs`, characters Windows does
/// not allow in a file name, and links that escape the configs tree. Missing
/// subdirectories inside `configs` are created on demand. Writes are atomic
/// (temporary file next to the destination + rename) and capped at
/// [`MAX_LTX_WRITE_BYTES`].
#[derive(Debug, Clone)]
pub struct GamedataConfigsTarget {
    root: PathBuf,
    configs_dir: PathBuf,
}

impl GamedataConfigsTarget {
    /// Open a game root for writes into `gamedata/configs`.
    ///
    /// `root` is the game install directory (the one containing `gamedata/`)
    /// or the `gamedata/` directory itself. Nothing is created or checked on
    /// disk until the first write. A root that is itself a `configs`
    /// directory is refused (pass the game root or the `gamedata` directory).
    pub fn new(root: impl Into<PathBuf>) -> Result<Self, LtxWriteError> {
        let root = root.into();
        if root.as_os_str().is_empty() {
            return Err(LtxWriteError::InvalidPath {
                path: String::new(),
                reason: "a game root is required".to_owned(),
            });
        }
        let last = root
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or_default();
        if last.eq_ignore_ascii_case("configs") {
            return Err(LtxWriteError::InvalidPath {
                path: root.display().to_string(),
                reason: "pass the game root (containing gamedata/) or the gamedata directory, not configs"
                    .to_owned(),
            });
        }
        let configs_dir = if last.eq_ignore_ascii_case("gamedata") {
            root.join("configs")
        } else {
            root.join("gamedata").join("configs")
        };
        Ok(Self { root, configs_dir })
    }

    /// The game root the target was created with.
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// The writable `gamedata/configs` directory on disk.
    pub fn configs_dir(&self) -> &Path {
        &self.configs_dir
    }

    /// Physical path of `vpath` inside `gamedata/configs` (no I/O, no
    /// directory creation).
    ///
    /// Accepts `system.ltx` / `misc/trade/x.ltx` (GW paths relative to
    /// `gamedata/configs`), `configs/system.ltx` and
    /// `gamedata/configs/system.ltx`. Aliases (`$game_config$`, ...) are
    /// rejected: resolve them to `configs/...` first.
    pub fn resolve(&self, vpath: &str) -> Result<PathBuf, LtxWriteError> {
        let comps = normalize_write_path(vpath)?;
        let first = comps[0].as_str();
        if first.starts_with('$') {
            return Err(LtxWriteError::InvalidPath {
                path: vpath.to_owned(),
                reason: format!(
                    "alias '{first}' is not writable (resolve it to a virtual configs/... path)"
                ),
            });
        }
        let rel: &[String] = if first.eq_ignore_ascii_case("gamedata") {
            match comps.get(1) {
                Some(second) if second.eq_ignore_ascii_case("configs") => &comps[2..],
                _ => {
                    return Err(LtxWriteError::InvalidPath {
                        path: vpath.to_owned(),
                        reason: "only gamedata/configs is writable inside gamedata".to_owned(),
                    })
                }
            }
        } else if first.eq_ignore_ascii_case("configs") {
            &comps[1..]
        } else {
            &comps[..]
        };
        if rel.is_empty() {
            return Err(LtxWriteError::InvalidPath {
                path: vpath.to_owned(),
                reason: "a file name is required".to_owned(),
            });
        }
        for comp in rel {
            validate_gamedata_component(comp, vpath)?;
        }
        let mut path = self.configs_dir.clone();
        for comp in rel {
            path.push(comp);
        }
        Ok(path)
    }
}

impl LtxWriteTarget for GamedataConfigsTarget {
    fn label(&self) -> String {
        format!("gamedata-configs:{}", self.configs_dir.display())
    }

    fn write(&self, vpath: &str, bytes: &[u8]) -> Result<(), LtxWriteError> {
        if bytes.len() > MAX_LTX_WRITE_BYTES {
            return Err(LtxWriteError::TooLarge {
                size: bytes.len(),
                limit: MAX_LTX_WRITE_BYTES,
            });
        }
        let path = self.resolve(vpath)?;
        let Some(parent) = path.parent() else {
            return Err(LtxWriteError::InvalidPath {
                path: vpath.to_owned(),
                reason: "a file name is required".to_owned(),
            });
        };
        // The configs tree is created on demand (like the appdata overlay),
        // then canonicalised so link escapes below it can be detected.
        fs::create_dir_all(&self.configs_dir).map_err(|e| io_error(&self.configs_dir, e))?;
        let canon_root =
            fs::canonicalize(&self.configs_dir).map_err(|e| io_error(&self.configs_dir, e))?;
        let escape = || LtxWriteError::InvalidPath {
            path: vpath.to_owned(),
            reason: "path escapes gamedata/configs through a symbolic link".to_owned(),
        };
        // Deepest existing ancestor of the destination directory must already
        // live inside the configs tree, otherwise `create_dir_all` would
        // follow a link out of it.
        let mut anc = parent.to_path_buf();
        let canon_anc = loop {
            match fs::canonicalize(&anc) {
                Ok(c) => break c,
                Err(e) => {
                    if anc == self.configs_dir {
                        return Err(io_error(&anc, e));
                    }
                    match anc.parent() {
                        Some(up) if up.starts_with(&self.configs_dir) || up == self.configs_dir => {
                            anc = up.to_path_buf();
                        }
                        _ => return Err(io_error(&anc, e)),
                    }
                }
            }
        };
        if !canon_anc.starts_with(&canon_root) {
            return Err(escape());
        }
        fs::create_dir_all(parent).map_err(|e| io_error(parent, e))?;
        let canon_parent = fs::canonicalize(parent).map_err(|e| io_error(parent, e))?;
        if !canon_parent.starts_with(&canon_root) {
            return Err(escape());
        }
        write_atomic(&path, bytes)
    }
}

/// Where a save goes (plan 50 §10 п.7): the GWE `appdata` overlay, the game's
/// own `gamedata/configs` tree (as the original GW scripts write it), or both.
///
/// The mode is always chosen explicitly by the caller (the future
/// `ini_file`/`getFS` Lua adapter) — nothing is routed to `gamedata`
/// implicitly.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LtxSaveMode {
    /// Only the `appdata` overlay ([`AppDataTarget`]) — the GWE default.
    AppData,
    /// Only `gamedata/configs` ([`GamedataConfigsTarget`]) — as GW.
    GamedataConfigs,
    /// Both, `gamedata/configs` first and then the `appdata` overlay. The two
    /// writes are not one transaction: if the second fails the first stays.
    /// Requires a `configs/...` virtual path (the form both targets map the
    /// same way).
    Both,
}

impl LtxSaveMode {
    /// Short label for diagnostics.
    pub fn as_str(self) -> &'static str {
        match self {
            LtxSaveMode::AppData => "appdata",
            LtxSaveMode::GamedataConfigs => "gamedata-configs",
            LtxSaveMode::Both => "both",
        }
    }
}

/// A save target holding both on-disk locations and an explicit
/// [`LtxSaveMode`] selector.
///
/// It implements [`LtxWriteTarget`], so [`crate::ltx_write::LtxFile::save`] /
/// [`crate::ltx_write::LtxFile::save_as`] work unchanged:
///
/// ```text
/// let target = LtxSaveTarget::new(appdata_root, game_root, LtxSaveMode::GamedataConfigs)?;
/// file.save(&target)?;
/// ```
///
/// The individual targets stay reachable through [`LtxSaveTarget::appdata`]
/// and [`LtxSaveTarget::gamedata_configs`].
#[derive(Debug, Clone)]
pub struct LtxSaveTarget {
    appdata: AppDataTarget,
    gamedata_configs: GamedataConfigsTarget,
    mode: LtxSaveMode,
}

impl LtxSaveTarget {
    /// Bind an `appdata` overlay root and a game root with the given mode.
    pub fn new(
        appdata_root: impl Into<PathBuf>,
        game_root: impl Into<PathBuf>,
        mode: LtxSaveMode,
    ) -> Result<Self, LtxWriteError> {
        Ok(Self {
            appdata: AppDataTarget::new(appdata_root)?,
            gamedata_configs: GamedataConfigsTarget::new(game_root)?,
            mode,
        })
    }

    /// The selected save mode.
    pub fn mode(&self) -> LtxSaveMode {
        self.mode
    }

    /// Switch the save mode (e.g. a `getFS():update_path` override).
    pub fn set_mode(&mut self, mode: LtxSaveMode) {
        self.mode = mode;
    }

    /// The `appdata` overlay target.
    pub fn appdata(&self) -> &AppDataTarget {
        &self.appdata
    }

    /// The `gamedata/configs` target.
    pub fn gamedata_configs(&self) -> &GamedataConfigsTarget {
        &self.gamedata_configs
    }
}

impl LtxWriteTarget for LtxSaveTarget {
    fn label(&self) -> String {
        match self.mode {
            LtxSaveMode::AppData => self.appdata.label(),
            LtxSaveMode::GamedataConfigs => self.gamedata_configs.label(),
            LtxSaveMode::Both => format!(
                "both({}, {})",
                self.gamedata_configs.label(),
                self.appdata.label()
            ),
        }
    }

    fn write(&self, vpath: &str, bytes: &[u8]) -> Result<(), LtxWriteError> {
        match self.mode {
            LtxSaveMode::AppData => self.appdata.write(vpath, bytes),
            LtxSaveMode::GamedataConfigs => self.gamedata_configs.write(vpath, bytes),
            LtxSaveMode::Both => {
                let under_configs = AssetRoot::normalize(vpath)
                    .ok()
                    .and_then(|comps| comps.into_iter().next())
                    .map(|first| first.eq_ignore_ascii_case("configs"))
                    .unwrap_or(false);
                if !under_configs {
                    return Err(LtxWriteError::InvalidPath {
                        path: vpath.to_owned(),
                        reason: "saving to both appdata and gamedata/configs needs a 'configs/...' path"
                            .to_owned(),
                    });
                }
                self.gamedata_configs.write(vpath, bytes)?;
                self.appdata.write(vpath, bytes)
            }
        }
    }
}
