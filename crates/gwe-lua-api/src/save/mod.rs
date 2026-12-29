//! Lua save layer `gwe.save.*` (plan 44, stage 44C).
//!
//! # Lua surface
//!
//! | Lua | Meaning |
//! |---|---|
//! | `gwe.save.on_save(fn)` | registers an `on_save(writer)` hook (module-owned when called from a module chunk / `on_load`) |
//! | `gwe.save.on_load(fn)` | registers an `on_load(reader)` hook |
//! | `gwe.save.slot()` | current slot name (`nil` when no slot is set by the host) |
//! | `gwe.save.is_loading()` | `true` while `on_load` hooks run |
//! | `gwe.save.write(name, fn)` | inside `on_save`: writes a named raw block (`fn(writer)`) |
//! | `gwe.save.read(name)` | inside `on_load`: binary string of a saved block, or `nil` |
//!
//! ## Writer (`w`, passed to `on_save` / `gwe.save.write`)
//!
//! `w:u8(v) w:i8(v) w:u16(v) w:i16(v) w:u32(v) w:i32(v) w:u64(v) w:i64(v)
//! w:f32(v) w:f64(v) w:bool(v) w:string(s) w:bytes(b) w:vec2(x,y)
//! w:vec3(x,y,z) w:table(t[, opts]) w:len() w:raw()`.
//!
//! * integers are range checked (`u8` 0..255, `i16` -32768..32767, ...), a
//!   violation is a Lua error carrying the method name;
//! * `u64`/`i64` accept an integer number or a decimal string (LuaJIT numbers
//!   are doubles: use `"18446744073709551615"` for exact 64-bit values);
//! * `f32`/`f64` write raw IEEE-754 bits (NaN/Inf/-0.0 preserved);
//! * `string` writes `u32` length + UTF-8; `bytes` writes `u32` length + raw
//!   bytes (binary strings with `\0` and any byte are allowed — they cross
//!   the script boundary latin-1 mapped, see [`io`]);
//! * `vec2`/`vec3` write 2/3 `f64` values;
//! * `table` serializes pure data (booleans, numbers, strings, tables with
//!   number/string/boolean keys) in the canonical format of
//!   [`gwe_save::value`]; `opts = { cycles = false }` rejects cycles while
//!   still writing shared references through the ref table;
//! * `len()` returns bytes written, `raw()` a binary copy of the buffer.
//!
//! ## Reader (`r`, passed to `on_load`)
//!
//! `r:u8() r:i8() r:u16() r:i16() r:u32() r:i32() r:u64() r:i64() r:u64str()
//! r:i64str() r:f32() r:f64() r:bool() r:string() r:bytes() r:vec2()
//! r:vec3() r:table() r:remaining() r:eof()`. Every read is bounds checked:
//! reading past the end is a Lua error, never a panic. `r:u64()`/`r:i64()`
//! return Lua numbers (exact up to 2^53); `r:u64str()`/`r:i64str()` return
//! the exact decimal string. `r:string()` rejects invalid UTF-8; `r:bytes()`
//! returns arbitrary binary bytes; `r:vec2()`/`r:vec3()` return multiple
//! values (`x, y` / `x, y, z`).
//!
//! # Hooks and the `Lua` section
//!
//! Hooks are kept per VM in registration order and attributed to the module
//! that was active when they were registered (`__gwe_module`): a module's
//! first hook is named after the module (`"mod_a"`), further hooks of the
//! same module are `"mod_a#2"`, `"mod_a#3"`, ...; hooks registered outside a
//! module (eval) are named `"global"`, `"global#2"`, ... The hook name is the
//! name of the Lua block of the `Lua` container section
//! ([`gwe_save::lua::LuaSection`]): `on_save` hook *k* of a module writes
//! hook block *k*, and `on_load` hook *k* of the same module receives a
//! reader over that block. Keep the same number of `on_save` and `on_load`
//! hooks in a module; a `on_load` hook without a saved block is skipped and
//! reported in [`LoadReport::missing_blocks`], a saved block without an
//! `on_load` hook is reported in [`LoadReport::orphan_blocks`].
//!
//! Hook errors never break the save (plan §1.3): every hook runs under
//! `pcall`, a failure is logged as `WARN` and reported in
//! [`SaveCollection::failures`] / [`LoadReport::failures`]; the other hooks
//! still run. A failed `on_save` hook stores nothing (its partial bytes and
//! any raw blocks it wrote are dropped); a failed `on_load` hook leaves the
//! module state as it was.
//!
//! # Host integration
//!
//! [`LuaSave`] is the host-side handle owned by [`crate::LuaApi`]
//! (`LuaApi::save()`); the application save loader (stage 44B wiring) drives
//! it:
//!
//! 1. `api.save().set_slot(Some("quick"))`;
//! 2. `let collected = api.save().collect_save_sections()?;` — runs the
//!    `on_save` hooks and returns [`SaveCollection::section`] (a
//!    [`gwe_save::LuaSection`]); store it with
//!    [`SaveCollection::to_section`] as the `Lua` container section;
//! 3. on load: decode the `Lua` section and call
//!    `api.save().invoke_load_hooks(&lua_section)?` after the world state was
//!    restored.
//!
//! [`LuaApi::unload_module`](crate::LuaApi::unload_module) drops the module's
//! hooks; hot reload brackets the reload with
//! [`LuaSave::begin_module_reload`] / [`LuaSave::finish_module_reload`] so
//! the new version's hooks replace the old ones.

mod io;
#[cfg(test)]
mod tests;

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicU32, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use gwe_save::lua::{LuaBlock, LuaSection, BLOCK_FORMAT_VERSION};
use gwe_save::{Limits, SaveError, Section};
use gwe_script::{NativeFn, ObjectRef, ScriptError, ScriptHost, ScriptResult, ScriptValue};

use crate::error::LuaApiError;
use io::{latin1_from_bytes, ReaderHandle, WriterHandle};

/// One failed hook invocation (logged as `WARN`, the save/load continues).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SaveHookFailure {
    /// Hook name (the Lua block name, e.g. `"mod_a"` or `"mod_a#2"`).
    pub hook: String,
    /// Owning module, `None` for hooks registered outside a module.
    pub module: Option<String>,
    /// Error text raised by the hook.
    pub error: String,
}

/// A saved Lua block whose `on_load` hook did not read it to the end.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UnconsumedBlock {
    /// Hook name.
    pub hook: String,
    /// Bytes the hook left unread.
    pub remaining: usize,
}

/// Result of [`LuaSave::collect_save_sections`]: the blocks written by the
/// `on_save` hooks plus the hook failures (the save itself still succeeds).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SaveCollection {
    /// `on_save` hooks that completed.
    pub hooks_called: usize,
    /// Hooks that raised an error (their bytes were dropped).
    pub failures: Vec<SaveHookFailure>,
    /// Blocks to store in the `Lua` container section.
    pub section: LuaSection,
}

impl SaveCollection {
    /// Encodes [`Self::section`] as the `Lua` container section.
    pub fn to_section(&self, limits: &Limits) -> Result<Section, SaveError> {
        self.section.to_section(limits)
    }
}

/// Result of [`LuaSave::invoke_load_hooks`].
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct LoadReport {
    /// `on_load` hooks that completed.
    pub hooks_called: usize,
    /// Hooks that raised an error.
    pub failures: Vec<SaveHookFailure>,
    /// `on_load` hooks that found no saved block (not called; the module
    /// starts with a fresh state).
    pub missing_blocks: Vec<String>,
    /// Hooks that did not read their whole block.
    pub unconsumed: Vec<UnconsumedBlock>,
    /// Saved hook blocks that no `on_load` hook claimed.
    pub orphan_blocks: Vec<String>,
}

/// One row of `gwe.save._hook_info`.
struct HookInfo {
    name: String,
    module: Option<String>,
}

/// Kind of one save/load transaction.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum TxKind {
    /// `collect_save_sections`: `on_save` hooks write blocks.
    Save,
    /// `invoke_load_hooks`: `on_load` hooks read blocks.
    Load,
}

/// Build context of exactly one transaction (plan 62 §7 Q3.4): the captured
/// raw blocks and the pending writer handles belong to the transaction that
/// created them, keyed by its id, so two interleaved transactions (two `LuaApi`
/// clones sharing one VM) never share, overwrite or clear each other's state.
struct SaveTx {
    kind: TxKind,
    /// Raw blocks captured by `gwe.save.write` (save) / blocks visible to
    /// `gwe.save.read` (load).
    blocks: Vec<LuaBlock>,
    /// Writer handles created by `gwe.save.write` inside this transaction.
    writers: HashMap<u32, Arc<WriterHandle>>,
}

impl SaveTx {
    fn new(kind: TxKind, blocks: Vec<LuaBlock>) -> Self {
        Self {
            kind,
            blocks,
            writers: HashMap::new(),
        }
    }
}

/// Removes the transaction context when the host call leaves (normal return,
/// error or unwind), so a failed/cancelled transaction leaves no state behind
/// and a retry starts clean.
struct TxGuard<'a> {
    inner: &'a Arc<SaveInner>,
    id: u64,
}

impl TxGuard<'_> {
    fn id(&self) -> u64 {
        self.id
    }
}

impl Drop for TxGuard<'_> {
    fn drop(&mut self) {
        self.inner.end_tx(self.id);
    }
}

/// State shared by the natives, the Lua prelude and [`LuaSave`].
struct SaveInner {
    slot: Mutex<Option<String>>,
    /// Number of load transactions currently running (`gwe.save.is_loading()`).
    active_loads: AtomicUsize,
    limits: Mutex<Limits>,
    next_writer_id: AtomicU32,
    next_tx_id: AtomicU64,
    /// Active transaction contexts by transaction id.
    txs: Mutex<HashMap<u64, SaveTx>>,
}

impl SaveInner {
    fn new() -> Self {
        Self {
            slot: Mutex::new(None),
            active_loads: AtomicUsize::new(0),
            limits: Mutex::new(Limits::default()),
            next_writer_id: AtomicU32::new(1),
            next_tx_id: AtomicU64::new(1),
            txs: Mutex::new(HashMap::new()),
        }
    }

    fn limits(&self) -> Limits {
        self.limits
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    fn txs(&self) -> std::sync::MutexGuard<'_, HashMap<u64, SaveTx>> {
        self.txs
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Starts a transaction context; the returned guard removes it on drop.
    fn begin_tx(self: &Arc<Self>, kind: TxKind, blocks: Vec<LuaBlock>) -> TxGuard<'_> {
        let id = self.next_tx_id.fetch_add(1, Ordering::Relaxed);
        if kind == TxKind::Load {
            self.active_loads.fetch_add(1, Ordering::SeqCst);
        }
        self.txs().insert(id, SaveTx::new(kind, blocks));
        TxGuard {
            inner: self,
            id,
        }
    }

    fn end_tx(&self, id: u64) {
        let removed = self.txs().remove(&id);
        if matches!(removed, Some(tx) if tx.kind == TxKind::Load) {
            self.active_loads.fetch_sub(1, Ordering::SeqCst);
        }
    }

    /// Takes the blocks captured by a save transaction (leaving it empty).
    fn take_tx_blocks(&self, id: u64) -> Vec<LuaBlock> {
        self.txs()
            .get_mut(&id)
            .map(|tx| std::mem::take(&mut tx.blocks))
            .unwrap_or_default()
    }

    fn tx_block_count(&self, id: u64) -> usize {
        self.txs().get(&id).map(|tx| tx.blocks.len()).unwrap_or(0)
    }

    /// Drops the raw blocks a failed hook wrote.
    fn rollback_tx(&self, id: u64, blocks_len: usize) {
        if let Some(tx) = self.txs().get_mut(&id) {
            tx.blocks.truncate(blocks_len);
        }
    }
}

/// Host-side handle of the `gwe.save.*` layer (owned by [`crate::LuaApi`]).
///
/// Cheap to clone (`Arc` inside); all methods are safe to call from the host
/// thread and drive the VM through the scripting host.
#[derive(Clone)]
pub struct LuaSave {
    host: Arc<dyn ScriptHost>,
    inner: Arc<SaveInner>,
}

fn native<F>(function: F) -> NativeFn
where
    F: Fn(&[ScriptValue]) -> ScriptResult<ScriptValue> + Send + Sync + 'static,
{
    Arc::new(function)
}

/// Error text of `gwe.save.write` called outside a save transaction.
const NO_SAVE_IN_PROGRESS: &str =
    "gwe.save.write: no save is in progress (call it from an on_save hook)";

/// Transaction id argument passed by the Lua prelude (`nil` outside a hook).
fn tx_id_arg(args: &[ScriptValue], index: usize) -> Option<u64> {
    match args.get(index) {
        Some(ScriptValue::Int(id)) if *id >= 0 => Some(*id as u64),
        _ => None,
    }
}

fn limits_table(limits: &Limits) -> ScriptValue {
    ScriptValue::Table(vec![
        (
            ScriptValue::Str("max_block_bytes".into()),
            ScriptValue::Int(limits.max_block_bytes as i64),
        ),
        (
            ScriptValue::Str("max_section_bytes".into()),
            ScriptValue::Int(limits.max_section_bytes as i64),
        ),
        (
            ScriptValue::Str("max_string_bytes".into()),
            ScriptValue::Int(limits.max_string_bytes as i64),
        ),
        (
            ScriptValue::Str("max_table_depth".into()),
            ScriptValue::Int(limits.max_table_depth as i64),
        ),
        (
            ScriptValue::Str("max_table_entries".into()),
            ScriptValue::Int(limits.max_table_entries as i64),
        ),
        (
            ScriptValue::Str("max_tables".into()),
            ScriptValue::Int(limits.max_tables as i64),
        ),
        (
            ScriptValue::Str("allow_cycles".into()),
            ScriptValue::Bool(limits.allow_cycles),
        ),
    ])
}

fn register_natives(
    host: &Arc<dyn ScriptHost>,
    inner: &Arc<SaveInner>,
) -> Result<(), LuaApiError> {
    {
        let inner = inner.clone();
        host.register_fn(
            "gwe.save._slot",
            native(move |_args| {
                let slot = inner
                    .slot
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                Ok(match slot.as_ref() {
                    Some(name) => ScriptValue::Str(name.clone()),
                    None => ScriptValue::Nil,
                })
            }),
        )?;
    }
    {
        let inner = inner.clone();
        host.register_fn(
            "gwe.save._is_loading",
            native(move |args| {
                let loading = tx_id_arg(args, 0).is_some_and(|id| {
                    inner
                        .txs()
                        .get(&id)
                        .is_some_and(|tx| tx.kind == TxKind::Load)
                });
                Ok(ScriptValue::Bool(loading))
            }),
        )?;
    }
    {
        let inner = inner.clone();
        host.register_fn(
            "gwe.save._limits",
            native(move |_args| Ok(limits_table(&inner.limits()))),
        )?;
    }
    {
        let inner = inner.clone();
        host.register_fn(
            "gwe.save._new_writer",
            native(move |args| {
                let Some(tx_id) = tx_id_arg(args, 0) else {
                    return Err(ScriptError::native(NO_SAVE_IN_PROGRESS));
                };
                let limits = inner.limits();
                let id = inner.next_writer_id.fetch_add(1, Ordering::SeqCst);
                let handle = Arc::new(WriterHandle::new(
                    limits.max_block_bytes,
                    limits.max_string_bytes,
                ));
                {
                    let mut txs = inner.txs();
                    let Some(tx) = txs.get_mut(&tx_id) else {
                        return Err(ScriptError::native(NO_SAVE_IN_PROGRESS));
                    };
                    if tx.kind != TxKind::Save {
                        return Err(ScriptError::native(NO_SAVE_IN_PROGRESS));
                    }
                    tx.writers.insert(id, handle.clone());
                }
                Ok(ScriptValue::Table(vec![
                    (ScriptValue::Str("id".into()), ScriptValue::Int(i64::from(id))),
                    (ScriptValue::Str("handle".into()), ScriptValue::Object(handle)),
                ]))
            }),
        )?;
    }
    {
        let inner = inner.clone();
        host.register_fn(
            "gwe.save._capture_raw",
            native(move |args| {
                let Some(ScriptValue::Str(name)) = args.first() else {
                    return Err(ScriptError::native(
                        "gwe.save.write: name must be a non-empty string",
                    ));
                };
                let name = name.clone();
                let id = match args.get(1) {
                    Some(ScriptValue::Int(id)) if *id >= 0 && *id <= i64::from(u32::MAX) => *id as u32,
                    _ => {
                        return Err(ScriptError::native(
                            "gwe.save.write: invalid writer handle",
                        ))
                    }
                };
                gwe_save::lua::validate_block_name(&name)
                    .map_err(|error| ScriptError::native(format!("gwe.save.write: {error}")))?;
                let limits = inner.limits();
                let mut txs = inner.txs();
                let Some(tx_id) = tx_id_arg(args, 2) else {
                    return Err(ScriptError::native(NO_SAVE_IN_PROGRESS));
                };
                let Some(tx) = txs.get_mut(&tx_id) else {
                    return Err(ScriptError::native(NO_SAVE_IN_PROGRESS));
                };
                if tx.kind != TxKind::Save {
                    return Err(ScriptError::native(NO_SAVE_IN_PROGRESS));
                }
                let handle = tx.writers.remove(&id).ok_or_else(|| {
                    ScriptError::native("gwe.save.write: writer handle is no longer valid")
                })?;
                let data = handle.bytes();
                if data.len() > limits.max_block_bytes {
                    return Err(ScriptError::native(format!(
                        "gwe.save.write: block `{name}` is {} bytes (limit {})",
                        data.len(),
                        limits.max_block_bytes
                    )));
                }
                if tx.blocks.iter().any(|block| block.name == name) {
                    return Err(ScriptError::native(format!(
                        "gwe.save.write: duplicate raw block name `{name}`"
                    )));
                }
                tx.blocks.push(LuaBlock::new(name, data));
                Ok(ScriptValue::Bool(true))
            }),
        )?;
    }
    {
        let inner = inner.clone();
        host.register_fn(
            "gwe.save._read_raw",
            native(move |args| {
                let Some(ScriptValue::Str(name)) = args.first() else {
                    return Err(ScriptError::native(
                        "gwe.save.read: name must be a string",
                    ));
                };
                let Some(tx_id) = tx_id_arg(args, 1) else {
                    return Ok(ScriptValue::Nil);
                };
                let txs = inner.txs();
                let Some(tx) = txs.get(&tx_id) else {
                    return Ok(ScriptValue::Nil);
                };
                if tx.kind != TxKind::Load {
                    return Ok(ScriptValue::Nil);
                }
                Ok(match tx.blocks.iter().find(|block| block.name == *name) {
                    Some(block) => ScriptValue::Str(latin1_from_bytes(&block.data)),
                    None => ScriptValue::Nil,
                })
            }),
        )?;
    }
    Ok(())
}

/// Registers the `gwe.save.*` natives and evaluates the Lua prelude.
pub(crate) fn register(host: &Arc<dyn ScriptHost>) -> Result<LuaSave, LuaApiError> {
    let inner = Arc::new(SaveInner::new());
    register_natives(host, &inner)?;
    host.eval(SAVE_PRELUDE)?;
    Ok(LuaSave {
        host: host.clone(),
        inner,
    })
}

/// Undo mutations to globally reachable Lua tables if the host rejects a
/// later portion of the load. Private closure upvalues are outside this journal.
#[must_use]
// Journal ownership is tied to the calling thread, including rollback in Drop.
pub struct PendingLuaState(Option<Arc<dyn ScriptHost>>, std::marker::PhantomData<std::rc::Rc<()>>);

impl PendingLuaState {
    fn begin(save: &LuaSave, kind: &str) -> Result<Self, LuaApiError> {
        if save.hook_count(kind)? == 0 {
            return Ok(Self(None, std::marker::PhantomData));
        }
        save.host.call("gwe.save._begin_journal", &[])?;
        Ok(Self(Some(save.host.clone()), std::marker::PhantomData))
    }

    pub fn commit(mut self) {
        if let Some(host) = self.0.take() {
            if let Err(error) = host.call("gwe.save._commit_journal", &[]) {
                log::error!("Lua journal commit failed: {error}");
            }
        }
    }
}

impl Drop for PendingLuaState {
    fn drop(&mut self) {
        if let Some(host) = self.0.take() {
            if let Err(error) = host.call("gwe.save._rollback_journal", &[]) {
                log::error!("Lua journal rollback failed: {error}");
            }
        }
    }
}

impl LuaSave {
    /// Current slot name set by the host ([`Self::set_slot`]); `gwe.save.slot()`.
    pub fn slot(&self) -> Option<String> {
        self.inner
            .slot
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    /// Sets (or clears) the slot name returned by `gwe.save.slot()`.
    pub fn set_slot(&self, slot: Option<&str>) {
        *self
            .inner
            .slot
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = slot.map(str::to_owned);
    }

    /// `true` while `on_load` hooks are running (`gwe.save.is_loading()`).
    pub fn is_loading(&self) -> bool {
        self.inner.active_loads.load(Ordering::SeqCst) > 0
    }

    /// Limits currently enforced by the Lua writer/reader and table codec.
    pub fn limits(&self) -> Limits {
        self.inner.limits()
    }

    /// Replaces the limits (block/string size, table depth/entries/tables,
    /// cycles). Lowering them is the way to test over-limit errors.
    pub fn set_limits(&self, limits: Limits) {
        *self
            .inner
            .limits
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = limits;
    }

    /// Number of registered `(on_save, on_load)` hooks.
    pub fn hook_counts(&self) -> Result<(usize, usize), LuaApiError> {
        Ok((
            self.hook_count("save")?,
            self.hook_count("load")?,
        ))
    }

    fn hook_count(&self, kind: &str) -> Result<usize, LuaApiError> {
        let value = self
            .host
            .call("gwe.save._hook_count", &[ScriptValue::Str(kind.to_owned())])?;
        Ok(value.as_i64().unwrap_or(0).max(0) as usize)
    }

    fn hook_info(&self, kind: &str, index: usize) -> Result<HookInfo, LuaApiError> {
        let value = self.host.call(
            "gwe.save._hook_info",
            &[
                ScriptValue::Str(kind.to_owned()),
                ScriptValue::Int(index as i64),
            ],
        )?;
        let name = value
            .table_get("name")
            .and_then(ScriptValue::as_str)
            .ok_or_else(|| {
                ScriptError::native(format!(
                    "gwe.save: `{kind}` hook {index} has no name"
                ))
            })?
            .to_owned();
        let module = value
            .table_get("module")
            .and_then(ScriptValue::as_str)
            .map(str::to_owned);
        Ok(HookInfo { name, module })
    }

    /// Runs every `on_save` hook in registration order and captures one
    /// [`LuaBlock`] per completed hook plus the raw blocks written with
    /// `gwe.save.write`.
    ///
    /// Hook errors are logged (`WARN`), collected in
    /// [`SaveCollection::failures`] and never abort the collection; a failed
    /// hook stores no bytes (its block and any raw blocks it wrote are
    /// dropped). A failure of the scripting host itself (VM closed) is
    /// returned as an error.
    ///
    /// The whole call owns one transaction context keyed by its id (plan 62 §7
    /// Q3.4): the raw blocks and writer handles of this save never mix with an
    /// interleaved save on another [`LuaSave`] clone, and the context is removed
    /// on every exit (result or error) so a retry starts clean.
    pub fn collect_save_sections(&self) -> Result<SaveCollection, LuaApiError> {
        self.collect_save_sections_inner(false)
    }

    /// Required progress hooks may only use the block codec and Lua data.
    /// The caller must discard the transaction on any error.
    pub fn collect_save_sections_strict(&self) -> Result<SaveCollection, LuaApiError> {
        let journal = PendingLuaState::begin(self, "save")?;
        let sections = self.collect_save_sections_inner(true)?;
        journal.commit();
        Ok(sections)
    }

    fn collect_save_sections_inner(&self, strict: bool) -> Result<SaveCollection, LuaApiError> {
        let limits = self.limits();
        let tx = self.inner.begin_tx(TxKind::Save, Vec::new());
        let tx_id = tx.id();
        let count = self.hook_count("save")?;
        let mut hooks_called = 0usize;
        let mut failures: Vec<SaveHookFailure> = Vec::new();
        let mut hooks: Vec<LuaBlock> = Vec::new();
        let mut host_error: Option<LuaApiError> = None;
        for index in 1..=count {
            let info = match self.hook_info("save", index) {
                Ok(info) => info,
                Err(error) => {
                    host_error = Some(error);
                    break;
                }
            };
            let raw_before = self.inner.tx_block_count(tx_id);
            let writer = Arc::new(WriterHandle::new(
                limits.max_block_bytes,
                limits.max_string_bytes,
            ));
            let object: ObjectRef = writer.clone();
            let call = self.host.call(
                if strict { "gwe.save._strict_save" } else { "gwe.save._invoke_save" },
                &[
                    ScriptValue::Int(index as i64),
                    ScriptValue::Object(object),
                    ScriptValue::Int(tx_id as i64),
                ],
            );
            match call {
                Ok(value) => {
                    let ok = value
                        .table_get("ok")
                        .and_then(ScriptValue::as_bool)
                        .unwrap_or(false);
                    if ok {
                        match gwe_save::lua::validate_block_name(&info.name) {
                            Ok(()) => {
                                hooks_called += 1;
                                hooks.push(LuaBlock {
                                    name: info.name,
                                    version: BLOCK_FORMAT_VERSION,
                                    data: writer.bytes(),
                                });
                            }
                            Err(error) => {
                                log::warn!(
                                    target: "gwe_lua",
                                    "gwe.save: on_save hook name rejected: {error}"
                                );
                                failures.push(SaveHookFailure {
                                    hook: info.name,
                                    module: info.module,
                                    error: error.to_string(),
                                });
                            }
                        }
                    } else {
                        let error = value
                            .table_get("err")
                            .and_then(ScriptValue::as_str)
                            .unwrap_or("unknown hook error")
                            .to_owned();
                        match &info.module {
                            Some(module) => log::warn!(
                                target: "gwe_lua",
                                "gwe.save: on_save hook `{}` of module `{module}` failed, its state is skipped: {error}",
                                info.name
                            ),
                            None => log::warn!(
                                target: "gwe_lua",
                                "gwe.save: on_save hook `{}` failed, its state is skipped: {error}",
                                info.name
                            ),
                        }
                        failures.push(SaveHookFailure {
                            hook: info.name,
                            module: info.module,
                            error,
                        });
                        // Drop raw blocks written by the failed hook.
                        self.inner.rollback_tx(tx_id, raw_before);
                    }
                }
                Err(error) => {
                    host_error = Some(error.into());
                    break;
                }
            }
            if strict && !failures.is_empty() {
                break;
            }
        }
        let raw = self.inner.take_tx_blocks(tx_id);
        drop(tx);
        if let Some(error) = host_error {
            return Err(error);
        }
        if strict {
            if let Some(failure) = failures.first() {
                return Err(ScriptError::native(format!("on_save '{}': {}", failure.hook, failure.error)).into());
            }
        }
        Ok(SaveCollection {
            hooks_called,
            failures,
            section: LuaSection { hooks, raw },
        })
    }

    /// Runs every `on_load` hook in registration order, handing hook *k* of a
    /// module a reader over the saved hook block of the same name.
    ///
    /// `gwe.save.is_loading()` is `true` while a hook runs and
    /// `gwe.save.read(name)` returns any block of `section` by name. Hook
    /// errors are logged (`WARN`) and collected in [`LoadReport::failures`];
    /// the remaining hooks still run.
    ///
    /// The visible blocks belong to this call's transaction context keyed by its
    /// id (plan 62 §7 Q3.4): an interleaved load or save on another clone never
    /// sees or replaces them, and the context is removed on every exit.
    pub fn invoke_load_hooks(&self, section: &LuaSection) -> Result<LoadReport, LuaApiError> {
        self.invoke_load_hooks_inner(section, false)
    }

    /// Required progress hooks may only use the block codec and Lua data.
    /// The caller must discard the transaction on any error.
    pub fn invoke_load_hooks_strict(&self, section: &LuaSection) -> Result<LoadReport, LuaApiError> {
        let (report, journal) = self.prepare_load_hooks_strict(section)?;
        journal.commit();
        Ok(report)
    }

    /// Keep the rollback guard alive until the encompassing world install succeeds.
    pub fn prepare_load_hooks_strict(
        &self, section: &LuaSection,
    ) -> Result<(LoadReport, PendingLuaState), LuaApiError> {
        let journal = PendingLuaState::begin(self, "load")?;
        let report = self.invoke_load_hooks_inner(section, true)?;
        Ok((report, journal))
    }

    fn invoke_load_hooks_inner(&self, section: &LuaSection, strict: bool) -> Result<LoadReport, LuaApiError> {
        let limits = self.limits();
        let mut blocks: Vec<LuaBlock> = section.hooks.clone();
        blocks.extend(section.raw.iter().cloned());
        let tx = self.inner.begin_tx(TxKind::Load, blocks);
        let tx_id = tx.id();
        let count = self.hook_count("load")?;
        if strict {
            let names = (1..=count)
                .map(|index| self.hook_info("load", index).map(|info| info.name))
                .collect::<Result<HashSet<_>, _>>()?;
            if names.len() != count || count != section.hooks.len()
                || section.hooks.iter().any(|block| !names.contains(&block.name))
            {
                return Err(ScriptError::native("on_load hooks do not match saved blocks").into());
            }
        }
        let mut hooks_called = 0usize;
        let mut failures: Vec<SaveHookFailure> = Vec::new();
        let mut missing_blocks: Vec<String> = Vec::new();
        let mut unconsumed: Vec<UnconsumedBlock> = Vec::new();
        let mut used: HashSet<String> = HashSet::new();
        let mut host_error: Option<LuaApiError> = None;
        for index in 1..=count {
            let info = match self.hook_info("load", index) {
                Ok(info) => info,
                Err(error) => {
                    host_error = Some(error);
                    break;
                }
            };
            let Some(block) = section.hook(&info.name) else {
                missing_blocks.push(info.name);
                continue;
            };
            if !used.insert(info.name.clone()) {
                // Duplicate hook name (same-generation duplicates cannot be
                // produced by the registry); skip the second one.
                continue;
            }
            let reader = Arc::new(ReaderHandle::new(block.data.clone(), limits.max_string_bytes));
            let object: ObjectRef = reader.clone();
            let call = self.host.call(
                if strict { "gwe.save._strict_load" } else { "gwe.save._invoke_load" },
                &[
                    ScriptValue::Int(index as i64),
                    ScriptValue::Object(object),
                    ScriptValue::Int(tx_id as i64),
                ],
            );
            match call {
                Ok(value) => {
                    let ok = value
                        .table_get("ok")
                        .and_then(ScriptValue::as_bool)
                        .unwrap_or(false);
                    if ok {
                        hooks_called += 1;
                        let remaining = reader.remaining();
                        if remaining > 0 {
                            log::warn!(
                                target: "gwe_lua",
                                "gwe.save: on_load hook `{}` left {remaining} byte(s) unread",
                                info.name
                            );
                            unconsumed.push(UnconsumedBlock {
                                hook: info.name,
                                remaining,
                            });
                        }
                    } else {
                        let error = value
                            .table_get("err")
                            .and_then(ScriptValue::as_str)
                            .unwrap_or("unknown hook error")
                            .to_owned();
                        match &info.module {
                            Some(module) => log::warn!(
                                target: "gwe_lua",
                                "gwe.save: on_load hook `{}` of module `{module}` failed: {error}",
                                info.name
                            ),
                            None => log::warn!(
                                target: "gwe_lua",
                                "gwe.save: on_load hook `{}` failed: {error}",
                                info.name
                            ),
                        }
                        failures.push(SaveHookFailure {
                            hook: info.name,
                            module: info.module,
                            error,
                        });
                    }
                }
                Err(error) => {
                    host_error = Some(error.into());
                    break;
                }
            }
            if strict && (!failures.is_empty() || !unconsumed.is_empty()) {
                break;
            }
        }
        drop(tx);
        if let Some(error) = host_error {
            return Err(error);
        }
        let mut orphan_blocks: Vec<String> = Vec::new();
        for block in &section.hooks {
            if !used.contains(&block.name) {
                log::warn!(
                    target: "gwe_lua",
                    "gwe.save: saved Lua state `{}` has no on_load hook (ignored)",
                    block.name
                );
                orphan_blocks.push(block.name.clone());
            }
        }
        if strict {
            if let Some(failure) = failures.first() {
                return Err(ScriptError::native(format!("{} lua failure(s): on_load '{}': {}", failures.len(), failure.hook, failure.error)).into());
            }
            if hooks_called != count || !unconsumed.is_empty() || !orphan_blocks.is_empty() {
                return Err(ScriptError::native("on_load did not consume all saved blocks").into());
            }
        }
        Ok(LoadReport {
            hooks_called,
            failures,
            missing_blocks,
            unconsumed,
            orphan_blocks,
        })
    }

    /// Drops every hook registered by `module` (called on module unload).
    /// Returns the number of hooks removed.
    pub fn drop_module(&self, module: &str) -> Result<usize, LuaApiError> {
        let value = self
            .host
            .call("gwe.save._drop_module", &[ScriptValue::Str(module.to_owned())])?;
        Ok(value.as_i64().unwrap_or(0).max(0) as usize)
    }

    /// Starts a hot-reload cycle of `module`: hooks the new version registers
    /// from now on belong to the new generation.
    pub fn begin_module_reload(&self, module: &str) -> Result<(), LuaApiError> {
        self.host
            .call("gwe.save._begin_reload", &[ScriptValue::Str(module.to_owned())])?;
        Ok(())
    }

    /// Finishes the reload cycle of `module`: on `commit` the previous
    /// generation's hooks are dropped, otherwise the hooks the new version
    /// registered are dropped. Returns the number of hooks removed.
    pub fn finish_module_reload(&self, module: &str, commit: bool) -> Result<usize, LuaApiError> {
        let value = self.host.call(
            "gwe.save._finish_reload",
            &[ScriptValue::Str(module.to_owned()), ScriptValue::Bool(commit)],
        )?;
        Ok(value.as_i64().unwrap_or(0).max(0) as usize)
    }
}

/// Lua prelude of `gwe.save`: hook registry, writer/reader wrappers, the
/// pure-table codec and the hook invocation glue. Evaluated once by
/// [`register`] after the native `gwe.save._*` functions are registered.
const SAVE_PRELUDE: &str = r##"
gwe = gwe or {}
gwe.save = gwe.save or {}
local save = gwe.save

save.version = 1

-- Native functions registered by the host (gwe-lua-api/src/save/mod.rs).
local native_new_writer = save._new_writer
local native_capture_raw = save._capture_raw
local native_read_raw = save._read_raw
local native_limits = save._limits
local native_slot = save._slot
local native_is_loading = save._is_loading

-- Pure-value table format tags: keep in sync with gwe_save::value::TAG_*.
local TAG_FALSE = 1
local TAG_TRUE = 2
local TAG_INT = 3
local TAG_FLOAT = 4
local TAG_STRING = 5
local TAG_TABLE = 6
local TAG_REF = 7

-- ---- binary <-> UTF-8 boundary mapping --------------------------------------
-- The engine boundary carries UTF-8 strings only; binary Lua strings are
-- mapped byte-for-byte onto the code points U+0000..U+00FF (bytes 0x80..0xFF
-- become two-byte UTF-8 sequences). The Rust side reverses this mapping.
local function bin_to_safe(s)
    if not string.find(s, "[\128-\255]") then
        return s
    end
    return (string.gsub(s, "[\128-\255]", function(c)
        local b = string.byte(c)
        if b < 192 then
            return "\194" .. c
        end
        return "\195" .. string.char(b - 64)
    end))
end

local function safe_to_bin(s)
    if not string.find(s, "[\128-\255]") then
        return s
    end
    s = string.gsub(s, "\195(.)", function(c)
        return string.char(string.byte(c) + 64)
    end)
    return (string.gsub(s, "\194(.)", function(c)
        return string.char(string.byte(c))
    end))
end

-- ---- pure-table codec (format of gwe_save::value) ---------------------------

local encode_table
local decode_table

local function type_rank(value)
    local tv = type(value)
    if tv == "number" then
        return 1
    end
    if tv == "string" then
        return 2
    end
    return 3
end

-- Canonical key order: numbers ascending, strings bytewise, booleans
-- (false, true). Matches `gwe_save::value::Key::cmp`.
local function key_less(a, b)
    local ra, rb = type_rank(a), type_rank(b)
    if ra ~= rb then
        return ra < rb
    end
    if ra == 3 then
        return a == false
    end
    return a < b
end

local function key_desc(k)
    if type(k) == "string" then
        if #k > 24 then
            return "." .. string.sub(k, 1, 24) .. "..."
        end
        return "." .. k
    end
    return "[" .. tostring(k) .. "]"
end

-- Integral numbers in the i64 range (including -0.0) are written as INT;
-- everything else (fractions, +-inf, out-of-range values, the value -0.0) as
-- FLOAT raw bits. Matches `gwe_save::value::NumKey::float`.
local function write_number(raw, n, as_key)
    if n == math.floor(n) and n >= -9223372036854775808.0 and n < 9223372036854775808.0 then
        if not as_key and n == 0 and (1 / n) < 0 then
            raw:u8(TAG_FLOAT)
            raw:f64(n)
            return
        end
        raw:u8(TAG_INT)
        raw:i64(n)
        return
    end
    raw:u8(TAG_FLOAT)
    raw:f64(n)
end

encode_table = function(raw, t, opts)
    if type(t) ~= "table" then
        error("gwe.save: writer:table: expected a table, got " .. type(t), 2)
    end
    if opts ~= nil and type(opts) ~= "table" then
        error("gwe.save: writer:table: options must be a table or nil, got " .. type(opts), 2)
    end
    local limits = native_limits()
    local allow_cycles = limits.allow_cycles
    if opts ~= nil and opts.cycles == false then
        allow_cycles = false
    end
    local max_depth = limits.max_table_depth
    local max_entries = limits.max_table_entries
    local max_tables = limits.max_tables
    local state = { seen = {}, active = {}, next_id = 0, tables = 0, entries = 0 }

    local encode_value

    local function encode_key(key, path)
        local tk = type(key)
        if tk == "number" then
            write_number(raw, key, true)
        elseif tk == "string" then
            raw:u8(TAG_STRING)
            raw:utf8(key)
        else
            raw:u8(key and TAG_TRUE or TAG_FALSE)
        end
        local _ = path
    end

    encode_value = function(value, depth, path)
        local tv = type(value)
        if tv == "boolean" then
            raw:u8(value and TAG_TRUE or TAG_FALSE)
            return
        end
        if tv == "number" then
            write_number(raw, value, false)
            return
        end
        if tv == "string" then
            raw:u8(TAG_STRING)
            raw:utf8(value)
            return
        end
        if tv ~= "table" then
            error("gwe.save: cannot serialize " .. tv .. " at " .. path, 0)
        end
        local known = state.seen[value]
        if known ~= nil then
            if state.active[value] and not allow_cycles then
                error("gwe.save: cannot serialize table: cycle detected at " .. path, 0)
            end
            raw:u8(TAG_REF)
            raw:u32(known)
            return
        end
        if depth > max_depth then
            error("gwe.save: table nesting depth limit " .. max_depth
                .. " exceeded at " .. path, 0)
        end
        if state.tables >= max_tables then
            error("gwe.save: table count limit " .. max_tables
                .. " exceeded at " .. path, 0)
        end
        local keys = {}
        local k = next(value)
        while k ~= nil do
            local tk = type(k)
            if tk == "table" then
                error("gwe.save: cannot serialize table key of type table at "
                    .. path .. " (keys must be numbers, strings or booleans)", 0)
            elseif tk ~= "string" and tk ~= "number" and tk ~= "boolean" then
                error("gwe.save: cannot serialize table key of type " .. tk
                    .. " at " .. path, 0)
            end
            keys[#keys + 1] = k
            k = next(value, k)
        end
        table.sort(keys, key_less)
        state.entries = state.entries + #keys
        if state.entries > max_entries then
            error("gwe.save: table entry limit " .. max_entries
                .. " exceeded at " .. path, 0)
        end
        state.tables = state.tables + 1
        state.seen[value] = state.next_id
        state.next_id = state.next_id + 1
        raw:u8(TAG_TABLE)
        raw:u32(#keys)
        state.active[value] = true
        for i = 1, #keys do
            local key = keys[i]
            local key_path = path .. key_desc(key)
            encode_key(key, key_path)
            encode_value(rawget(value, key), depth + 1, key_path)
        end
        state.active[value] = nil
    end

    encode_value(t, 0, "$")
end

decode_table = function(raw)
    local limits = native_limits()
    local max_depth = limits.max_table_depth
    local max_entries = limits.max_table_entries
    local max_tables = limits.max_tables
    local tables = {}
    local entries_total = 0

    local function read_key()
        local tag = raw:u8()
        if tag == TAG_FALSE then
            return false
        elseif tag == TAG_TRUE then
            return true
        elseif tag == TAG_INT then
            return raw:i64()
        elseif tag == TAG_FLOAT then
            return raw:f64()
        elseif tag == TAG_STRING then
            return raw:utf8()
        end
        error(string.format("gwe.save: reader:table: tag 0x%02x is not a valid table key", tag), 0)
    end

    local read_value
    read_value = function(depth)
        local tag = raw:u8()
        if tag == TAG_FALSE then
            return false
        elseif tag == TAG_TRUE then
            return true
        elseif tag == TAG_INT then
            return raw:i64()
        elseif tag == TAG_FLOAT then
            return raw:f64()
        elseif tag == TAG_STRING then
            return raw:utf8()
        elseif tag == TAG_TABLE then
            if depth > max_depth then
                error("gwe.save: reader:table: nesting depth limit " .. max_depth .. " exceeded", 0)
            end
            if #tables >= max_tables then
                error("gwe.save: reader:table: table count limit " .. max_tables .. " exceeded", 0)
            end
            local count = raw:u32()
            entries_total = entries_total + count
            if entries_total > max_entries then
                error("gwe.save: reader:table: entry limit " .. max_entries .. " exceeded", 0)
            end
            local result = {}
            tables[#tables + 1] = result
            for _ = 1, count do
                local key = read_key()
                result[key] = read_value(depth + 1)
            end
            return result
        elseif tag == TAG_REF then
            local index = raw:u32()
            local target = tables[index + 1]
            if target == nil then
                error("gwe.save: reader:table: dangling table reference " .. tostring(index), 0)
            end
            return target
        end
        error(string.format("gwe.save: reader:table: unknown value tag 0x%02x", tag), 0)
    end

    local root = read_value(0)
    if type(root) ~= "table" then
        error("gwe.save: reader:table: expected a table value, got " .. type(root), 0)
    end
    return root
end

-- ---- writer / reader wrappers -------------------------------------------------

local function make_writer(raw)
    local w = {}
    function w:u8(v) return raw:u8(v) end
    function w:i8(v) return raw:i8(v) end
    function w:u16(v) return raw:u16(v) end
    function w:i16(v) return raw:i16(v) end
    function w:u32(v) return raw:u32(v) end
    function w:i32(v) return raw:i32(v) end
    function w:u64(v) return raw:u64(v) end
    function w:i64(v) return raw:i64(v) end
    function w:f32(v) return raw:f32(v) end
    function w:f64(v) return raw:f64(v) end
    function w:bool(v) return raw:bool(v) end
    function w:string(s)
        if type(s) ~= "string" then
            error("gwe.save: writer:string: expected a string, got " .. type(s), 2)
        end
        return raw:utf8(s)
    end
    function w:bytes(s)
        if type(s) ~= "string" then
            error("gwe.save: writer:bytes: expected a string, got " .. type(s), 2)
        end
        return raw:bin(bin_to_safe(s))
    end
    function w:vec2(x, y) return raw:vec2(x, y) end
    function w:vec3(x, y, z) return raw:vec3(x, y, z) end
    function w:len() return raw:len() end
    function w:raw() return safe_to_bin(raw:raw()) end
    function w:table(t, opts) return encode_table(raw, t, opts) end
    return w
end

local function make_reader(raw)
    local r = {}
    function r:u8() return raw:u8() end
    function r:i8() return raw:i8() end
    function r:u16() return raw:u16() end
    function r:i16() return raw:i16() end
    function r:u32() return raw:u32() end
    function r:i32() return raw:i32() end
    function r:u64() return raw:u64() end
    function r:i64() return raw:i64() end
    function r:u64str() return raw:u64str() end
    function r:i64str() return raw:i64str() end
    function r:f32() return raw:f32() end
    function r:f64() return raw:f64() end
    function r:bool() return raw:bool() end
    function r:string() return raw:utf8() end
    function r:bytes() return safe_to_bin(raw:bin()) end
    function r:vec2()
        local v = raw:vec2()
        return v[1], v[2]
    end
    function r:vec3()
        local v = raw:vec3()
        return v[1], v[2], v[3]
    end
    function r:table() return decode_table(raw) end
    function r:remaining() return raw:remaining() end
    function r:eof() return raw:eof() end
    return r
end

-- ---- hook registry ------------------------------------------------------------

save._save_hooks = save._save_hooks or {}
save._load_hooks = save._load_hooks or {}
save._seq = save._seq or 0
save._reload_cuts = save._reload_cuts or {}

local function hook_list(kind)
    if kind == "load" then
        return save._load_hooks
    end
    return save._save_hooks
end

local owner, bind = __gwe_owner, gwe._bind
local function register_hook(list, fn, api)
    if save._active_tx then error("cannot register hooks during save/load", 2) end
    if type(fn) ~= "function" then
        error("gwe.save." .. api .. ": expected a function, got " .. type(fn), 2)
    end
    local module = owner()
    local base = module or "global"
    local cut = nil
    if module ~= nil then
        cut = save._reload_cuts[module]
    end
    local ordinal = 1
    for i = 1, #list do
        local hook = list[i]
        if hook.base == base and (cut == nil or hook.seq > cut) then
            ordinal = ordinal + 1
        end
    end
    local name = base
    if ordinal > 1 then
        name = base .. "#" .. ordinal
    end
    save._seq = save._seq + 1
    list[#list + 1] = {
        name = name,
        base = base,
        module = module,
        seq = save._seq,
        fn = bind(fn),
    }
    return true
end

function save.on_save(fn)
    return register_hook(save._save_hooks, fn, "on_save")
end

function save.on_load(fn)
    return register_hook(save._load_hooks, fn, "on_load")
end

function save.slot()
    return native_slot()
end

function save.is_loading()
    return native_is_loading(save._active_tx)
end

function save.write(name, fn)
    if type(name) ~= "string" or name == "" then
        error("gwe.save.write: name must be a non-empty string", 2)
    end
    if type(fn) ~= "function" then
        error("gwe.save.write: expected a function, got " .. type(fn), 2)
    end
    local tx = save._active_tx
    local bundle = native_new_writer(tx)
    local w = make_writer(bundle.handle)
    fn(w)
    native_capture_raw(name, bundle.id, tx)
    return true
end

function save.read(name)
    if type(name) ~= "string" then
        error("gwe.save.read: name must be a string", 2)
    end
    local data = native_read_raw(name, save._active_tx)
    if data == nil then
        return nil
    end
    return safe_to_bin(data)
end

-- ---- host helpers (called by gwe-lua-api, not by mods) ------------------------

function save._hook_count(kind)
    return #hook_list(kind)
end

function save._hook_info(kind, index)
    local hook = hook_list(kind)[index]
    if hook == nil then
        return nil
    end
    return { name = hook.name, module = hook.module }
end

function save._drop_module(module)
    if type(module) ~= "string" then
        return 0
    end
    local dropped = 0
    for _, list in ipairs({ save._save_hooks, save._load_hooks }) do
        for i = #list, 1, -1 do
            if list[i].module == module then
                table.remove(list, i)
                dropped = dropped + 1
            end
        end
    end
    return dropped
end

function save._begin_reload(module)
    if type(module) ~= "string" then
        return false
    end
    save._reload_cuts[module] = save._seq
    return true
end

function save._finish_reload(module, commit)
    if type(module) ~= "string" then
        return 0
    end
    local cut = save._reload_cuts[module]
    if cut == nil then
        return 0
    end
    save._reload_cuts[module] = nil
    local dropped = 0
    for _, list in ipairs({ save._save_hooks, save._load_hooks }) do
        for i = #list, 1, -1 do
            local hook = list[i]
            if hook.module == module then
                local drop
                if commit then
                    drop = hook.seq <= cut
                else
                    drop = hook.seq > cut
                end
                if drop then
                    table.remove(list, i)
                    dropped = dropped + 1
                end
            end
        end
    end
    return dropped
end

-- Transaction id of the hook currently running (nil outside a hook). Set for
-- the duration of one hook invocation only, so two interleaved save/load
-- transactions on the same VM never share their raw blocks (plan 62 §7 Q3.4).
save._active_tx = save._active_tx or nil

function save._invoke_save(index, raw, tx)
    local hook = save._save_hooks[index]
    if hook == nil then
        return { ok = false, err = "no on_save hook at index " .. tostring(index) }
    end
    local previous_tx = save._active_tx
    save._active_tx = tx
    local ok, err = pcall(hook.fn, make_writer(raw))
    save._active_tx = previous_tx
    if ok then
        return { ok = true }
    end
    return { ok = false, err = tostring(err) }
end

function save._invoke_load(index, raw, tx)
    local hook = save._load_hooks[index]
    if hook == nil then
        return { ok = false, err = "no on_load hook at index " .. tostring(index) }
    end
    local previous_tx = save._active_tx
    save._active_tx = tx
    local ok, err = pcall(hook.fn, make_reader(raw))
    save._active_tx = previous_tx
    if ok then
        return { ok = true }
    end
    return { ok = false, err = tostring(err) }
end
save._strict_save = save._invoke_save
save._strict_load = save._invoke_load
"##;
