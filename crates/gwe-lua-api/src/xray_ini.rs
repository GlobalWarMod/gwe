//! `ini_file` / `system_ini()` compatibility layer of the X-Ray shim (plan 50
//! §4/§10, W1).
//!
//! # Model
//!
//! The Lua `ini_file` is a class table: `ini_file(path)` (and
//! `ini_file(alias, name)`) creates a handle object whose metatable `__index`
//! is the class table itself, so the GW `_g.script:2549-2658` add-ons
//! (`function ini_file.r_string_ex(ini, s, k, def)`) land in the class table
//! and are visible on every instance, exactly as with the luabind class of
//! xray-16.
//!
//! | X-Ray | GWE |
//! |---|---|
//! | `system_ini()` | singleton handle of `system.ltx` (same Lua object on every call, so the `ini_cache[ini]` memo of `_g.script` works) |
//! | `game_ini()`, `openxray_ini()` | singletons of `game.ltx` / `openxray.ltx` |
//! | `ini_file(path[, initial])` | new handle (read-only by default, as `CInifile`); the parsed text is shared through the cache |
//! | `create_ini_file(text)` | handle over an in-memory document |
//! | `reload_system_ini()`, `reload_faction_editor_config()` | drop the cache entry and re-read the file |
//!
//! Reads use `gwe-assets` [`LtxEditor`] (`#include` and `[section]:base` come
//! from the `LtxDocument` parser of `gwe_assets::ltx`); writes are
//! line-preserving edits that go through [`XrayVfs::write_loc`] — the
//! `LtxSaveMode` of the session decides between `gamedata/configs` (default,
//! as GW), the `appdata` overlay or both (plan 50 §10 п.7).
//!
//! # Semantics kept from xray-16
//!
//! * `ini_file(path)` never fails on a missing file: the handle is empty and
//!   reads answer `false`/`nil` (as an empty `CInifile`);
//! * a handle is read-only until `set_readonly(false)` (what GW
//!   `ini_file_ex(fname, true)` does); edits on a read-only handle raise a
//!   Lua error, like the engine `R_ASSERT(!eReadOnly)`;
//! * `w_string(section, "", value)` (the "nameless" visuals lines of the
//!   faction editor) is written as `value =`, the form the GW configs use on
//!   disk; the 4th `comment` argument is ignored (xray ignores it too);
//! * `r_string` on a missing key returns `nil` (the engine crashes) — GW code
//!   guards with `section_exist`/`line_exist` or uses the `_ex` wrappers;
//! * `save_as` rebinds the handle to the new path; `save_as_direct` writes
//!   straight into the tree the path names, ignoring the save mode;
//! * `save_at_end` is a flag only: there is no C++ destructor that could
//!   auto-save, every write goes through an explicit `save`/`save_as` (GW sets
//!   `save_at_end(false)` anyway, `_g.script:2692`);
//! * `set_override_names` is a flag only (our writer always overwrites).
//!
//! After a save the parse cache entry of the path is replaced, so any handle
//! (and `ini_file(path)` called later) sees the new text immediately.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use gwe_assets::{LtxDocument, LtxEditor};
use gwe_script::{NativeFn, ScriptError, ScriptHost, ScriptResult, ScriptValue};

use crate::error::LuaApiError;
use crate::xray_vfs::{Location, XrayVfs};

/// Maximum number of open handles; the least recently used handle without
/// in-memory edits is dropped when the limit is reached (LuaJIT has no `__gc`
/// for tables, so Lua cannot release handles itself).
const MAX_HANDLES: usize = 4096;

/// Shared `ini_file` store of one VM.
#[derive(Clone)]
pub(crate) struct IniStore {
    inner: Arc<Mutex<IniState>>,
}

struct IniState {
    vfs: XrayVfs,
    /// Parsed documents (with `#include` resolved) by canonical key.
    files: BTreeMap<String, Arc<LtxDocument>>,
    handles: BTreeMap<u64, Handle>,
    next_id: u64,
    clock: u64,
}

/// Owned copy of a handle: the line-preserving editor (writes) and the
/// parsed view with `#include` resolved (reads).
struct Owned {
    editor: LtxEditor,
    doc: LtxDocument,
}

struct Handle {
    /// Canonical virtual key (`""` for `create_ini_file`).
    key: String,
    /// Resolved path of a file handle.
    loc: Option<Location>,
    /// Owned document: present once the handle was edited, its read-only flag
    /// was changed or it was created from text.
    owned: Option<Owned>,
    /// `eReadOnly` of the handle (`set_readonly`).
    readonly: bool,
    /// `save_at_end` flag (stored only, see the module docs).
    save_at_end: bool,
    /// `set_override_names` flag (stored only).
    override_names: bool,
    last_used: u64,
}

fn not_open() -> String {
    "ini_file: the handle is not open".to_owned()
}

/// Leading integer parse with `atoi` semantics (`"12abc"` → 12, `"x"` → 0).
fn atoi(text: &str) -> i64 {
    let trimmed = text.trim();
    let mut end = 0usize;
    let bytes = trimmed.as_bytes();
    if end < bytes.len() && (bytes[end] == b'+' || bytes[end] == b'-') {
        end += 1;
    }
    let start_digits = end;
    while end < bytes.len() && bytes[end].is_ascii_digit() {
        end += 1;
    }
    if end == start_digits {
        return 0;
    }
    trimmed[..end].parse::<i64>().unwrap_or(0)
}

/// `isBool` of the engine: `on`, `yes`, `true`, `1` (case-insensitive).
fn is_bool(text: &str) -> bool {
    let lower = text.trim().to_ascii_lowercase();
    matches!(lower.as_str(), "on" | "yes" | "true" | "1")
}

/// Parses `x, y, z` (or `x y z`) into three floats.
fn parse_vector(text: &str) -> Option<[f64; 3]> {
    let parts: Vec<&str> = text
        .split(|c: char| c == ',' || c.is_whitespace())
        .filter(|p| !p.is_empty())
        .collect();
    if parts.len() < 3 {
        return None;
    }
    let x = parts[0].parse::<f64>().ok()?;
    let y = parts[1].parse::<f64>().ok()?;
    let z = parts[2].parse::<f64>().ok()?;
    Some([x, y, z])
}

impl IniState {
    fn touch(&mut self, id: u64) {
        self.clock += 1;
        let clock = self.clock;
        if let Some(handle) = self.handles.get_mut(&id) {
            handle.last_used = clock;
        }
    }


    fn insert_handle(&mut self, handle: Handle) -> u64 {
        self.clock += 1;
        self.next_id += 1;
        let id = self.next_id;
        let mut handle = handle;
        handle.last_used = self.clock;
        self.handles.insert(id, handle);
        self.evict();
        id
    }

    /// Drops the least recently used handle without in-memory edits when the
    /// handle limit is exceeded.
    fn evict(&mut self) {
        while self.handles.len() > MAX_HANDLES {
            let victim = self
                .handles
                .iter()
                .filter(|(_, h)| h.owned.is_none())
                .min_by_key(|(_, h)| h.last_used)
                .map(|(id, _)| *id);
            match victim {
                Some(id) => {
                    self.handles.remove(&id);
                }
                None => break,
            }
        }
    }

    fn open_file(&mut self, path: &str, readonly: bool) -> Result<u64, String> {
        let loc = self.vfs.resolve(path)?;
        if loc.rel.is_empty() {
            return Err(format!("'{path}': a file name is required"));
        }
        let key = loc.key();
        Ok(self.insert_handle(Handle {
            key,
            loc: Some(loc),
            owned: None,
            readonly,
            save_at_end: true,
            override_names: false,
            last_used: 0,
        }))
    }

    fn open_text(&mut self, text: &str) -> u64 {
        let mut editor = LtxEditor::parse(text);
        editor.set_readonly(true);
        let doc = self.vfs.parse_config_text(text);
        self.insert_handle(Handle {
            key: String::new(),
            loc: None,
            owned: Some(Owned { editor, doc }),
            readonly: true,
            save_at_end: true,
            override_names: false,
            last_used: 0,
        })
    }

    /// Reads the file of `loc`: `Ok(None)` for a missing file (a new file),
    /// `Err` for an existing but unreadable one — a read failure must surface
    /// instead of becoming an empty document that could overwrite a target.
    fn read_loc_required(&self, loc: &Location) -> Result<Option<Vec<u8>>, String> {
        match self.vfs.read_loc(loc) {
            Some(bytes) => Ok(Some(bytes)),
            None if self.vfs.exists_loc(loc) => Err(format!("cannot read '{}'", loc.key())),
            None => Ok(None),
        }
    }

    /// Reads through the handle: the owned document, or the shared cache entry
    /// of its path (loaded on demand, `#include` resolved).
    fn with_document<R>(&mut self, id: u64, f: impl FnOnce(&LtxDocument) -> R) -> Result<R, String> {
        self.touch(id);
        let (key, loc, owned) = {
            let handle = self.handles.get(&id).ok_or_else(not_open)?;
            (handle.key.clone(), handle.loc.clone(), handle.owned.is_some())
        };
        if owned {
            let handle = self.handles.get(&id).ok_or_else(not_open)?;
            let owned = handle.owned.as_ref().ok_or_else(not_open)?;
            return Ok(f(&owned.doc));
        }
        if !self.files.contains_key(&key) {
            let loc = loc.ok_or_else(not_open)?;
            let doc = match self.read_loc_required(&loc)? {
                Some(bytes) => {
                    let (text, _) = gwe_assets::decode_ltx_bytes(&bytes);
                    self.vfs.parse_document(&text, &loc)
                }
                None => LtxDocument::default(),
            };
            self.files.insert(key.clone(), Arc::new(doc));
        }
        let cached = self.files.get(&key).ok_or_else(not_open)?;
        Ok(f(cached))
    }

    /// Gives the handle its own copy (editor + parsed view) of its file.
    fn ensure_owned(&mut self, id: u64) -> Result<(), String> {
        self.touch(id);
        let (loc, readonly, has_owned) = {
            let handle = self.handles.get(&id).ok_or_else(not_open)?;
            (handle.loc.clone(), handle.readonly, handle.owned.is_some())
        };
        if has_owned {
            return Ok(());
        }
        let mut editor = match &loc {
            Some(loc) => match self.read_loc_required(loc)? {
                Some(bytes) => LtxEditor::from_bytes(&bytes),
                None => LtxEditor::default(),
            },
            None => LtxEditor::default(),
        };
        editor.set_readonly(readonly);
        let text = editor.to_text();
        let doc = match &loc {
            Some(loc) => self.vfs.parse_document(&text, loc),
            None => self.vfs.parse_config_text(&text),
        };
        if let Some(handle) = self.handles.get_mut(&id) {
            handle.owned = Some(Owned { editor, doc });
        }
        Ok(())
    }

    /// Runs an edit on the owned editor and refreshes the parsed view.
    fn edit<R>(
        &mut self,
        id: u64,
        f: impl FnOnce(&mut LtxEditor) -> Result<R, String>,
    ) -> Result<R, String> {
        self.ensure_owned(id)?;
        let vfs = self.vfs.clone();
        let loc = self.handles.get(&id).and_then(|h| h.loc.clone());
        let handle = self.handles.get_mut(&id).ok_or_else(not_open)?;
        let owned = handle.owned.as_mut().ok_or_else(not_open)?;
        let result = f(&mut owned.editor)?;
        let text = owned.editor.to_text();
        owned.doc = match &loc {
            Some(loc) => vfs.parse_document(&text, loc),
            None => vfs.parse_config_text(&text),
        };
        Ok(result)
    }

    /// Writes the handle to `path` (or its own path) and rebinds it there.
    fn save(&mut self, id: u64, path: Option<&str>, direct: bool) -> Result<(), String> {
        self.touch(id);
        let (current, bytes) = {
            let handle = self.handles.get(&id).ok_or_else(not_open)?;
            let bytes = match &handle.owned {
                Some(owned) => owned.editor.to_bytes(),
                None => {
                    let loc = handle.loc.as_ref().ok_or_else(not_open)?;
                    self.read_loc_required(loc)?.unwrap_or_default()
                }
            };
            (handle.loc.clone(), bytes)
        };
        let dest = match path {
            Some(path) => self.vfs.resolve(path)?,
            None => current.clone().ok_or_else(|| {
                "ini_file:save(): the handle has no file name (created from text)".to_owned()
            })?,
        };
        let result = if direct {
            self.vfs.write_loc_direct(&dest, &bytes)
        } else {
            self.vfs.write_loc(&dest, &bytes)
        };
        result?;
        let new_key = dest.key();
        let old_key = self.handles.get(&id).map(|h| h.key.clone()).unwrap_or_default();
        if old_key != new_key && !old_key.is_empty() {
            self.files.remove(&old_key);
        }
        let (text, _) = gwe_assets::decode_ltx_bytes(&bytes);
        let saved = Arc::new(self.vfs.parse_document(&text, &dest));
        self.files.insert(new_key.clone(), saved);
        if let Some(handle) = self.handles.get_mut(&id) {
            handle.key = new_key;
            handle.loc = Some(dest);
        }
        Ok(())
    }

    /// Drops the cached document of the handle's path and re-reads it.
    fn reload(&mut self, id: u64) -> Result<(), String> {
        self.touch(id);
        let (key, loc) = {
            let handle = self.handles.get(&id).ok_or_else(not_open)?;
            (handle.key.clone(), handle.loc.clone())
        };
        if key.is_empty() {
            return Ok(());
        }
        self.files.remove(&key);
        let doc = match &loc {
            Some(loc) => match self.read_loc_required(loc)? {
                Some(bytes) => {
                    let (text, _) = gwe_assets::decode_ltx_bytes(&bytes);
                    self.vfs.parse_document(&text, loc)
                }
                None => LtxDocument::default(),
            },
            None => LtxDocument::default(),
        };
        self.files.insert(key, Arc::new(doc));
        if let Some(handle) = self.handles.get_mut(&id) {
            handle.owned = None;
        }
        Ok(())
    }

    /// Drops the parse cache (`invalidate(nil)` = every path). Live handles
    /// keep their own edited documents (`owned`), so uncommitted edits are not
    /// lost: the next `save` writes the edits, not the old file.
    fn invalidate(&mut self, path: Option<&str>) -> usize {
        match path {
            None => {
                let count = self.files.len();
                self.files.clear();
                count
            }
            Some(path) => match self.vfs.resolve(path) {
                Ok(loc) => usize::from(self.files.remove(&loc.key()).is_some()),
                Err(_) => 0,
            },
        }
    }
}

// --- Lua-facing values -----------------------------------------------------

fn native<F>(function: F) -> NativeFn
where
    F: Fn(&[ScriptValue]) -> ScriptResult<ScriptValue> + Send + Sync + 'static,
{
    Arc::new(function)
}

fn arg_text(args: &[ScriptValue], index: usize) -> String {
    match args.get(index) {
        Some(ScriptValue::Str(text)) => text.clone(),
        Some(ScriptValue::Int(value)) => value.to_string(),
        Some(ScriptValue::Number(value)) => value.to_string(),
        Some(ScriptValue::Bool(value)) => value.to_string(),
        _ => String::new(),
    }
}

fn arg_i64(args: &[ScriptValue], index: usize) -> Option<i64> {
    args.get(index).and_then(ScriptValue::as_i64)
}

fn arg_bool(args: &[ScriptValue], index: usize) -> bool {
    matches!(args.get(index), Some(ScriptValue::Bool(true)))
}

fn array(values: Vec<ScriptValue>) -> ScriptValue {
    ScriptValue::Table(
        values
            .into_iter()
            .enumerate()
            .map(|(index, value)| (ScriptValue::Int(index as i64 + 1), value))
            .collect(),
    )
}

/// `{true}` or `{false, message}`.
fn status(result: Result<(), String>) -> ScriptValue {
    match result {
        Ok(()) => array(vec![ScriptValue::Bool(true)]),
        Err(message) => array(vec![ScriptValue::Bool(false), ScriptValue::Str(message)]),
    }
}

// --- dispatcher ------------------------------------------------------------

/// Executes one `ini_file` operation (`op`) on handle `id`.
fn call(state: &mut IniState, id: u64, op: &str, args: &[ScriptValue]) -> Result<ScriptValue, String> {
    match op {
        "section_exist" => {
            let section = arg_text(args, 0);
            state.with_document(id, |e| ScriptValue::Bool(e.contains_section(&section)))
        }
        "line_exist" => {
            let (section, key) = (arg_text(args, 0), arg_text(args, 1));
            state.with_document(id, |e| ScriptValue::Bool(e.section(&section).map(|s| s.contains(&key)).unwrap_or(false)))
        }
        "line_count" => {
            let section = arg_text(args, 0);
            state.with_document(id, |e| ScriptValue::Int(e.section(&section).map(|s| s.len()).unwrap_or(0) as i64))
        }
        "section_count" => state.with_document(id, |e| ScriptValue::Int(e.len() as i64)),
        "sections" => state.with_document(id, |e| {
            array(e.section_names().map(|n| ScriptValue::Str(n.to_owned())).collect())
        }),
        "fname" => {
            let key = state_key(state, id);
            state.with_document(id, |_| ScriptValue::Str(key))
        }
        "r_string" => {
            let (section, key) = (arg_text(args, 0), arg_text(args, 1));
            state.with_document(id, |e| match e.get(&section, &key) {
                Some(value) => ScriptValue::Str(value.to_owned()),
                None => ScriptValue::Nil,
            })
        }
        "r_float" => {
            let (section, key) = (arg_text(args, 0), arg_text(args, 1));
            state.with_document(id, |e| match e.get(&section, &key) {
                Some(value) => ScriptValue::Number(value.trim().parse::<f64>().unwrap_or(0.0)),
                None => ScriptValue::Nil,
            })
        }
        "r_int" => {
            let (section, key) = (arg_text(args, 0), arg_text(args, 1));
            state.with_document(id, |e| match e.get(&section, &key) {
                Some(value) => ScriptValue::Int(atoi(value)),
                None => ScriptValue::Nil,
            })
        }
        "r_bool" => {
            let (section, key) = (arg_text(args, 0), arg_text(args, 1));
            state.with_document(id, |e| {
                ScriptValue::Bool(e.get(&section, &key).map(is_bool).unwrap_or(false))
            })
        }
        "r_vector" => {
            let (section, key) = (arg_text(args, 0), arg_text(args, 1));
            state.with_document(id, |e| match e.get(&section, &key).and_then(parse_vector) {
                Some([x, y, z]) => array(vec![
                    ScriptValue::Number(x),
                    ScriptValue::Number(y),
                    ScriptValue::Number(z),
                ]),
                None => ScriptValue::Nil,
            })
        }
        "r_line" => {
            let section = arg_text(args, 0);
            let index = arg_i64(args, 1).unwrap_or(-1);
            state.with_document(id, |e| {
                if index < 0 {
                    return ScriptValue::Nil;
                }
                match e.section(&section).and_then(|s| s.items().get(index as usize)) {
                    Some((name, value)) => array(vec![
                        ScriptValue::Str(name.clone()),
                        ScriptValue::Str(value.clone()),
                    ]),
                    None => ScriptValue::Nil,
                }
            })
        }
        "w_string" => {
            let (section, key, value) = (arg_text(args, 0), arg_text(args, 1), arg_text(args, 2));
            state.edit(id, |e| {
                if key.is_empty() {
                    // The GW "nameless" line (`= value` in the engine): the
                    // faction editor visuals are stored as `value =` on disk.
                    if value.is_empty() {
                        return Ok(());
                    }
                    return e
                        .set_value(&section, &value, "")
                        .map_err(|err| err.to_string());
                }
                e.set_value(&section, &key, &value)
                    .map_err(|err| err.to_string())
            })?;
            Ok(ScriptValue::Bool(true))
        }
        "remove_line" => {
            let (section, key) = (arg_text(args, 0), arg_text(args, 1));
            let removed = state.edit(id, |e| {
                e.remove_line(&section, &key).map_err(|err| err.to_string())
            })?;
            Ok(ScriptValue::Bool(removed))
        }
        "truncate" => {
            state.edit(id, |e| e.truncate_all().map_err(|err| err.to_string()))?;
            Ok(ScriptValue::Bool(true))
        }
        "truncate_section" => {
            let section = arg_text(args, 0);
            let removed = state.edit(id, |e| {
                e.truncate_section(&section).map_err(|err| err.to_string())
            })?;
            Ok(ScriptValue::Bool(removed))
        }
        "add_section" => {
            let section = arg_text(args, 0);
            let added = state.edit(id, |e| {
                e.add_section(&section).map_err(|err| err.to_string())
            })?;
            Ok(ScriptValue::Bool(added))
        }
        "set_readonly" => {
            let readonly = arg_bool(args, 0);
            state.ensure_owned(id)?;
            if let Some(handle) = state.handles.get_mut(&id) {
                handle.readonly = readonly;
                if let Some(editor) = handle.owned.as_mut().map(|owned| &mut owned.editor) {
                    editor.set_readonly(readonly);
                }
            }
            Ok(ScriptValue::Bool(true))
        }
        "is_readonly" => {
            let readonly = state
                .handles
                .get(&id)
                .map(|h| h.readonly)
                .ok_or_else(not_open)?;
            Ok(ScriptValue::Bool(readonly))
        }
        "save_at_end" => {
            let value = arg_bool(args, 0);
            if let Some(handle) = state.handles.get_mut(&id) {
                handle.save_at_end = value;
            }
            Ok(ScriptValue::Bool(true))
        }
        "set_override_names" => {
            let value = arg_bool(args, 0);
            if let Some(handle) = state.handles.get_mut(&id) {
                handle.override_names = value;
            }
            Ok(ScriptValue::Bool(true))
        }
        "save" => Ok(status(state.save(id, None, false))),
        "save_as" => {
            let path = arg_text(args, 0);
            Ok(status(state.save(id, Some(&path), false)))
        }
        "save_as_direct" => {
            let path = arg_text(args, 0);
            Ok(status(state.save(id, Some(&path), true)))
        }
        "reload" => Ok(status(state.reload(id))),
        "close" => {
            state.handles.remove(&id);
            Ok(ScriptValue::Bool(true))
        }
        other => Err(format!("ini_file: unknown operation '{other}'")),
    }
}

/// The canonical key of a handle (for `fname()`).
fn state_key(state: &IniState, id: u64) -> String {
    state
        .handles
        .get(&id)
        .map(|h| h.key.clone())
        .unwrap_or_default()
}

/// Registers the `__gwe_ini_*` natives and returns the shared store.
pub(crate) fn register_natives(
    host: &Arc<dyn ScriptHost>,
    vfs: &XrayVfs,
) -> Result<IniStore, LuaApiError> {
    let store = IniStore {
        inner: Arc::new(Mutex::new(IniState {
            vfs: vfs.clone(),
            files: BTreeMap::new(),
            handles: BTreeMap::new(),
            next_id: 0,
            clock: 0,
        })),
    };

    let shared = store.clone();
    host.register_fn(
        "__gwe_ini_open",
        native(move |args| {
            let path = arg_text(args, 0);
            let readonly = !matches!(args.get(1), Some(ScriptValue::Bool(false)));
            let mut state = lock(&shared);
            match state.open_file(&path, readonly) {
                Ok(id) => Ok(ScriptValue::Int(id as i64)),
                Err(message) => Err(ScriptError::native(message)),
            }
        }),
    )?;

    let shared = store.clone();
    host.register_fn(
        "__gwe_ini_from_string",
        native(move |args| {
            let text = arg_text(args, 0);
            let mut state = lock(&shared);
            Ok(ScriptValue::Int(state.open_text(&text) as i64))
        }),
    )?;

    let shared = store.clone();
    host.register_fn(
        "__gwe_ini_call",
        native(move |args| {
            let id = arg_i64(args, 0).unwrap_or(0) as u64;
            let op = arg_text(args, 1);
            let rest = if args.len() > 2 { &args[2..] } else { &[] };
            let mut state = lock(&shared);
            match call(&mut state, id, &op, rest) {
                Ok(value) => Ok(value),
                Err(message) => Err(ScriptError::native(message)),
            }
        }),
    )?;

    let shared = store.clone();
    host.register_fn(
        "__gwe_ini_invalidate",
        native(move |args| {
            let path = match args.first() {
                Some(ScriptValue::Str(text)) => Some(text.clone()),
                _ => None,
            };
            let mut state = lock(&shared);
            let removed = state.invalidate(path.as_deref());
            Ok(ScriptValue::Int(removed as i64))
        }),
    )?;

    Ok(store)
}

fn lock(store: &IniStore) -> std::sync::MutexGuard<'_, IniState> {
    store
        .inner
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}
