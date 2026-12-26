//! X-Ray-compatible script loader.
//!
//! Installed into a VM that was given a [`ScriptFs`]:
//!
//! * **Namespaces** — `gamedata/scripts/<name>.script` (also `.lua`) is
//!   loaded into a fresh table `this` whose `__index` is
//!   `_G`, published as the global `<name>` *before* the body runs and called
//!   back with `<name>_initialize` when the script defines it — the same model
//!   as `CScriptEngine::process_file_if_exists` / `load_file`
//!   (`xray-16/src/xrScriptEngine/script_engine.cpp:1187-1231`) with the
//!   `file_header` namespace wrapper (`script_engine.cpp:150-168`).
//! * **Lazy globals** — the `_G` metatable `__index` loads `<name>.script` on
//!   the first read of a missing global (X-Ray `auto_load`,
//!   `script_engine.cpp:985-1011`), with a negative cache so a missing name is
//!   looked up once. A failing script is logged and recorded
//!   ([`ScriptLoader::errors`]) instead of being re-run.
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

/// File templates tried for an X-Ray namespace script, in order. Only the
/// legacy flat layout (`gamedata/scripts/<name>.script` / `.lua`) is a
/// namespace: `scripts/<name>/main.lua` is a GWE module (it returns its export
/// table and is loaded explicitly, never by a lazy global read).
const NAMESPACE_TEMPLATES: [&str; 2] = ["scripts/{name}.script", "scripts/{name}.lua"];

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
            }),
        }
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

    /// Loads `<name>` into the namespace table `<name>` (cached). Returns the
    /// namespace table; the error text is the Lua error with its traceback.
    pub(crate) fn load_namespace(&self, lua: &Lua, name: &str) -> Result<Table, String> {
        if !is_script_name(name) {
            return Err(format!(
                "invalid script name '{name}' (expected a Lua identifier)"
            ));
        }
        match self.state(name) {
            Some(NamespaceState::Loaded) | Some(NamespaceState::Loading) => {
                if let Ok(Value::Table(table)) = lua.globals().raw_get::<Value>(name) {
                    return Ok(table);
                }
            }
            Some(NamespaceState::Missing) => return Err(not_found(name)),
            Some(NamespaceState::Failed(message)) => return Err(message),
            None => {}
        }
        let Some((path, source)) = self.find_script(name) else {
            self.set_state(name, NamespaceState::Missing);
            return Err(not_found(name));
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
        let result = self.run_chunk(lua, &path, &source, Some(&table));
        if let Err(message) = result {
            let _ = globals.raw_set(name, Value::Nil);
            self.set_state(name, NamespaceState::Failed(message.clone()));
            return Err(message);
        }
        self.set_state(name, NamespaceState::Loaded);
        if let Err(message) = self.call_initializer(lua, &table, name) {
            self.record_error(message.clone());
            return Err(message);
        }
        self.call_on_namespace(lua, name, &table);
        Ok(table)
    }

    /// Loads `<name>` (`gamedata/scripts/<name>.script`) directly into `_G` —
    /// the X-Ray global namespace (`_g.script`, `script_engine.cpp:1144-1150`).
    pub(crate) fn load_global(&self, lua: &Lua, name: &str) -> Result<(), String> {
        if !is_script_name(name) {
            return Err(format!(
                "invalid script name '{name}' (expected a Lua identifier)"
            ));
        }
        match self.state(name) {
            Some(NamespaceState::Loaded) => return Ok(()),
            Some(NamespaceState::Failed(message)) => return Err(message),
            Some(NamespaceState::Loading) => return Ok(()),
            Some(NamespaceState::Missing) => return Err(not_found(name)),
            None => {}
        }
        let Some((path, source)) = self.find_script(name) else {
            self.set_state(name, NamespaceState::Missing);
            return Err(not_found(name));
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

    fn find_script(&self, name: &str) -> Option<(String, String)> {
        for template in NAMESPACE_TEMPLATES {
            let path = template.replace("{name}", name);
            if let Ok(bytes) = self.inner.fs.read(&path) {
                return Some((path, decode_source(&bytes)));
            }
        }
        None
    }

    fn run_chunk(
        &self,
        lua: &Lua,
        path: &str,
        source: &str,
        env: Option<&Table>,
    ) -> Result<(), String> {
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
        let result = chunk.exec().map_err(|error| format!("{error}"));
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
            lua.create_function(move |_, (path, data, append): (String, mlua::LuaString, Option<bool>)| {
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

fn not_found(name: &str) -> String {
    format!("script '{name}' not found in the game file system (scripts/{name}.script)")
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