//! `ScriptEngine` / `ScriptHost` traits: the object-safe boundary the engine uses.
//!
//! # Queue classes (plan 80A contract)
//!
//! Every queue that carries work between the world and a script VM belongs to
//! exactly one delivery class (plan 80 §7); the class fixes what happens when
//! the queue is full and what a snapshot has to restore:
//!
//! | class | when full | restore |
//! |---|---|---|
//! | mandatory fact, confirmed command | reserve space before the action, refuse the command without room | recorded result / transition id, de-duplicated |
//! | last value wins | coalesce by key + generation, count the replacements | snapshot of the current value |
//! | control front, ownership change | check the context, keep releases, drop only pending actions of the old context | resync the physical state |
//! | frame effect | bounded age, evict by significance | never replay an old sound/effect |
//! | service (completion, unsubscribe, close) | own reserve, guaranteed exit without waiting on the same thread | check token and revision |
//!
//! Mapping of this boundary (80A, behaviour unchanged):
//!
//! * [`ScriptHost::emit`] — one MPSC input of the VM, non-blocking; the
//!   queued [`EventBatch`] records are **service** work carrying facts and
//!   frame effects in arrival order. There is no cap on the input and no
//!   reject counter (L4).
//! * [`ScriptHost::drain_events`] with [`DrainBudget`] — a quota of the
//!   *call*, not of the queue: events over `max_events` stay queued and
//!   `budget_exhausted` reports it, `skipped` counts the records no handler
//!   subscribed to (the one explicit drop), `failed` counts handler errors.
//! * The documented promise of `emit` — "delivered on the next
//!   `drain_events` call" — does not hold under a limited budget and when
//!   the VM keeps generating work (L1); `has_pending_events` drains the
//!   channel to answer (L1/L4).
//! * [`DrainStats`] has no per-reason reject counters yet; 80C adds them.

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use crate::capabilities::{ScriptCapabilities, VmConfig};
use crate::error::ScriptResult;
use crate::event::EventBatch;
use crate::value::ScriptValue;

/// Identifier of a VM instance, unique within one engine.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct VmId(pub u32);

/// A host-native function callable from scripts.
///
/// It runs on the VM thread, synchronously, when script code calls it, and
/// must not block on the engine's frame (use command/event queues to hand work
/// back to the world).
pub type NativeFn = Arc<dyn Fn(&[ScriptValue]) -> ScriptResult<ScriptValue> + Send + Sync + 'static>;

/// Budget for a single [`ScriptHost::drain_events`] call.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct DrainBudget {
    /// Maximum number of events to deliver in this drain (`None` = all queued).
    pub max_events: Option<usize>,
    /// Maximum wall-clock time to spend in this drain (`None` = no limit).
    pub max_time: Option<Duration>,
}

impl DrainBudget {
    /// Process everything that is queued.
    pub const UNLIMITED: Self = Self {
        max_events: None,
        max_time: None,
    };

    /// Cap the number of events per drain.
    pub fn with_max_events(mut self, max_events: usize) -> Self {
        self.max_events = Some(max_events);
        self
    }

    /// Cap the wall-clock time per drain.
    pub fn with_max_time(mut self, max_time: Duration) -> Self {
        self.max_time = Some(max_time);
        self
    }
}

/// Statistics of one [`ScriptHost::drain_events`] call.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct DrainStats {
    /// Number of queued batches touched by this drain.
    pub batches: u32,
    /// Events taken from the queue (fully or partially delivered).
    pub events: u64,
    /// Handler invocations performed.
    pub deliveries: u64,
    /// Events dropped because no handler is subscribed to their name.
    pub skipped: u64,
    /// Handler invocations that raised an error (the drain continues).
    pub failed: u64,
    /// `true` when the budget stopped the drain before the queue was empty.
    pub budget_exhausted: bool,
    /// Wall-clock time spent inside the drain.
    pub elapsed: Duration,
}

/// Report of a hot-reload operation.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ReloadReport {
    /// Module name.
    pub module: String,
    /// A previous version existed and was replaced.
    pub reloaded: bool,
    /// The old version's `on_unload` hook ran.
    pub unloaded: bool,
    /// The new version's `on_load` hook ran.
    pub loaded: bool,
}

/// Factory of scripting VMs.
///
/// The engine holds one `ScriptEngine` per backend and asks it for VMs. All
/// VMs run on their own dedicated threads; the engine never executes script
/// code on its own worker threads.
pub trait ScriptEngine: Send + Sync {
    /// Capabilities of VMs created by this engine.
    fn capabilities(&self) -> ScriptCapabilities;

    /// Creates a new VM on a dedicated thread and returns its handle.
    ///
    /// Fails with [`crate::ScriptError::Native`]/[`crate::ScriptError::Compile`]
    /// if the VM cannot be initialised; the spawned thread is joined in that case.
    fn spawn_vm(&self, config: VmConfig) -> ScriptResult<Arc<dyn ScriptHost>>;
}

/// Handle to one scripting VM living on its own thread.
///
/// All methods are thread-safe; they enqueue a command for the VM thread and
/// block until it completes, except [`ScriptHost::emit`], which only enqueues
/// an event batch and returns immediately. Commands are executed strictly in
/// submission order on the VM thread; the VM is never entered concurrently.
pub trait ScriptHost: Send + Sync {
    /// Unique id of this VM.
    fn id(&self) -> VmId;

    /// Capabilities of this VM.
    fn capabilities(&self) -> ScriptCapabilities;

    // ---- source execution -------------------------------------------------

    /// Compiles and runs `source` as a chunk in the global environment,
    /// returning its first result ([`ScriptValue::Nil`] when nothing is returned).
    fn eval(&self, source: &str) -> ScriptResult<ScriptValue>;

    /// Loads (or first-defines) a module from source text.
    ///
    /// The chunk runs in its own environment table; its returned table (or the
    /// environment itself) becomes the module export, also bound to the global
    /// of the same name. Fails if a module with that name already exists —
    /// use [`ScriptHost::reload_module`] for that.
    fn load_module(&self, name: &str, source: &str) -> ScriptResult<()>;

    /// Reads `path` from disk and loads it as a module named after the file
    /// stem (`hud.lua` → `hud`). Returns the module name.
    fn load_module_file(&self, path: &Path) -> ScriptResult<String>;

    /// Hot-reloads an existing module from source text.
    ///
    /// The old version's `on_unload` hook runs first, its event subscriptions
    /// are dropped, then the new source is compiled in a fresh environment and
    /// its `on_load` hook runs. On any failure the previous version stays
    /// active (subscriptions and global restored) and the error is returned.
    fn reload_module(&self, name: &str, source: &str) -> ScriptResult<ReloadReport>;

    /// Reads `path` from disk and hot-reloads the module named after the file stem.
    fn reload_module_file(&self, path: &Path) -> ScriptResult<ReloadReport>;

    /// Unloads a module: runs its `on_unload` hook, drops its subscriptions and
    /// clears its global.
    fn unload_module(&self, name: &str) -> ScriptResult<()>;

    /// Names of all loaded modules.
    fn module_names(&self) -> ScriptResult<Vec<String>>;

    // ---- functions --------------------------------------------------------

    /// Registers a native function under a global (dot-separated) name, e.g.
    /// `"print"`, `"log"`, `"world.spawn"`. Missing intermediate tables are created.
    fn register_fn(&self, name: &str, function: NativeFn) -> ScriptResult<()>;

    /// Calls a script function by path (`"update"`, `"hud.refresh"`, ...) with
    /// the given arguments and returns its first result.
    fn call(&self, function: &str, args: &[ScriptValue]) -> ScriptResult<ScriptValue>;

    // ---- events -----------------------------------------------------------

    /// Subscribes the script function at `function` (global/module path) to
    /// an event name. Equivalent to Lua `on(event, function)`.
    fn subscribe(&self, event: &str, function: &str) -> ScriptResult<()>;

    /// Number of functions subscribed to `event`.
    fn subscriber_count(&self, event: &str) -> ScriptResult<usize>;

    /// Enqueues an event batch. Non-blocking: events are delivered by the VM
    /// thread on the next [`ScriptHost::drain_events`] call.
    fn emit(&self, batch: EventBatch) -> ScriptResult<()>;

    /// Delivers queued events to subscribed handlers on the VM thread.
    fn drain_events(&self, budget: DrainBudget) -> ScriptResult<DrainStats>;

    // ---- lifecycle --------------------------------------------------------

    /// Stops the VM thread and joins it. Idempotent; later calls fail with
    /// [`crate::ScriptError::Closed`].
    fn shutdown(&self) -> ScriptResult<()>;
}
