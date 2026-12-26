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
//! # Missing sources and revisions (plan 64 F1/F3)
//!
//! * `save`/`save_as`/`save_as_direct` of a handle without its own edits copy
//!   the source file, so the source must read successfully right now: a
//!   vanished or unreadable source (or a path that never existed and was
//!   never edited) is an error before the destination is touched and before
//!   the handle is rebound. A successfully read empty file is not an error.
//! * After a successful write the editor and the parsed view of the handle
//!   share one revision bound to the new address (includes resolve against
//!   it), every clean cached document — the `#include` parents among them —
//!   is dropped and the shared entry is refreshed through the effective read
//!   (overlay first). A partial `LtxSaveMode::Both` save names the copy that
//!   landed, invalidates the destination and keeps the handle's binding; an
//!   edited handle saving onto a key another save already rewrote reports a
//!   conflict.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use gwe_assets::{LtxDocument, LtxEditor};
use gwe_script::{NativeFn, ScriptError, ScriptHost, ScriptResult, ScriptValue};

use crate::error::LuaApiError;
use crate::xray_vfs::{Location, ReadOutcome, XrayVfs};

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
    /// Revision of every key a save of this VM touched (plan 64 F3): a handle
    /// with its own edits remembers the revision it was created from, so a
    /// save onto a key another handle already rewrote is a conflict.
    revisions: BTreeMap<String, u64>,
    next_revision: u64,
    handles: BTreeMap<u64, Handle>,
    next_id: u64,
    clock: u64,
}

/// Owned copy of a handle: the line-preserving editor (writes) and the
/// parsed view with `#include` resolved (reads), sharing one revision.
struct Owned {
    editor: LtxEditor,
    doc: Arc<LtxDocument>,
}

struct Handle {
    /// Canonical virtual key (`""` for `create_ini_file`).
    key: String,
    /// Resolved path of a file handle.
    loc: Option<Location>,
    /// Owned document: present once the handle was edited, its read-only flag
    /// was changed or it was created from text.
    owned: Option<Owned>,
    /// Whether the file is known to exist: `true` when the handle was opened
    /// on an existing file or a read succeeded. `false` is a *new* document
    /// that never existed (plan 64 F1) — a path that was known to exist and
    /// then vanished is an error, never an empty document.
    known_existing: bool,
    /// Revision of the source the owned document was created from (plan 64
    /// F3): bumped by every save, compared before an in-place save.
    base_revision: u64,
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
        // Plan 64 F1: what is known about the source at open time. An existing
        // file that later vanishes is an error; a path that never existed is a
        // new document.
        let known_existing = self.vfs.exists_loc(&loc);
        Ok(self.insert_handle(Handle {
            key,
            loc: Some(loc),
            owned: None,
            known_existing,
            base_revision: 0,
            readonly,
            save_at_end: true,
            override_names: false,
            last_used: 0,
        }))
    }

    fn open_text(&mut self, text: &str) -> u64 {
        let mut editor = LtxEditor::parse(text);
        editor.set_readonly(true);
        let doc = Arc::new(self.vfs.parse_config_text(text));
        self.insert_handle(Handle {
            key: String::new(),
            loc: None,
            owned: Some(Owned { editor, doc }),
            known_existing: false,
            base_revision: 0,
            readonly: true,
            save_at_end: true,
            override_names: false,
            last_used: 0,
        })
    }

    /// Reads the source file of a handle (plan 64 F1). The explicit VFS result
    /// separates a successfully read file — its bytes may be empty — from an
    /// unreadable one and from a path with no file at all:
    ///
    /// * `Ok(Some(bytes))` — read successfully;
    /// * `Ok(None)` — nothing there and nothing was known to be there (a new
    ///   document, `create_ini_file`-like empty content);
    /// * `Err(message)` — the source is a known file that no longer exists, or
    ///   exists but cannot be read (directory, access denied, I/O error). A
    ///   failed read never turns into an empty document that could overwrite
    ///   a target.
    fn read_source(&self, loc: &Location, known_existing: bool) -> Result<Option<Vec<u8>>, String> {
        match self.vfs.read_loc_explicit(loc) {
            ReadOutcome::Bytes(bytes) => Ok(Some(bytes)),
            ReadOutcome::Missing if !known_existing => Ok(None),
            ReadOutcome::Missing => Err(format!(
                "cannot read '{}': the file no longer exists (the handle was opened on an existing file)",
                loc.key()
            )),
            ReadOutcome::Denied(reason) => {
                Err(format!("cannot read '{}': {reason}", loc.key()))
            }
        }
    }

    /// Revision of a key (`0` = no save of this VM wrote it).
    fn revision_of(&self, key: &str) -> u64 {
        self.revisions.get(key).copied().unwrap_or(0)
    }

    /// Marks `key` as rewritten and returns its new revision.
    fn bump_revision(&mut self, key: &str) -> u64 {
        self.next_revision += 1;
        let revision = self.next_revision;
        self.revisions.insert(key.to_owned(), revision);
        revision
    }

    /// Reads through the handle: the owned document, or the shared cache entry
    /// of its path (loaded on demand, `#include` resolved).
    fn with_document<R>(&mut self, id: u64, f: impl FnOnce(&LtxDocument) -> R) -> Result<R, String> {
        self.touch(id);
        let (key, loc, owned, known_existing) = {
            let handle = self.handles.get(&id).ok_or_else(not_open)?;
            (
                handle.key.clone(),
                handle.loc.clone(),
                handle.owned.is_some(),
                handle.known_existing,
            )
        };
        if owned {
            let handle = self.handles.get(&id).ok_or_else(not_open)?;
            let owned = handle.owned.as_ref().ok_or_else(not_open)?;
            return Ok(f(&owned.doc));
        }
        if key.is_empty() {
            return Err(not_open());
        }
        if !self.files.contains_key(&key) {
            let loc = loc.ok_or_else(not_open)?;
            let (doc, existing) = match self.read_source(&loc, known_existing)? {
                Some(bytes) => {
                    let (text, _) = gwe_assets::decode_ltx_bytes(&bytes);
                    (self.vfs.parse_document(&text, &loc), true)
                }
                None => (LtxDocument::default(), false),
            };
            if existing {
                if let Some(handle) = self.handles.get_mut(&id) {
                    handle.known_existing = true;
                }
            }
            self.files.insert(key.clone(), Arc::new(doc));
        }
        let cached = self.files.get(&key).ok_or_else(not_open)?;
        Ok(f(cached))
    }

    /// Gives the handle its own copy (editor + parsed view) of its file.
    fn ensure_owned(&mut self, id: u64) -> Result<(), String> {
        self.touch(id);
        let (key, loc, readonly, has_owned, known_existing) = {
            let handle = self.handles.get(&id).ok_or_else(not_open)?;
            (
                handle.key.clone(),
                handle.loc.clone(),
                handle.readonly,
                handle.owned.is_some(),
                handle.known_existing,
            )
        };
        if has_owned {
            return Ok(());
        }
        let (mut editor, existing) = match &loc {
            Some(loc) => match self.read_source(loc, known_existing)? {
                Some(bytes) => (LtxEditor::from_bytes(&bytes), true),
                None => (LtxEditor::default(), false),
            },
            None => (LtxEditor::default(), false),
        };
        editor.set_readonly(readonly);
        let text = editor.to_text();
        let doc = match &loc {
            Some(loc) => self.vfs.parse_document(&text, loc),
            None => self.vfs.parse_config_text(&text),
        };
        // The owned edits start from the revision the file is at right now.
        let base_revision = self.revision_of(&key);
        if let Some(handle) = self.handles.get_mut(&id) {
            handle.owned = Some(Owned {
                editor,
                doc: Arc::new(doc),
            });
            if existing {
                handle.known_existing = true;
            }
            handle.base_revision = base_revision;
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
        owned.doc = Arc::new(match &loc {
            Some(loc) => vfs.parse_document(&text, loc),
            None => vfs.parse_config_text(&text),
        });
        Ok(result)
    }

    /// Writes the handle to `path` (or its own path) and rebinds it there.
    ///
    /// * Plan 64 F1 — a handle without its own edits is a copy of its source
    ///   file: the source has to be read successfully (an empty file is a
    ///   successful read), otherwise the save fails before the destination is
    ///   touched and before the handle is rebound.
    /// * Plan 64 F3 — after a successful write the editor and the parsed view
    ///   share one revision bound to the new address, the clean cached
    ///   documents (the `#include` parents among them) are dropped so the next
    ///   read sees the new content, and a `Both` save that only landed in one
    ///   copy says which one and leaves the handle where it was.
    /// * Plan 64 F3 — an edited handle saving onto the key it was created from
    ///   while another save already bumped that key's revision is a conflict.
    fn save(&mut self, id: u64, path: Option<&str>, direct: bool) -> Result<(), String> {
        self.touch(id);
        let (handle_key, handle_loc, owned, known_existing, base_revision) = {
            let handle = self.handles.get(&id).ok_or_else(not_open)?;
            (
                handle.key.clone(),
                handle.loc.clone(),
                handle.owned.is_some(),
                handle.known_existing,
                handle.base_revision,
            )
        };
        // 1. The bytes to write: the handle's own edits, or the source file
        //    read right now — never an empty stand-in for a failed read.
        let bytes = if owned {
            let handle = self.handles.get(&id).ok_or_else(not_open)?;
            let owned = handle.owned.as_ref().ok_or_else(not_open)?;
            owned.editor.to_bytes()
        } else {
            let loc = handle_loc.clone().ok_or_else(not_open)?;
            match self.read_source(&loc, known_existing)? {
                Some(bytes) => bytes,
                None => {
                    return Err(format!(
                        "cannot save '{}': nothing was read (the file does not exist and the handle has no edits)",
                        loc.key()
                    ))
                }
            }
        };
        // 2. Resolve the destination before any write.
        let dest = match path {
            Some(path) => self.vfs.resolve(path)?,
            None => handle_loc.clone().ok_or_else(|| {
                "ini_file:save(): the handle has no file name (created from text)".to_owned()
            })?,
        };
        let dest_key = dest.key();
        // 3. Revision conflict: an edited handle must not silently overwrite a
        //    newer save of the same key by another handle.
        if owned && dest_key == handle_key {
            let current = self.revision_of(&dest_key);
            if current != base_revision {
                return Err(format!(
                    "cannot save '{}': conflict (the file was saved again by another handle: revision {current}, this handle is based on revision {base_revision})",
                    dest_key
                ));
            }
        }
        // 4. Write.
        let report = if direct {
            self.vfs.write_loc_direct(&dest, &bytes)
        } else {
            self.vfs.write_loc(&dest, &bytes)
        };
        if !report.outcome.any() {
            return Err(report
                .error
                .unwrap_or_else(|| format!("cannot write '{dest_key}'")));
        }
        // 5. At least one copy landed: every clean cached document is stale
        //    (include parents resolved their children through it) and the key
        //    has a new revision.
        self.files.clear();
        let revision = self.bump_revision(&dest_key);
        if let Some(error) = report.error {
            // Partial save (`Both`): only the copy that landed changed; the
            // handle keeps its old binding and nothing is hidden.
            return Err(error);
        }
        let (text, _) = gwe_assets::decode_ltx_bytes(&bytes);
        let saved = Arc::new(self.vfs.parse_document(&text, &dest));
        // The shared entry reflects the effective read priority (overlay
        // first) — what a fresh handle or a restarted process would see
        // (plan 64 F3, layered boundary).
        let effective = match self.vfs.read_loc_explicit(&dest) {
            ReadOutcome::Bytes(fresh) if fresh != bytes => {
                let (text, _) = gwe_assets::decode_ltx_bytes(&fresh);
                Arc::new(self.vfs.parse_document(&text, &dest))
            }
            _ => saved.clone(),
        };
        self.files.insert(dest_key.clone(), effective);
        // 6. Rebind the handle; its own parsed view is the saved text at the
        //    new address (one revision shared by editor and document).
        if let Some(handle) = self.handles.get_mut(&id) {
            handle.key = dest_key;
            handle.loc = Some(dest);
            handle.known_existing = true;
            handle.base_revision = revision;
            if let Some(owned) = handle.owned.as_mut() {
                owned.doc = saved;
            }
        }
        Ok(())
    }

    /// Drops the cached document of the handle's path and re-reads it.
    fn reload(&mut self, id: u64) -> Result<(), String> {
        self.touch(id);
        let (key, loc, known_existing) = {
            let handle = self.handles.get(&id).ok_or_else(not_open)?;
            (
                handle.key.clone(),
                handle.loc.clone(),
                handle.known_existing,
            )
        };
        if key.is_empty() {
            return Ok(());
        }
        // Read before dropping the cache entry: a failed read (a vanished
        // source) leaves the previous document in place.
        let (doc, existing) = match &loc {
            Some(loc) => match self.read_source(loc, known_existing)? {
                Some(bytes) => {
                    let (text, _) = gwe_assets::decode_ltx_bytes(&bytes);
                    (self.vfs.parse_document(&text, loc), true)
                }
                None => (LtxDocument::default(), false),
            },
            None => (LtxDocument::default(), false),
        };
        self.files.insert(key, Arc::new(doc));
        if let Some(handle) = self.handles.get_mut(&id) {
            handle.owned = None;
            if existing {
                handle.known_existing = true;
            }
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
            revisions: BTreeMap::new(),
            next_revision: 0,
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
