//! X-Ray-compatible script loader.
//!
//! Installed into a VM that was given a [`ScriptFs`]:
//!
//! * **Layout** — the flat tree (`gamedata/scripts/<name>.script` / `.lua`)
//!   is auto-detected as before. The migrated GlobalWar tree stores every
//!   script as `scripts/<name>/main.lua`, which is otherwise a GWE module
//!   (plan 54 X1); such names are classified by the optional layout manifest
//!   `scripts/gwe_layout.txt` (`global <name>` / `namespace <name>`,
//!   [`parse_layout_manifest`]). Only a listed name may use
//!   `scripts/<name>/main.lua` as an X-Ray script — there is no "any
//!   `main.lua` is a namespace" fallback, so a removed GWE module is never
//!   resurrected by a lazy global read.
//! * **Namespaces** — an X-Ray namespace script is loaded into a fresh table
//!   `this` whose `__index` is `_G`, published as the global `<name>` *before*
//!   the body runs and called back with `<name>_initialize` when the script
//!   defines it — the same model as `CScriptEngine::process_file_if_exists` /
//!   `load_file` (`xray-16/src/xrScriptEngine/script_engine.cpp:1187-1231`)
//!   with the `file_header` namespace wrapper (`script_engine.cpp:150-168`).
//! * **Lazy globals** — the `_G` metatable `__index` loads the script on the
//!   first read of a missing global (X-Ray `auto_load`,
//!   `script_engine.cpp:985-1011`), with a negative cache so a missing name is
//!   looked up once ([`ScriptLoader::invalidate`] drops that cache when the
//!   script file system/layers change). A failing script is logged and
//!   recorded ([`ScriptLoader::errors`]) instead of being re-run.
//! * **`require` / `package` / `dofile` / `loadfile` / `io`** — see
//!   [`crate::loader_lua`]; all of them read and write only through the
//!   attached [`ScriptFs`], so `..`, absolute paths and drive prefixes never
//!   reach the real file system.

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::rc::Rc;
use std::sync::Arc;

use gwe_script::SandboxLevel;
use mlua::{Lua, Table, Value};

use crate::fs::ScriptFs;
use crate::loader_lua::{IO_PRELUDE, PACKAGE_PRELUDE, PACKAGE_TRUSTED_PRELUDE};

/// File templates tried for an X-Ray namespace script in the legacy flat
/// layout, in order. Only flat `gamedata/scripts/<name>.script` / `.lua`
/// files are auto-detected namespaces: `scripts/<name>/main.lua` is a GWE
/// module (it returns its export table and is loaded explicitly, never by a
/// lazy global read) unless the layout manifest classifies the name.
const NAMESPACE_TEMPLATES: [&str; 2] = ["scripts/{name}.script", "scripts/{name}.lua"];

/// Templates tried for a name the layout manifest classifies as an X-Ray
/// script (`global` / `namespace`): the migrated GW tree stores every
/// `<name>.script` as `scripts/<name>/main.lua`, so that path wins; flat
/// files stay as a fallback for a partially migrated tree.
const MARKED_TEMPLATES: [&str; 3] = [
    "scripts/{name}/main.lua",
    "scripts/{name}.script",
    "scripts/{name}.lua",
];

/// Optional layout manifest in the scripts root (plan 54 X1). One entry per
/// line: `global <name>` or `namespace <name>` (`#` starts a comment).
const MANIFEST_PATH: &str = "scripts/gwe_layout.txt";

/// How the layout manifest classifies a script name.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum LayoutKind {
    /// X-Ray global-namespace script (`_g`): runs straight in `_G`.
    Global,
    /// X-Ray namespace script: runs in a fresh table (`__index = _G`)
    /// published as the global `<name>`.
    Namespace,
}

/// Parsed layout manifest: canonical script key -> kind.
#[derive(Default)]
struct LayoutIndex {
    kinds: HashMap<String, LayoutKind>,
}

impl LayoutIndex {
    fn kind(&self, key: &str) -> Option<LayoutKind> {
        self.kinds.get(key).copied()
    }
}

/// Why a namespace script could not be loaded.
#[derive(Clone, Debug)]
enum NamespaceState {
    /// The chunk is running right now (re-entrant access returns the table).
    Loading,
    /// Loaded and cached.
    Loaded,
    /// No script file with that name exists.
    Missing,
    /// The script failed to compile or run (message is the recorded error).
    Failed(String),
}

struct LoaderInner {
    fs: Arc<dyn ScriptFs>,
    namespaces: RefCell<HashMap<String, NamespaceState>>,
    errors: RefCell<Vec<String>>,
    stubbing: RefCell<HashSet<String>>,
    /// Parsed layout manifest (`None` until the first classification lookup,
    /// cleared by [`ScriptLoader::invalidate`]).
    layout: RefCell<Option<Arc<LayoutIndex>>>,
}

/// Handle shared by the VM runtime and the Lua callbacks it registers.
#[derive(Clone)]
pub(crate) struct ScriptLoader {
    inner: Rc<LoaderInner>,
}

impl ScriptLoader {
    /// Creates a loader over `fs` (no Lua state touched yet).
    pub(crate) fn new(fs: Arc<dyn ScriptFs>) -> Self {
        Self {
            inner: Rc::new(LoaderInner {
                fs,
                namespaces: RefCell::new(HashMap::new()),
                errors: RefCell::new(Vec::new()),
                stubbing: RefCell::new(HashSet::new()),
                layout: RefCell::new(None),
            }),
        }
    }

    /// Drops every memoised loader state: namespace states (loaded, missing
    /// and failed) and the parsed layout manifest. The next lookup re-reads
    /// the attached script file system, so a caller reports changed VFS layers
    /// (new/removed scripts or a new manifest) with this call. Lua globals that
    /// were already published stay until the next load overwrites them.
    pub(crate) fn invalidate(&self) {
        self.inner.namespaces.borrow_mut().clear();
        *self.inner.layout.borrow_mut() = None;
    }

    /// Errors recorded by lazy loads and `<name>_initialize` hooks.
    pub(crate) fn errors(&self) -> Vec<String> {
        self.inner.errors.borrow().clone()
    }

    fn record_error(&self, message: String) {
        let mut errors = self.inner.errors.borrow_mut();
        if errors.len() < 256 && !errors.contains(&message) {
            errors.push(message);
        }
    }

    fn state(&self, name: &str) -> Option<NamespaceState> {
        self.inner.namespaces.borrow().get(name).cloned()
    }

    fn set_state(&self, name: &str, state: NamespaceState) {
        self.inner.namespaces.borrow_mut().insert(name.to_owned(), state);
    }

    /// Installs the loader natives, the lazy `_G` index and the sandbox-appropriate
    /// Lua preludes. `Strict` VMs get nothing (no IO, no `package`, no script loading).
    pub(crate) fn install(&self, lua: &Lua, sandbox: SandboxLevel) -> mlua::Result<()> {
        if matches!(sandbox, SandboxLevel::Strict) {
            return Ok(());
        }
        self.register_natives(lua)?;
        self.install_global_index(lua)?;
        match sandbox {
            SandboxLevel::Standard => {
                lua.load(PACKAGE_PRELUDE).set_name("gwe-package").exec()?;
                lua.load(IO_PRELUDE).set_name("gwe-io").exec()?;
            }
            SandboxLevel::Trusted => {
                lua.load(PACKAGE_TRUSTED_PRELUDE)
                    .set_name("gwe-package-vfs")
                    .exec()?;
            }
            SandboxLevel::Strict => {}
        }
        Ok(())
    }

    /// Classification of canonical `name` in the layout manifest (`None` when
    /// the manifest is absent or does not list it).
    fn layout_kind(&self, name: &str) -> Option<LayoutKind> {
        self.layout().kind(name)
    }

    /// Parsed layout manifest (cached until [`ScriptLoader::invalidate`]).
    /// An absent manifest keeps the flat-layout auto-detection; a manifest
    /// that exists but cannot be read (or has malformed lines) is reported
    /// through [`ScriptLoader::diagnostic`] and only its valid lines classify.
    fn layout(&self) -> Arc<LayoutIndex> {
        let cached = self.inner.layout.borrow().clone();
        if let Some(index) = cached {
            return index;
        }
        let index = Arc::new(self.load_layout());
        *self.inner.layout.borrow_mut() = Some(index.clone());
        index
    }

    fn load_layout(&self) -> LayoutIndex {
        if !self.inner.fs.exists(MANIFEST_PATH) {
            return LayoutIndex::default();
        }
        let text = match self.inner.fs.read(MANIFEST_PATH) {
            Ok(bytes) => decode_source(&bytes),
            Err(message) => {
                self.diagnostic(format!(
                    "{MANIFEST_PATH}: script layout manifest could not be read: {message}"
                ));
                return LayoutIndex::default();
            }
        };
        let mut problems = Vec::new();
        let kinds = parse_layout_manifest(&text, &mut problems);
        for problem in problems {
            self.diagnostic(problem);
        }
        LayoutIndex { kinds }
    }

    fn diagnostic(&self, message: String) {
        log::warn!(target: "gwe_script", "{message}");
        self.record_error(message);
    }

    /// Loads `<name>` into the namespace table `<name>` (cached). Returns the
    /// namespace table; the error text is the Lua error with its traceback.
    pub(crate) fn load_namespace(&self, lua: &Lua, name: &str) -> Result<Table, String> {
        if !is_script_name(name) {
            return Err(format!(
                "invalid script name '{name}' (expected a Lua identifier)"
            ));
        }
        let kind = self.layout_kind(name);
        if matches!(kind, Some(LayoutKind::Global)) {
            return Err(format!(
                "script '{name}' is classified as global in {MANIFEST_PATH}; load it with load_global_script"
            ));
        }
        let templates = templates_for(kind);
        match self.state(name) {
            Some(NamespaceState::Loaded) | Some(NamespaceState::Loading) => {
                if let Ok(Value::Table(table)) = lua.globals().raw_get::<Value>(name) {
                    return Ok(table);
                }
            }
            Some(NamespaceState::Missing) => return Err(not_found(name, templates)),
            Some(NamespaceState::Failed(message)) => return Err(message),
            None => {}
        }
        let found = match self.resolve_script(name, templates) {
            Ok(found) => found,
            Err(message) => {
                self.set_state(name, NamespaceState::Failed(message.clone()));
                return Err(message);
            }
        };
        let Some((path, source)) = found else {
            self.set_state(name, NamespaceState::Missing);
            return Err(not_found(name, templates));
        };
        let globals = lua.globals();
        let table = lua.create_table().map_err(|error| error.to_string())?;
        let mt = lua.create_table().map_err(|error| error.to_string())?;
        mt.set("__index", globals.clone())
            .map_err(|error| error.to_string())?;
        table
            .set_metatable(Some(mt))
            .map_err(|error| error.to_string())?;
        // Published before the body runs: X-Ray's header assigns the namespace
        // table to the global before the chunk executes, so `db.x = 1` inside
        // `db.script` resolves through `_G` to the namespace itself.
        globals
            .raw_set(name, table.clone())
            .map_err(|error| error.to_string())?;
        self.set_state(name, NamespaceState::Loading);
        let returned = match self.run_chunk(lua, &path, &source, Some(&table)) {
            Ok(value) => value,
            Err(message) => {
                let _ = globals.raw_set(name, Value::Nil);
                self.set_state(name, NamespaceState::Failed(message.clone()));
                return Err(message);
            }
        };
        self.set_state(name, NamespaceState::Loaded);
        self.remember_return(lua, name, returned);
        if let Err(message) = self.call_initializer(lua, &table, name) {
            self.record_error(message.clone());
            return Err(message);
        }
        self.call_on_namespace(lua, name, &table);
        Ok(table)
    }

    /// Remembers the value returned by the namespace chunk under `name`
    /// (`__gwe_script_namespace_returns`): X-Ray namespace loading discards it,
    /// but GW scripts used as modules (`require("scripts.gw_keybinding_data").keys`,
    /// `require("scripts.gw_ui.kit")`) return their table, so `require` hands
    /// out that value when the script returned one.
    fn remember_return(&self, lua: &Lua, name: &str, value: Value) {
        let Ok(Value::Table(returns)) = lua
            .globals()
            .raw_get::<Value>("__gwe_script_namespace_returns")
        else {
            return;
        };
        let _ = returns.raw_set(name, value);
    }

    /// Loads `<name>` (`gamedata/scripts/<name>.script`, or `<name>/main.lua`
    /// when the layout manifest lists it) directly into `_G` — the X-Ray
    /// global namespace (`_g.script`, `script_engine.cpp:1144-1150`).
    pub(crate) fn load_global(&self, lua: &Lua, name: &str) -> Result<(), String> {
        if !is_script_name(name) {
            return Err(format!(
                "invalid script name '{name}' (expected a Lua identifier)"
            ));
        }
        let kind = self.layout_kind(name);
        if matches!(kind, Some(LayoutKind::Namespace)) {
            return Err(format!(
                "script '{name}' is classified as namespace in {MANIFEST_PATH}; load it with load_script_namespace"
            ));
        }
        let templates = templates_for(kind);
        match self.state(name) {
            Some(NamespaceState::Loaded) => return Ok(()),
            Some(NamespaceState::Failed(message)) => return Err(message),
            Some(NamespaceState::Loading) => return Ok(()),
            Some(NamespaceState::Missing) => return Err(not_found(name, templates)),
            None => {}
        }
        let found = match self.resolve_script(name, templates) {
            Ok(found) => found,
            Err(message) => {
                self.set_state(name, NamespaceState::Failed(message.clone()));
                return Err(message);
            }
        };
        let Some((path, source)) = found else {
            self.set_state(name, NamespaceState::Missing);
            return Err(not_found(name, templates));
        };
        self.set_state(name, NamespaceState::Loading);
        if let Err(message) = self.run_chunk(lua, &path, &source, None) {
            self.set_state(name, NamespaceState::Failed(message.clone()));
            return Err(message);
        }
        self.set_state(name, NamespaceState::Loaded);
        let globals = lua.globals();
        if let Err(message) = self.call_initializer(lua, &globals, name) {
            self.record_error(message.clone());
            return Err(message);
        }
        Ok(())
    }

    /// Whether the namespace `<name>` was loaded successfully.
    pub(crate) fn namespace_loaded(&self, name: &str) -> bool {
        matches!(self.state(name), Some(NamespaceState::Loaded))
    }

    /// The `_G` `__index` handler: loads `<name>.script` on the first read of a
    /// missing global. Never raises for a missing/broken script (X-Ray
    /// `auto_load` returns nil); a failure is recorded and logged once.
    fn lazy_global(&self, lua: &Lua, name: &str) -> mlua::Result<Value> {
        if !is_script_name(name) || name.starts_with("__gwe") {
            return Ok(Value::Nil);
        }
        // A `global`-classified name (`_g`) is not a namespace table: it runs
        // straight into `_G`; its "namespace" is `_G` itself.
        if matches!(self.layout_kind(name), Some(LayoutKind::Global)) {
            return match self.load_global(lua, name) {
                Ok(()) => Ok(Value::Table(lua.globals())),
                Err(message) => {
                    if matches!(self.state(name), Some(NamespaceState::Failed(_))) {
                        self.record_error(format!("script '{name}' failed to load: {message}"));
                        log::warn!(target: "gwe_script", "script '{name}' failed to load: {message}");
                    }
                    self.stub_global(lua, name)
                }
            };
        }
        match self.state(name) {
            Some(NamespaceState::Loaded) | Some(NamespaceState::Loading) => {
                return lua.globals().raw_get::<Value>(name);
            }
            Some(NamespaceState::Missing) => return self.stub_global(lua, name),
            Some(NamespaceState::Failed(_)) => return self.stub_global(lua, name),
            None => {}
        }
        match self.load_namespace(lua, name) {
            Ok(table) => Ok(Value::Table(table)),
            Err(message) => {
                if matches!(self.state(name), Some(NamespaceState::Failed(_))) {
                    self.record_error(format!("script '{name}' failed to load: {message}"));
                    log::warn!(target: "gwe_script", "script '{name}' failed to load: {message}");
                }
                self.stub_global(lua, name)
            }
        }
    }

    /// Resolves a `require` module name for a layout-marked root script
    /// (`None` leaves it to the VFS search path: ordinary GWE modules, nested
    /// folder modules and unlisted names). Aliases (`scripts.<name>`, dotted
    /// paths) resolve to the same canonical key as the loader cache.
    fn require_marked(&self, lua: &Lua, raw: &str) -> Result<Option<Value>, String> {
        let Some(key) = canonical_key(raw) else {
            return Ok(None);
        };
        // Nested scripts (`gw_ui/kit`, `gw_faction_editor/actions`) are folder
        // modules that return their table: xray-16 `gw_vfs_require_loader`
        // runs them as plain chunks, and the VFS search path finds both
        // `scripts/<group>/<name>/main.lua` and `scripts/<group>/<name>.script`.
        if key.contains('/') {
            return Ok(None);
        }
        let Some(kind) = self.layout().kind(&key) else {
            return Ok(None);
        };
        match kind {
            LayoutKind::Global => {
                self.load_global(lua, &key)?;
                Ok(Some(Value::Table(lua.globals())))
            }
            LayoutKind::Namespace => {
                let table = self.load_namespace(lua, &key)?;
                let returned = lua
                    .globals()
                    .raw_get::<Value>("__gwe_script_namespace_returns")
                    .ok()
                    .and_then(|returns| match returns {
                        Value::Table(returns) => returns.raw_get::<Value>(key.as_str()).ok(),
                        _ => None,
                    })
                    .unwrap_or(Value::Nil);
                if returned.is_nil() {
                    Ok(Some(Value::Table(table)))
                } else {
                    Ok(Some(returned))
                }
            }
        }
    }

    /// Asks the compatibility shim for a stub table of a script that does not
    /// exist (`__gwe_xray_stub_global(name)`), guarding against re-entrancy.
    fn stub_global(&self, lua: &Lua, name: &str) -> mlua::Result<Value> {
        if !self.inner.stubbing.borrow_mut().insert(name.to_owned()) {
            return Ok(Value::Nil);
        }
        let result = (|| {
            let hook: Value = lua.globals().raw_get("__gwe_xray_stub_global")?;
            match hook {
                Value::Function(function) => function.call::<Value>(name.to_owned()),
                _ => Ok(Value::Nil),
            }
        })();
        self.inner.stubbing.borrow_mut().remove(name);
        result
    }

    /// Finds the source of `name` over `templates`: `Ok(None)` — no candidate
    /// exists (missing script); `Err` — a candidate exists but could not be
    /// read (a diagnostic is recorded and the caller keeps the failure instead
    /// of caching it as missing).
    fn resolve_script(
        &self,
        name: &str,
        templates: &[&str],
    ) -> Result<Option<(String, String)>, String> {
        for template in templates {
            let path = template.replace("{name}", name);
            if !self.inner.fs.exists(&path) {
                continue;
            }
            match self.inner.fs.read(&path) {
                Ok(bytes) => return Ok(Some((path, decode_source(&bytes)))),
                Err(message) => {
                    let error = format!("failed to read script '{name}' at '{path}': {message}");
                    self.diagnostic(error.clone());
                    return Err(error);
                }
            }
        }
        Ok(None)
    }

    fn run_chunk(
        &self,
        lua: &Lua,
        path: &str,
        source: &str,
        env: Option<&Table>,
    ) -> Result<Value, String> {
        let globals = lua.globals();
        // The shim's `class "name"` places the class into the running namespace
        // table (X-Ray: luabind finds the `local this` of the file header).
        let previous: Value = globals
            .raw_get("__gwe_ns_current")
            .map_err(|error| error.to_string())?;
        let switched = globals
            .raw_set("__gwe_ns_current", env.cloned().map(Value::Table).unwrap_or(Value::Nil));
        let chunk = lua.load(source).set_name(format!("@{path}"));
        let chunk = match env {
            Some(table) => chunk.set_environment(table.clone()),
            None => chunk,
        };
        let result = chunk.eval::<Value>().map_err(|error| format!("{error}"));
        let _ = globals.raw_set("__gwe_ns_current", previous);
        if let Err(error) = switched {
            return Err(format!("failed to switch namespace: {error}"));
        }
        result
    }

    fn call_initializer(&self, lua: &Lua, namespace: &Table, name: &str) -> Result<(), String> {
        let initializer = format!("{name}_initialize");
        let value: Value = namespace
            .raw_get(initializer.as_str())
            .map_err(|error| error.to_string())?;
        match value {
            Value::Function(function) => function
                .call::<()>(())
                .map_err(|error| format!("{name}_initialize failed: {error}")),
            _ => {
                let _ = lua;
                Ok(())
            }
        }
    }

    /// Calls the compatibility shim hook `__gwe_xray_on_namespace(name, table)`
    /// (if the shim is installed); failures are recorded, never propagated.
    fn call_on_namespace(&self, lua: &Lua, name: &str, table: &Table) {
        let hook: Value = match lua.globals().raw_get("__gwe_xray_on_namespace") {
            Ok(value) => value,
            Err(_) => return,
        };
        if let Value::Function(function) = hook {
            if let Err(error) = function.call::<()>((name.to_owned(), table.clone())) {
                let message = format!("xray shim hook for namespace '{name}' failed: {error}");
                log::warn!(target: "gwe_script", "{message}");
                self.record_error(message);
            }
        }
    }

    fn install_global_index(&self, lua: &Lua) -> mlua::Result<()> {
        let globals = lua.globals();
        let existing = globals.metatable();
        let previous_index: Value = match &existing {
            Some(mt) => mt.raw_get("__index")?,
            None => Value::Nil,
        };
        let mt = match existing {
            Some(mt) => mt,
            None => lua.create_table()?,
        };
        let loader = self.clone();
        let index = lua.create_function(
            move |lua, (table, key): (Table, Value)| -> mlua::Result<Value> {
                if let Value::String(text) = &key {
                    let name = text.to_str()?.to_owned();
                    let value = loader.lazy_global(lua, &name)?;
                    if !value.is_nil() {
                        return Ok(value);
                    }
                    let raw: Value = table.raw_get(name.as_str())?;
                    if !raw.is_nil() {
                        return Ok(raw);
                    }
                }
                match &previous_index {
                    Value::Nil => Ok(Value::Nil),
                    Value::Function(function) => function.call::<Value>((table, key)),
                    Value::Table(fallback) => fallback.get::<Value>(key),
                    _ => Ok(Value::Nil),
                }
            },
        )?;
        mt.set("__index", index)?;
        globals.set_metatable(Some(mt))?;
        Ok(())
    }

    fn register_natives(&self, lua: &Lua) -> mlua::Result<()> {
        let globals = lua.globals();
        // Values returned by namespace chunks (`require` hands them out when
        // the script returned one, see `remember_return`).
        globals.set("__gwe_script_namespace_returns", lua.create_table()?)?;

        let reader = self.clone();
        globals.set(
            "__gwe_script_fs_read",
            lua.create_function(move |lua, path: String| {
                match reader.inner.fs.read(&path) {
                    Ok(bytes) => Ok((Some(lua.create_string(&bytes)?), None)),
                    Err(message) => Ok((None, Some(message))),
                }
            })?,
        )?;

        let writer = self.clone();
        globals.set(
            "__gwe_script_fs_write",
            lua.create_function(move |lua, (path, data, append): (String, mlua::LuaString, Option<bool>)| {
                crate::vm::check_hook_access(lua)?;
                let bytes = data.as_bytes();
                let result = if append.unwrap_or(false) {
                    writer.inner.fs.append(&path, &bytes)
                } else {
                    writer.inner.fs.write(&path, &bytes)
                };
                Ok(match result {
                    Ok(()) => (true, None),
                    Err(message) => (false, Some(message)),
                })
            })?,
        )?;

        let exists = self.clone();
        globals.set(
            "__gwe_script_fs_exists",
            lua.create_function(move |_, path: String| Ok(exists.inner.fs.exists(&path)))?,
        )?;

        let writable = self.clone();
        globals.set(
            "__gwe_script_fs_writable",
            lua.create_function(move |_, path: String| Ok(writable.inner.fs.writable(&path)))?,
        )?;

        let lister = self.clone();
        globals.set(
            "__gwe_script_fs_list",
            lua.create_function(move |_, path: String| match lister.inner.fs.list_dir(&path) {
                Ok(entries) => Ok((Some(entries), None)),
                Err(message) => Ok((None, Some(message))),
            })?,
        )?;

        let remover = self.clone();
        globals.set(
            "__gwe_script_fs_remove",
            lua.create_function(move |_, path: String| {
                Ok(match remover.inner.fs.remove(&path) {
                    Ok(()) => (true, None),
                    Err(message) => (false, Some(message)),
                })
            })?,
        )?;

        globals.set(
            "__gwe_script_log_write",
            lua.create_function(move |_, (stream, text): (String, String)| {
                if stream == "stderr" {
                    log::warn!(target: "gwe_script", "stderr: {text}");
                } else {
                    log::info!(target: "gwe_script", "stdout: {text}");
                }
                Ok(())
            })?,
        )?;

        let namespaces = self.clone();
        globals.set(
            "__gwe_script_load_namespace",
            lua.create_function(move |lua, name: String| {
                namespaces
                    .load_namespace(lua, &name)
                    .map_err(mlua::Error::runtime)?;
                Ok(true)
            })?,
        )?;

        let global_scripts = self.clone();
        globals.set(
            "__gwe_script_load_global",
            lua.create_function(move |lua, name: String| {
                global_scripts
                    .load_global(lua, &name)
                    .map_err(mlua::Error::runtime)?;
                Ok(true)
            })?,
        )?;

        let marked = self.clone();
        globals.set(
            "__gwe_script_require_namespace",
            lua.create_function(move |lua, name: String| -> mlua::Result<Value> {
                match marked.require_marked(lua, &name) {
                    Ok(Some(value)) => Ok(value),
                    Ok(None) => Ok(Value::Nil),
                    Err(message) => Err(mlua::Error::runtime(message)),
                }
            })?,
        )?;

        let reset = self.clone();
        globals.set(
            "__gwe_script_invalidate",
            lua.create_function(move |_, ()| {
                reset.invalidate();
                Ok(true)
            })?,
        )?;

        let errors = self.clone();
        globals.set(
            "__gwe_script_errors",
            lua.create_function(move |_, ()| Ok(errors.errors()))?,
        )?;

        let loaded = self.clone();
        globals.set(
            "__gwe_script_namespace_loaded",
            lua.create_function(move |_, name: String| Ok(loaded.namespace_loaded(&name)))?,
        )?;

        let lazy = self.clone();
        globals.set(
            "__gwe_script_lazy_global",
            lua.create_function(move |lua, name: String| lazy.lazy_global(lua, &name))?,
        )?;

        Ok(())
    }
}

fn not_found(name: &str, templates: &[&str]) -> String {
    let tried: Vec<String> = templates.iter().map(|template| template.replace("{name}", name)).collect();
    format!(
        "script '{name}' not found in the game file system (tried {})",
        tried.join(", ")
    )
}

/// Templates tried for a script name: the migrated layout first when the
/// layout manifest classifies it, flat files only otherwise.
fn templates_for(kind: Option<LayoutKind>) -> &'static [&'static str] {
    match kind {
        Some(_) => &MARKED_TEMPLATES,
        None => &NAMESPACE_TEMPLATES,
    }
}

/// Canonical loader key of a script alias: `utils`, `scripts.utils`,
/// `gw_ui.kit`, `scripts/gw_ui/kit` and `gw_ui/kit` map to `utils` /
/// `gw_ui/kit`, so classification and the namespace cache key on one name.
/// `None` for anything that is not a valid script path.
fn canonical_key(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    let stripped = trimmed
        .strip_prefix("scripts.")
        .or_else(|| trimmed.strip_prefix("scripts/"))
        .unwrap_or(trimmed);
    let normalized = stripped.replace('.', "/");
    if normalized.is_empty() {
        return None;
    }
    let parts: Vec<&str> = normalized.split('/').collect();
    if parts.iter().all(|part| is_script_name(part)) {
        Some(parts.join("/"))
    } else {
        None
    }
}

/// Parses `scripts/gwe_layout.txt`: `global <name>` / `namespace <name>` per
/// line, `#` starts a comment. Malformed lines are reported into `problems`
/// (`<path>:<line>: <reason>`) and skipped; the first entry for a name wins.
fn parse_layout_manifest(text: &str, problems: &mut Vec<String>) -> HashMap<String, LayoutKind> {
    let mut kinds: HashMap<String, LayoutKind> = HashMap::new();
    for (index, raw_line) in text.lines().enumerate() {
        let line_number = index + 1;
        let line = raw_line.split('#').next().unwrap_or("").trim();
        if line.is_empty() {
            continue;
        }
        let mut fields = line.split_whitespace();
        let kind_text = fields.next().unwrap_or("");
        let Some(name_text) = fields.next() else {
            problems.push(format!(
                "{MANIFEST_PATH}:{line_number}: missing script name after '{kind_text}'"
            ));
            continue;
        };
        let kind = match kind_text {
            "global" => LayoutKind::Global,
            "namespace" => LayoutKind::Namespace,
            other => {
                problems.push(format!(
                    "{MANIFEST_PATH}:{line_number}: unknown kind '{other}' (expected 'global' or 'namespace')"
                ));
                continue;
            }
        };
        if fields.next().is_some() {
            problems.push(format!(
                "{MANIFEST_PATH}:{line_number}: unexpected extra columns after '{kind_text} {name_text}'"
            ));
            continue;
        }
        let Some(key) = canonical_key(name_text) else {
            problems.push(format!(
                "{MANIFEST_PATH}:{line_number}: invalid script name '{name_text}'"
            ));
            continue;
        };
        if kind == LayoutKind::Global && key.contains('/') {
            problems.push(format!(
                "{MANIFEST_PATH}:{line_number}: global '{name_text}' must be a plain Lua identifier"
            ));
            continue;
        }
        if kinds.contains_key(&key) {
            problems.push(format!(
                "{MANIFEST_PATH}:{line_number}: duplicate entry for '{key}' (the first one is kept)"
            ));
            continue;
        }
        kinds.insert(key, kind);
    }
    kinds
}
/// A script/namespace name: a plain Lua identifier (`_g`, `utils`, `db`).
fn is_script_name(name: &str) -> bool {
    let mut chars = name.chars();
    match chars.next() {
        Some(first) if first.is_ascii_alphabetic() || first == '_' => {
            chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
        }
        _ => false,
    }
}

/// Decodes script source bytes the same way the asset layer decodes text
/// (`gwe-assets` `decode_text`): UTF-8 (BOM stripped) or a latin-1 style byte
/// mapping so no data is lost for legacy single-byte files.
fn decode_source(bytes: &[u8]) -> String {
    let bytes = bytes.strip_prefix(&[0xEF, 0xBB, 0xBF]).unwrap_or(bytes);
    match std::str::from_utf8(bytes) {
        Ok(text) => text.to_owned(),
        Err(_) => bytes.iter().map(|&b| b as char).collect(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn script_names_are_identifiers() {
        assert!(is_script_name("_g"));
        assert!(is_script_name("utils"));
        assert!(is_script_name("db"));
        assert!(!is_script_name("gw_ui.kit"));
        assert!(!is_script_name("../evil"));
        assert!(!is_script_name(""));
        assert!(!is_script_name("1abc"));
    }

    #[test]
    fn source_decoding_strips_the_bom() {
        assert_eq!(decode_source(b"\xEF\xBB\xBFreturn 1"), "return 1");
        assert_eq!(decode_source(b"return 1"), "return 1");
    }
}

    #[test]
    fn aliases_resolve_to_one_canonical_key() {
        assert_eq!(canonical_key("utils").as_deref(), Some("utils"));
        assert_eq!(canonical_key("scripts.utils").as_deref(), Some("utils"));
        assert_eq!(canonical_key("scripts/utils").as_deref(), Some("utils"));
        assert_eq!(canonical_key("gw_ui.kit").as_deref(), Some("gw_ui/kit"));
        assert_eq!(canonical_key("scripts.gw_ui.kit").as_deref(), Some("gw_ui/kit"));
        assert_eq!(canonical_key("gw_ui/kit").as_deref(), Some("gw_ui/kit"));
        assert_eq!(canonical_key("_g").as_deref(), Some("_g"));
        assert_eq!(canonical_key(""), None);
        assert_eq!(canonical_key("../evil"), None);
        assert_eq!(canonical_key("gw_ui//kit"), None);
        assert_eq!(canonical_key("2bad"), None);
    }

    #[test]
    fn layout_manifest_parses_kinds_comments_and_reports_problems() {
        let mut problems = Vec::new();
        let kinds = parse_layout_manifest(
            "# migrated GW layout\n\
             global _g\n\
             namespace utils   # trailing comment\n\
             namespace gw_ui/kit\n\
             namespace scripts.db\n\
             module legacy\n\
             namespace\n\
             namespace bad..name\n\
             global gw_ui/kit\n\
             namespace utils\n",
            &mut problems,
        );
        assert_eq!(kinds.get("_g"), Some(&LayoutKind::Global));
        assert_eq!(kinds.get("utils"), Some(&LayoutKind::Namespace));
        assert_eq!(kinds.get("gw_ui/kit"), Some(&LayoutKind::Namespace));
        assert_eq!(kinds.get("db"), Some(&LayoutKind::Namespace));
        assert_eq!(kinds.len(), 4);
        assert_eq!(problems.len(), 5, "problems: {problems:?}");
        assert!(problems.iter().any(|p| p.contains("line 6") || p.contains(":6:")), "{problems:?}");
        assert!(problems.iter().any(|p| p.contains("unknown kind 'module'")), "{problems:?}");
        assert!(problems.iter().any(|p| p.contains("missing script name")), "{problems:?}");
        assert!(problems.iter().any(|p| p.contains("invalid script name")), "{problems:?}");
        assert!(problems.iter().any(|p| p.contains("plain Lua identifier")), "{problems:?}");
        assert!(problems.iter().any(|p| p.contains("duplicate entry for 'utils'")), "{problems:?}");
    }