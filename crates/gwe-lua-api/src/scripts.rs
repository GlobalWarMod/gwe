//! Script file system of the Lua API (plan 49, W0/W1).
//!
//! [`AssetFs`] implements [`gwe_script_lua::ScriptFs`] over the opened
//! [`AssetRoot`]: reads resolve inside the `gamedata` tree only (the asset layer
//! rejects `..`, absolute paths and drive prefixes), writes are restricted to
//! the `appdata/...` area of the game root (`$app_data_root$` of X-Ray) and are
//! bounded by [`MAX_WRITE_FILE_BYTES`] / [`MAX_WRITE_TOTAL_BYTES`].
//!
//! The same module exposes the loader entry points of [`LuaApi`]:
//! [`LuaApi::load_script_namespace`], [`LuaApi::load_global_script`],
//! [`LuaApi::require_script`], [`LuaApi::script_errors`] and
//! [`LuaApi::invalidate_script_cache`].

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;

use gwe_assets::{AssetError, AssetRoot};
use gwe_script::ScriptValue;
use gwe_script_lua::{FsResult, ScriptFs, MAX_WRITE_FILE_BYTES, MAX_WRITE_TOTAL_BYTES};

use crate::api::LuaApi;
use crate::error::LuaApiError;

/// Virtual prefix of the writable area (mapped to `<game root>/appdata`).
const WRITABLE_PREFIX: &str = "appdata";

/// Maximum number of recorded loader errors returned by [`LuaApi::script_errors`].
const MAX_SCRIPT_ERRORS: usize = 256;

/// [`ScriptFs`] over the `gamedata` asset root plus an optional writable
/// `appdata` directory.
///
/// * `read` / `exists` / `list_dir` — inside `gamedata` (case-insensitive, as
///   the asset layer), except paths under `appdata/...` when a write root is
///   configured (so a script reads back what it wrote).
/// * `write` / `append` / `remove` — only `appdata/...`, only when a write root
///   is configured, only up to the byte limits.
pub struct AssetFs {
    assets: AssetRoot,
    write_root: Option<PathBuf>,
    max_file_bytes: usize,
    max_total_bytes: usize,
    written: AtomicU64,
    pub(crate) registering_ui: Arc<AtomicBool>,
}

impl AssetFs {
    /// Creates a file system over `assets`. `write_root` is the directory that
    /// backs virtual `appdata/...` paths (`None` disables writes: every write
    /// fails with an explicit message).
    pub fn new(assets: AssetRoot, write_root: Option<PathBuf>) -> Self {
        Self {
            assets,
            write_root,
            max_file_bytes: MAX_WRITE_FILE_BYTES,
            max_total_bytes: MAX_WRITE_TOTAL_BYTES,
            written: AtomicU64::new(0),
            registering_ui: Arc::default(),
        }
    }

    /// Overrides the write limits (bytes per file / bytes over the VM lifetime).
    pub fn with_limits(mut self, max_file_bytes: usize, max_total_bytes: usize) -> Self {
        self.max_file_bytes = max_file_bytes;
        self.max_total_bytes = max_total_bytes;
        self
    }

    /// Directory backing the writable `appdata/...` area (`None` = read-only).
    pub fn write_root(&self) -> Option<&std::path::Path> {
        self.write_root.as_deref()
    }

    /// Bytes written through this file system so far.
    pub fn written_bytes(&self) -> u64 {
        self.written.load(Ordering::Relaxed)
    }

    /// Splits `path` into the components of the writable area when it is under
    /// `appdata/...`, `None` for every other virtual path.
    fn writable_components(path: &str) -> Option<Vec<String>> {
        let components = AssetRoot::normalize(path).ok()?;
        let first = components.first()?;
        if !first.eq_ignore_ascii_case(WRITABLE_PREFIX) {
            return None;
        }
        if components.len() < 2 {
            return None;
        }
        Some(components[1..].to_vec())
    }

    fn write_path(&self, path: &str) -> FsResult<PathBuf> {
        if self.registering_ui.load(Ordering::Acquire) {
            return Err(format!("cannot modify '{path}' while registering a UI screen"));
        }
        let Some(root) = &self.write_root else {
            return Err(format!(
                "'{path}' is not writable: the script file system has no writable area configured"
            ));
        };
        let Some(components) = Self::writable_components(path) else {
            return Err(format!(
                "'{path}' is outside the writable area (only appdata/... is writable)"
            ));
        };
        let mut full = root.clone();
        for component in components {
            full.push(component);
        }
        Ok(full)
    }

    fn read_writable(&self, path: &str) -> Option<FsResult<Vec<u8>>> {
        let root = self.write_root.as_ref()?;
        let components = Self::writable_components(path)?;
        let mut full = root.clone();
        for component in components {
            full.push(component);
        }
        if !full.is_file() {
            return None;
        }
        Some(
            std::fs::read(&full)
                .map_err(|error| format!("cannot read '{path}': {error}")),
        )
    }
}

fn asset_error(path: &str, error: AssetError) -> String {
    match error {
        AssetError::NotFound(_) => format!("'{path}' not found"),
        other => format!("'{path}': {other}"),
    }
}

impl ScriptFs for AssetFs {
    fn read(&self, path: &str) -> FsResult<Vec<u8>> {
        if let Some(result) = self.read_writable(path) {
            return result;
        }
        self.assets
            .read(path)
            .map_err(|error| asset_error(path, error))
    }

    fn exists(&self, path: &str) -> bool {
        if let Some(Ok(_)) = self.read_writable(path) {
            return true;
        }
        self.assets.exists(path) && self.assets.find(path).map(|p| p.is_file()).unwrap_or(false)
    }

    fn write(&self, path: &str, data: &[u8]) -> FsResult<()> {
        let full = self.write_path(path)?;
        if data.len() > self.max_file_bytes {
            return Err(format!(
                "'{path}' is {} bytes: the file limit is {} bytes",
                data.len(),
                self.max_file_bytes
            ));
        }
        let previous = std::fs::metadata(&full).map(|meta| meta.len()).unwrap_or(0);
        let growth = (data.len() as u64).saturating_sub(previous);
        let written = self.written.load(Ordering::Relaxed);
        if written + growth > self.max_total_bytes as u64 {
            return Err(format!(
                "write limit exceeded: {growth} more bytes would pass the {} byte budget",
                self.max_total_bytes
            ));
        }
        if let Some(parent) = full.parent() {
            std::fs::create_dir_all(parent)
                .map_err(|error| format!("cannot create the directory of '{path}': {error}"))?;
        }
        std::fs::write(&full, data).map_err(|error| format!("cannot write '{path}': {error}"))?;
        self.written.fetch_add(growth, Ordering::Relaxed);
        Ok(())
    }

    fn writable(&self, path: &str) -> bool {
        !self.registering_ui.load(Ordering::Acquire)
            && self.write_root.is_some()
            && Self::writable_components(path).is_some()
    }

    fn list_dir(&self, path: &str) -> FsResult<Vec<String>> {
        if let (Some(root), Some(components)) =
            (self.write_root.as_ref(), Self::writable_components(path))
        {
            let mut full = root.clone();
            for component in &components {
                full.push(component);
            }
            if full.is_dir() {
                return list_directory(&full, path);
            }
        }
        self.assets
            .list_dir(path)
            .map_err(|error| asset_error(path, error))
    }

    fn remove(&self, path: &str) -> FsResult<()> {
        let full = self.write_path(path)?;
        if !full.is_file() {
            return Err(format!("'{path}' not found"));
        }
        std::fs::remove_file(&full).map_err(|error| format!("cannot remove '{path}': {error}"))
    }
}

fn list_directory(dir: &std::path::Path, path: &str) -> FsResult<Vec<String>> {
    let entries = std::fs::read_dir(dir).map_err(|error| format!("cannot list '{path}': {error}"))?;
    let mut out = Vec::new();
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        let is_dir = entry.file_type().map(|kind| kind.is_dir()).unwrap_or(false);
        out.push(if is_dir { format!("{name}/") } else { name });
    }
    out.sort_by(|a, b| a.to_ascii_lowercase().cmp(&b.to_ascii_lowercase()).then(a.cmp(b)));
    Ok(out)
}

/// Escapes `name` as a Lua string literal for the loader entry points.
pub(crate) fn lua_literal(name: &str) -> String {
    let mut out = String::with_capacity(name.len() + 2);
    out.push('"');
    for ch in name.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            other => out.push(other),
        }
    }
    out.push('"');
    out
}

impl LuaApi {
    /// Loads the X-Ray script namespace `<name>`: flat
    /// `gamedata/scripts/<name>.script` / `.lua`, or `scripts/<name>/main.lua`
    /// when the layout manifest `scripts/gwe_layout.txt` classifies the name
    /// (migrated GW layout). The chunk runs with a fresh namespace table
    /// (`__index = _G`) published as the global `<name>`, then
    /// `<name>_initialize` runs when the script defines it (plan 49, W0). An
    /// unlisted `scripts/<name>/main.lua` is a GWE module and stays out of the
    /// namespace path.
    ///
    /// Cached: a namespace that is already loaded is not executed again. The
    /// error keeps the Lua message and its traceback.
    pub fn load_script_namespace(&self, name: &str) -> Result<(), LuaApiError> {
        self.host
            .eval(&format!(
                "return __gwe_script_load_namespace({})",
                lua_literal(name)
            ))
            .map(|_| ())
            .map_err(LuaApiError::from)
    }

    /// Loads the global-namespace script `<name>` (`gamedata/scripts/_g.script`,
    /// or `scripts/<name>/main.lua` when the layout manifest classifies it
    /// `global`) straight into the Lua globals — the X-Ray `_g.script` step of
    /// `CScriptEngine::init` (`script_engine.cpp:1144-1150`).
    pub fn load_global_script(&self, name: &str) -> Result<(), LuaApiError> {
        self.host
            .eval(&format!(
                "return __gwe_script_load_global({})",
                lua_literal(name)
            ))
            .map(|_| ())
            .map_err(LuaApiError::from)
    }

    /// Runs `require(name)` through the VFS loader of the VM (the module value
    /// stays in Lua `package.loaded`; the host only learns that it loaded). A
    /// root name the layout manifest classifies loads as that X-Ray script.
    pub fn require_script(&self, name: &str) -> Result<(), LuaApiError> {
        // eval tries an implicit return for expressions. Force a statement
        // so callable exports remain in Lua, even for nested module tables.
        self.host
            .eval(&format!("do require({}) end", lua_literal(name)))
            .map(|_| ())
            .map_err(LuaApiError::from)
    }

    /// Drops the script loader's memoised state: namespace states (loaded,
    /// missing and failed) and the parsed layout manifest `scripts/gwe_layout.txt`.
    /// Call it when the VFS layers change (new/removed scripts or a new
    /// manifest): the next lookup re-reads the file system instead of trusting
    /// the negative cache. Already published Lua globals stay until the next load.
    pub fn invalidate_script_cache(&self) -> Result<(), LuaApiError> {
        self.host
            .eval("return __gwe_script_invalidate()")
            .map(|_| ())
            .map_err(LuaApiError::from)
    }

    /// Errors recorded by the script loader: a lazy `gamedata/scripts/<name>.script`
    /// load that failed and a failing `<name>_initialize` / shim hook. They are
    /// logged and never abort the VM (X-Ray `auto_load` returns nil).
    pub fn script_errors(&self) -> Result<Vec<String>, LuaApiError> {
        let value = self.host.eval("return __gwe_script_errors()")?;
        let ScriptValue::Table(entries) = value else {
            return Ok(Vec::new());
        };
        let errors: Vec<String> = entries
            .into_iter()
            .filter_map(|(_, value)| match value {
                ScriptValue::Str(text) => Some(text),
                _ => None,
            })
            .take(MAX_SCRIPT_ERRORS)
            .collect();
        Ok(errors)
    }

    /// Whether the X-Ray script namespace `<name>` is loaded.
    pub fn script_namespace_loaded(&self, name: &str) -> Result<bool, LuaApiError> {
        let value = self.host.eval(&format!(
            "return __gwe_script_namespace_loaded({})",
            lua_literal(name)
        ))?;
        Ok(matches!(value, ScriptValue::Bool(true)))
    }
}