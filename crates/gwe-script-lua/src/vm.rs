//! Lua VM that lives on a dedicated thread and its host-side handle (`LuaHost`).
//!
//! All script execution happens inside the VM thread: host threads only send
//! commands and event batches over channels, so Lua state is never touched
//! from engine worker threads.

use std::cell::{Cell, RefCell};
use std::collections::{HashMap, VecDeque};
use std::path::Path;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, Sender, SyncSender};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle, ThreadId};
use std::time::{Duration, Instant};

use gwe_script::{
    DrainBudget, DrainStats, EventBatch, NativeFn, ReloadReport, SandboxLevel, ScriptCapabilities,
    ScriptError, ScriptHost, ScriptResult, ScriptValue, Sym, SymbolTable, VmConfig, VmId, VmLimits,
};
use mlua::{Function, HookTriggers, Lua, Table, Value, Variadic, VmState};

use crate::convert::{from_lua, map_lua_error, to_lua, to_lua_err, BUDGET_MARKER};
use crate::fs::ScriptFs;
use crate::init::create_lua;
use crate::loader::ScriptLoader;

/// Hook period (in VM instructions) for per-call budgets.
const HOOK_INTERVAL: u32 = 1000;
const HOOK_STEP: i64 = HOOK_INTERVAL as i64;

type Reply<T> = SyncSender<ScriptResult<T>>;

/// Commands accepted by the VM thread; every command carries its own reply
/// channel, so replies are matched to requests one-to-one.
enum Command {
    Eval {
        source: String,
        reply: Reply<ScriptValue>,
    },
    LoadModule {
        name: String,
        source: String,
        reply: Reply<()>,
    },
    ReloadModule {
        name: String,
        source: String,
        reply: Reply<ReloadReport>,
    },
    UnloadModule {
        name: String,
        reply: Reply<()>,
    },
    ModuleNames {
        reply: Reply<Vec<String>>,
    },
    RegisterFn {
        name: String,
        function: NativeFn,
        reply: Reply<()>,
    },
    Call {
        function: String,
        args: Vec<ScriptValue>,
        reply: Reply<ScriptValue>,
    },
    Subscribe {
        event: String,
        function: String,
        reply: Reply<()>,
    },
    SubscriberCount {
        event: String,
        reply: Reply<usize>,
    },
    DrainEvents {
        budget: DrainBudget,
        reply: Reply<DrainStats>,
    },
    LastError {
        reply: Reply<Option<String>>,
    },
    LoadScriptNamespace {
        name: String,
        reply: Reply<()>,
    },
    LoadScriptGlobal {
        name: String,
        reply: Reply<()>,
    },
    RequireScript {
        name: String,
        reply: Reply<()>,
    },
    ScriptErrors {
        reply: Reply<Vec<String>>,
    },
    InvalidateScriptCache {
        reply: Reply<()>,
    },
    Shutdown {
        reply: Reply<()>,
    },
}

/// Host-side handle of a Lua VM thread; implements [`ScriptHost`].
pub struct LuaHost {
    id: VmId,
    capabilities: ScriptCapabilities,
    commands: Sender<Command>,
    // Serialize admission with the enqueue itself. Never hold this lock while
    // waiting for Lua: a native may be waiting on another host thread.
    journal_owner: Mutex<Option<ThreadId>>,
    events: Sender<EventBatch>,
    join: Mutex<Option<JoinHandle<()>>>,
    shutdown: Arc<AtomicBool>,
    limited: bool,
    /// Thread that owns the Lua state (the VM thread). Every blocking host
    /// request waits for a reply from it, so a request issued *by* that thread
    /// (a native callback calling back into the host) would wait for itself
    /// (plan 62 §7 Q3.2).
    thread: ThreadId,
}

impl LuaHost {
    /// Starts a VM thread and waits until the Lua state is initialised.
    pub(crate) fn spawn(
        config: VmConfig,
        id: VmId,
        mut capabilities: ScriptCapabilities,
        fs: Option<Arc<dyn ScriptFs>>,
    ) -> ScriptResult<Self> {
        let limited = !config.limits.is_unlimited();
        if limited {
            capabilities.jit = false; // install_budget_hook disables compiled traces
        }
        let (command_tx, command_rx) = mpsc::channel();
        let (event_tx, event_rx) = mpsc::channel();
        let (ready_tx, ready_rx) = mpsc::sync_channel(1);
        let thread_name = format!("gwe-script-{}-{}", config.name, id.0);
        let thread_capabilities = capabilities.clone();
        let shutdown = Arc::new(AtomicBool::new(false));
        let cancelled = shutdown.clone();
        let handle = thread::Builder::new()
            .name(thread_name)
            .spawn(move || {
                vm_main(
                    config,
                    id,
                    thread_capabilities,
                    fs,
                    command_rx,
                    event_rx,
                    ready_tx,
                    cancelled,
                )
            })
            .map_err(|error| ScriptError::native(format!("failed to spawn Lua thread: {error}")))?;
        let vm_thread = handle.thread().id();
        let _z = gwe_profiler::zone!("script/wait_init");
        match ready_rx.recv() {
            Ok(Ok(())) => Ok(Self {
                id,
                capabilities,
                commands: command_tx,
                journal_owner: Mutex::new(None),
                events: event_tx,
                join: Mutex::new(Some(handle)),
                shutdown,
                limited,
                thread: vm_thread,
            }),
            Ok(Err(error)) => {
                let _ = handle.join();
                Err(error)
            }
            Err(_) => {
                let _ = handle.join();
                Err(ScriptError::closed(
                    "Lua thread exited before it became ready",
                ))
            }
        }
    }

    /// Why a synchronous host request cannot be issued from `thread`, if it
    /// cannot (plan 62 §7 Q3.2).
    ///
    /// Every command waits for a reply from a VM thread; a native callback that
    /// reaches back into a host synchronously runs on a VM thread that is
    /// already busy with that very callback. Two shapes are refused:
    /// * the request targets the VM thread it is issued from (waiting for its
    ///   own queue);
    /// * the request is issued from *any* thread that is currently executing a
    ///   VM command — a cross-VM cycle `A -> B -> A` closes the same way.
    fn reentry_refusal(&self, what: &str) -> Option<ScriptError> {
        let message = if std::thread::current().id() == self.thread {
            format!(
                "re-entrant Lua host call `{what}` refused: issued on the VM thread `{}` itself, \
                 it would wait for the command queue that is running the caller (plan 62 Q3.2)",
                self.id.0
            )
        } else if inside_vm_execution() {
            format!(
                "re-entrant Lua host call `{what}` refused: a synchronous host call from inside \
                 script execution would wait for another VM command queue (cycle across VMs, \
                 plan 62 Q3.2)"
            )
        } else {
            return None;
        };
        Some(ScriptError::native(message))
    }

    fn request<T>(
        &self,
        what: &str,
        build: impl FnOnce(Reply<T>) -> Command,
    ) -> ScriptResult<T> {
        if let Some(refusal) = self.reentry_refusal(what) {
            return Err(refusal);
        }
        if self.shutdown.load(Ordering::Acquire) {
            return Err(ScriptError::closed("VM has been shut down"));
        }
        let (reply_tx, reply_rx) = mpsc::sync_channel(1);
        let command = build(reply_tx);
        let begin = matches!(&command, Command::Call { function, .. }
            if function == "gwe.save._begin_journal");
        let finish = matches!(&command, Command::Call { function, .. }
            if matches!(function.as_str(), "gwe.save._commit_journal" | "gwe.save._rollback_journal"));
        {
            let mut owner = self.journal_owner.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(active) = *owner {
                if active != thread::current().id() || begin {
                    return Err(ScriptError::native("VM busy with save transaction"));
                }
            }
            if finish && owner.is_none() {
                return Err(ScriptError::native("missing save journal"));
            }
            self.commands.send(command)
                .map_err(|_| ScriptError::closed("VM thread is gone"))?;
            if begin {
                *owner = Some(thread::current().id());
            }
        }
        let result = self.wait_reply(what, reply_rx);
        if finish || (begin && result.is_err()) {
            *self.journal_owner.lock().unwrap_or_else(|e| e.into_inner()) = None;
        }
        result
    }

    fn wait_reply<T>(&self, what: &str, reply_rx: mpsc::Receiver<ScriptResult<T>>) -> ScriptResult<T> {
        let _z = gwe_profiler::zone!("script/wait_reply");
        if !self.limited {
            return reply_rx
                .recv()
                .map_err(|_| ScriptError::closed("VM thread exited before replying"))?;
        }
        // A slow native cannot be preempted safely. Report the wait, then
        // require the real reply before letting the caller reuse its state.
        match reply_rx.recv_timeout(Duration::from_millis(250)) {
            Ok(reply) => reply,
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                Err(ScriptError::closed("VM thread exited before replying"))
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {
                log::warn!("Lua VM {}: {what} still running after 250 ms", self.id.0);
                let reply = reply_rx.recv()
                    .map_err(|_| ScriptError::closed("VM thread exited before replying"))?;
                log::info!("Lua VM {}: {what} finished", self.id.0);
                reply
            }
        }
    }

    /// Last error raised by an event handler (a failing handler never aborts
    /// the drain).
    pub fn last_error(&self) -> ScriptResult<Option<String>> {
        self.request("last_error", |reply| Command::LastError { reply })
    }

    /// Loads the X-Ray script namespace `<name>` from the attached script file
    /// system: flat `gamedata/scripts/<name>.script` / `<name>.lua`, or
    /// `<name>/main.lua` when the layout manifest `scripts/gwe_layout.txt`
    /// classifies the name (migrated GW layout). The chunk runs with a fresh
    /// namespace table (`__index = _G`) published as the global `<name>`, then
    /// `<name>_initialize` runs when the script defines it. Cached: a second
    /// call returns the already loaded namespace. An unlisted
    /// `scripts/<name>/main.lua` is a GWE module, never a namespace.
    pub fn load_script_namespace(&self, name: &str) -> ScriptResult<()> {
        let name = name.to_owned();
        self.request("load_script_namespace", |reply| Command::LoadScriptNamespace {
            name,
            reply,
        })
    }

    /// Loads the global-namespace script `<name>` (`gamedata/scripts/_g.script`,
    /// or `scripts/<name>/main.lua` when the layout manifest classifies it
    /// `global`) directly into the Lua globals.
    pub fn load_script_global(&self, name: &str) -> ScriptResult<()> {
        let name = name.to_owned();
        self.request("load_script_global", |reply| Command::LoadScriptGlobal {
            name,
            reply,
        })
    }

    /// Runs Lua `require(name)` through the VFS loader of this VM (the module
    /// value stays in `package.loaded`; the host only learns that it loaded).
    /// A root name classified `namespace`/`global` in the layout manifest loads
    /// as that X-Ray script instead of an ordinary GWE module.
    pub fn require_script(&self, name: &str) -> ScriptResult<()> {
        let name = name.to_owned();
        self.request("require_script", |reply| Command::RequireScript { name, reply })
    }

    /// Drops the script loader's memoised state: namespace states (loaded,
    /// missing and failed) and the parsed layout manifest. Call it when the
    /// script file system or its layers change (new/removed scripts, a new
    /// manifest): the next lookup re-reads the VFS instead of trusting the
    /// negative cache. Already published Lua globals stay until the next load.
    pub fn invalidate_script_cache(&self) -> ScriptResult<()> {
        self.request("invalidate_script_cache", |reply| {
            Command::InvalidateScriptCache { reply }
        })
    }

    /// Errors recorded by the script loader: a lazy `.script` load that failed
    /// and a failing `<name>_initialize` hook (both never abort the VM).
    pub fn script_errors(&self) -> ScriptResult<Vec<String>> {
        self.request("script_errors", |reply| Command::ScriptErrors { reply })
    }

    fn module_name_from_path(path: &Path) -> ScriptResult<String> {
        path.file_stem()
            .and_then(|stem| stem.to_str())
            .filter(|stem| !stem.is_empty())
            .map(str::to_owned)
            .ok_or_else(|| {
                ScriptError::native(format!(
                    "cannot derive a module name from `{}`",
                    path.display()
                ))
            })
    }

    fn read_source(path: &Path) -> ScriptResult<String> {
        std::fs::read_to_string(path).map_err(|error| {
            ScriptError::native(format!("failed to read `{}`: {error}", path.display()))
        })
    }
}

impl ScriptHost for LuaHost {
    fn id(&self) -> VmId {
        self.id
    }

    fn capabilities(&self) -> ScriptCapabilities {
        self.capabilities.clone()
    }

    fn eval(&self, source: &str) -> ScriptResult<ScriptValue> {
        let source = source.to_owned();
        self.request("eval", |reply| Command::Eval { source, reply })
    }

    fn load_module(&self, name: &str, source: &str) -> ScriptResult<()> {
        let (name, source) = (name.to_owned(), source.to_owned());
        self.request("load_module", |reply| Command::LoadModule {
            name,
            source,
            reply,
        })
    }

    fn load_module_file(&self, path: &Path) -> ScriptResult<String> {
        let name = Self::module_name_from_path(path)?;
        let source = Self::read_source(path)?;
        self.load_module(&name, &source)?;
        Ok(name)
    }

    fn reload_module(&self, name: &str, source: &str) -> ScriptResult<ReloadReport> {
        let _z = gwe_profiler::zone!("script/reload");
        let (name, source) = (name.to_owned(), source.to_owned());
        self.request("reload_module", |reply| Command::ReloadModule {
            name,
            source,
            reply,
        })
    }

    fn reload_module_file(&self, path: &Path) -> ScriptResult<ReloadReport> {
        let name = Self::module_name_from_path(path)?;
        let source = Self::read_source(path)?;
        self.reload_module(&name, &source)
    }

    fn unload_module(&self, name: &str) -> ScriptResult<()> {
        let name = name.to_owned();
        self.request("unload_module", |reply| Command::UnloadModule {
            name,
            reply,
        })
    }

    fn module_names(&self) -> ScriptResult<Vec<String>> {
        self.request("module_names", |reply| Command::ModuleNames { reply })
    }

    fn register_fn(&self, name: &str, function: NativeFn) -> ScriptResult<()> {
        let name = name.to_owned();
        self.request("register_fn", |reply| Command::RegisterFn {
            name,
            function,
            reply,
        })
    }

    fn call(&self, function: &str, args: &[ScriptValue]) -> ScriptResult<ScriptValue> {
        let _z = gwe_profiler::zone!("script/call");
        let function = function.to_owned();
        let args = args.to_vec();
        self.request("call", |reply| Command::Call {
            function,
            args,
            reply,
        })
    }

    fn subscribe(&self, event: &str, function: &str) -> ScriptResult<()> {
        let (event, function) = (event.to_owned(), function.to_owned());
        self.request("subscribe", |reply| Command::Subscribe {
            event,
            function,
            reply,
        })
    }

    fn subscriber_count(&self, event: &str) -> ScriptResult<usize> {
        let event = event.to_owned();
        self.request("subscriber_count", |reply| Command::SubscriberCount {
            event,
            reply,
        })
    }

    fn emit(&self, batch: EventBatch) -> ScriptResult<()> {
        if self.shutdown.load(Ordering::Acquire) {
            return Err(ScriptError::closed("VM has been shut down"));
        }
        if batch.is_empty() {
            return Ok(());
        }
        self.events
            .send(batch)
            .map_err(|_| ScriptError::closed("VM thread is gone"))
    }

    fn drain_events(&self, budget: DrainBudget) -> ScriptResult<DrainStats> {
        let _z = gwe_profiler::zone!("script/drain_events");
        self.request("drain_events", |reply| Command::DrainEvents {
            budget,
            reply,
        })
    }

    fn shutdown(&self) -> ScriptResult<()> {
        // The thread check comes before the flag: a refused re-entrant shutdown
        // must leave the VM alive (plan 62 §7 Q3.2).
        if let Some(refusal) = self.reentry_refusal("shutdown") {
            return Err(refusal);
        }
        if self.shutdown.swap(true, Ordering::AcqRel) {
            return Err(ScriptError::closed("VM was already shut down"));
        }
        let (reply_tx, reply_rx) = mpsc::sync_channel(1);
        let sent = self
            .commands
            .send(Command::Shutdown { reply: reply_tx })
            .is_ok();
        let reply = if sent { reply_rx.recv().ok() } else { None };
        let handle = self
            .join
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .take();
        if let Some(handle) = handle {
            handle.join().map_err(|_| ScriptError::closed("Lua VM panicked during shutdown"))?;
        }
        reply.unwrap_or_else(|| Err(ScriptError::closed("Lua VM closed without shutdown acknowledgement")))
    }
}

impl Drop for LuaHost {
    fn drop(&mut self) {
        let handle = self
            .join
            .get_mut()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .take();
        if let Some(handle) = handle {
            self.shutdown.store(true, Ordering::Release);
            let (reply_tx, _reply_rx) = mpsc::sync_channel(1);
            let _ = self.commands.send(Command::Shutdown { reply: reply_tx });
            // A native may release the last host handle. The shutdown
            // message suffices there: joining the current VM would deadlock.
            if !inside_vm_execution() && thread::current().id() != self.thread {
                let _ = handle.join();
            }
        }
    }
}

// Depth of Lua VM command execution on this thread (across all VMs).
//
// A native callback that synchronously calls back into a scripting host runs
// on a VM thread that is already busy executing a command; waiting for a host
// reply would wait for that very callback (`A -> A`) or close a cycle across
// two VMs (`A -> B -> A`, plan 62 §7 Q3.2). Host requests are refused while
// this counter is non-zero.
thread_local! {
    static VM_EXECUTION: Cell<u32> = const { Cell::new(0) };
}

/// Marks the current thread as executing a VM command for its lifetime.
struct VmExecutionGuard;

impl VmExecutionGuard {
    fn enter() -> Self {
        VM_EXECUTION.with(|depth| depth.set(depth.get().saturating_add(1)));
        Self
    }
}

impl Drop for VmExecutionGuard {
    fn drop(&mut self) {
        VM_EXECUTION.with(|depth| depth.set(depth.get().saturating_sub(1)));
    }
}

/// True while the current thread is inside a VM command (any VM).
fn inside_vm_execution() -> bool {
    VM_EXECUTION.with(|depth| depth.get() > 0)
}

/// Entry point of the VM thread: owns the `Lua` state for its whole lifetime.
fn vm_main(
    config: VmConfig,
    id: VmId,
    capabilities: ScriptCapabilities,
    fs: Option<Arc<dyn ScriptFs>>,
    commands: Receiver<Command>,
    events: Receiver<EventBatch>,
    ready: SyncSender<ScriptResult<()>>,
    cancelled: Arc<AtomicBool>,
) {
    let init = gwe_profiler::zone!("worker/lua/init");
    let mut runtime = match VmRuntime::new(config, id, capabilities, fs, events, cancelled.clone()) {
        Ok(runtime) => runtime,
        Err(error) => {
            let _ = ready.send(Err(error));
            return;
        }
    };
    drop(init);
    let _ = ready.send(Ok(()));
    while let Ok(command) = commands.recv() {
        let _z = gwe_profiler::zone!("worker/lua/command");
        match command {
            Command::Shutdown { reply } => {
                let _ = reply.send(Ok(()));
                break;
            }
            // Drop queued replies after revocation. No new user code enters
            // the outgoing generation while the shutdown message is in flight.
            _ if cancelled.load(Ordering::Acquire) => continue,
            command => {
                let _execution = VmExecutionGuard::enter();
                runtime.execute(command);
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Subscriptions
// ---------------------------------------------------------------------------

#[derive(Clone)]
struct Subscription {
    event: String,
    module: Option<Owner>,
    func: Function,
}

/// Subscription changes requested from Lua (`on`/`off`); staged because Lua
/// callbacks cannot borrow the runtime while script code is executing.
enum SubOp {
    Add(Subscription),
    Remove {
        event: String,
        module: Option<Owner>,
        func: Option<Function>,
    },
}

#[derive(Default)]
struct Subscribers {
    subs: Vec<Subscription>,
    index: HashMap<String, Vec<usize>>,
}

impl Subscribers {
    fn rebuild(&mut self) {
        self.index.clear();
        for (i, sub) in self.subs.iter().enumerate() {
            self.index
                .entry(sub.event.clone())
                .or_default()
                .push(i);
        }
    }

    fn len_for(&self, event: &str) -> usize {
        self.index.get(event).map(Vec::len).unwrap_or(0)
    }
}

// ---------------------------------------------------------------------------
// Per-call budget
// ---------------------------------------------------------------------------

struct Budget {
    cancelled: Arc<AtomicBool>,
    active: bool,
    instructions: i64,
    check_instructions: bool,
    deadline: Option<Instant>,
    exceeded: Option<&'static str>,
}

impl Budget {
    /// Check both sides of host calls as a native can take longer than the
    /// entire budget without executing another page of Lua instructions.
    fn interrupted(&mut self) -> bool {
        if self.cancelled.load(Ordering::Acquire) {
            self.exceeded = Some("VM shutdown");
        } else if self.deadline.is_some_and(|end| Instant::now() >= end) {
            self.exceeded = Some("time limit per call");
        }
        self.exceeded.is_some()
    }
}

/// Enter a top-level user call. Nested calls (including an object destroyed
/// from inside a finalizer) inherit the remaining budget instead of resetting it.
fn run_with_budget<T>(
    slot: &RefCell<Budget>,
    limits: VmLimits,
    body: impl FnOnce() -> T,
) -> Result<T, &'static str> {
    if slot.borrow().active {
        return Ok(body());
    }
    {
        let mut budget = slot.borrow_mut();
        budget.active = true;
        budget.exceeded = None;
        budget.instructions = limits.max_instructions_per_call
            .unwrap_or(i64::MAX as u64)
            .min((i64::MAX - HOOK_STEP) as u64) as i64;
        budget.deadline = limits.max_time_per_call.map(|limit| Instant::now() + limit);
    }
    let result = body();
    let mut budget = slot.borrow_mut();
    budget.interrupted();
    budget.active = false;
    budget.deadline = None;
    match budget.exceeded.take() {
        Some(kind) => Err(kind),
        None => Ok(result),
    }
}

fn install_budget_hook(
    lua: &Lua,
    limits: &VmLimits,
    cancelled: Arc<AtomicBool>,
) -> ScriptResult<Rc<RefCell<Budget>>> {
    // LuaJIT never calls count hooks from compiled traces, so a VM with per-call
    // budgets runs in interpreter mode (`jit.off()` turns the JIT engine off for
    // the whole state). VMs without limits keep the JIT enabled.
    lua.load("if rawget(_G, 'jit') then jit.off() end")
        .set_name("budget-jit-off")
        .exec()
        .map_err(|error| ScriptError::native(format!("failed to disable JIT for limits: {error}")))?;
    let budget = Rc::new(RefCell::new(Budget {
        cancelled,
        active: false,
        instructions: i64::MAX,
        check_instructions: limits.max_instructions_per_call.is_some(),
        deadline: None,
        exceeded: None,
    }));
    let hook_budget = budget.clone();
    lua.set_global_hook(
        HookTriggers::new().every_nth_instruction(HOOK_INTERVAL),
        move |_lua, _debug| {
            let mut budget = hook_budget.borrow_mut();
            if !budget.active {
                return Ok(VmState::Continue);
            }
            if budget.check_instructions {
                budget.instructions -= HOOK_STEP;
                if budget.instructions <= 0 {
                    budget.exceeded = Some("instruction limit per call");
                    return Err(mlua::Error::runtime(BUDGET_MARKER));
                }
            }
            if budget.interrupted() {
                return Err(mlua::Error::runtime(BUDGET_MARKER));
            }
            Ok(VmState::Continue)
        },
    )
    .map_err(|error| ScriptError::native(format!("failed to install budget hook: {error}")))?;
    // A module transaction must finish its bookkeeping even if a script
    // exhausts its budget. Arm a separate call around each user finalizer.
    let slot = budget.clone();
    let limits = *limits;
    let finalize = lua
        .create_function(move |_, (method, obj): (Function, Table)| {
            run_with_budget(&slot, limits, || method.call::<()>(obj))
                .map_err(|_| mlua::Error::runtime(BUDGET_MARKER))?
        })
        .map_err(|error| map_lua_error("finalizer", error))?;
    lua.globals()
        .raw_set("__gwe_finalize", finalize)
        .map_err(|error| map_lua_error("finalizer", error))?;
    Ok(budget)
}

// ---------------------------------------------------------------------------
// Runtime
// ---------------------------------------------------------------------------

/// A distinct generation for every load attempt, including failed attempts.
#[derive(Clone, PartialEq, Eq)]
struct Owner {
    name: Rc<str>,
    generation: i64,
    live: Rc<Cell<bool>>,
}

type ActiveOwner = Rc<RefCell<Option<Owner>>>;

/// The VM owns this slot. The Lua global is only a compatibility view.
fn with_owner<T>(
    lua: &Lua,
    slot: &ActiveOwner,
    owner: Option<Owner>,
    body: impl FnOnce() -> T,
) -> T {
    let globals = lua.globals();
    let previous = globals.raw_get::<Value>("__gwe_module").unwrap_or(Value::Nil);
    let _ = globals.raw_set("__gwe_module", owner.as_ref().map(|o| o.name.as_ref()));
    let old = slot.replace(owner);
    let result = body();
    slot.replace(old);
    let _ = globals.raw_set("__gwe_module", previous);
    result
}

#[derive(Clone)]
struct ModuleEntry {
    owner: Owner,
    export: Table,
}

// Keep the original table identities. Replacing the global environment would
// leave references held by other modules pointing at the rejected state.
// A Rust handle per key/value can exhaust LuaJIT's reference stack long
// before the journal entry budget. Root the snapshot inside this Lua VM.
struct LuaTableJournal {
    tables: Table,
    environments: Table,
}

impl LuaTableJournal {
    fn capture(vm: &VmRuntime) -> mlua::Result<Self> {
        use std::collections::HashSet;
        const MAX_ENTRIES: usize = 262_144;
        const MAX_TABLES: usize = 32_768;
        let pending = vm.lua.create_table()?;
        let tables = vm.lua.create_table()?;
        let environments = vm.lua.create_table()?;
        let mut seen = HashSet::new();
        let mut enqueue = |table: Table| -> mlua::Result<()> {
            if seen.insert(table.to_pointer()) {
                if seen.len() > MAX_TABLES {
                    return Err(mlua::Error::runtime("save journal table limit exceeded"));
                }
                pending.raw_push(table)?;
            }
            Ok(())
        };
        enqueue(vm.lua.globals())?;
        for entry in vm.modules.values() { enqueue(entry.export.clone())?; }
        let mut total = 0;
        while pending.raw_len() != 0 {
            let table: Table = pending.raw_pop()?;
            let entries = vm.lua.create_table()?;
            let meta = table.metatable();
            if let Some(m) = &meta { enqueue(m.clone())?; }
            for pair in table.pairs::<Value, Value>() {
                let (key, value) = pair?;
                total += 1;
                if total > MAX_ENTRIES {
                    return Err(mlua::Error::runtime("save journal entry limit exceeded"));
                }
                for v in [&key, &value] {
                    match v {
                        Value::Table(t) => enqueue(t.clone())?,
                        Value::Function(f) => {
                            if let Some(env) = f.environment() {
                                enqueue(env.clone())?;
                                environments.raw_set(f.clone(), env)?;
                            }
                        }
                        _ => {}
                    }
                }
                entries.raw_set(key, value)?;
            }
            let record = vm.lua.create_table()?;
            record.raw_set(1, entries)?;
            record.raw_set(2, meta)?;
            tables.raw_set(table, record)?;
        }
        Ok(Self { tables, environments })
    }

    fn restore(self) -> mlua::Result<()> {
        for pair in self.environments.pairs::<Function, Table>() {
            let (f, env) = pair?;
            if f.environment().is_none_or(|current| current.to_pointer() != env.to_pointer()) {
                f.set_environment(env)?;
            }
        }
        for pair in self.tables.pairs::<Table, Table>() {
            let (table, record) = pair?;
            let entries: Table = record.raw_get(1)?;
            table.clear()?;
            table.set_metatable(record.raw_get(2)?)?;
            for pair in entries.pairs::<Value, Value>() {
                let (key, value) = pair?;
                table.raw_set(key, value)?;
            }
        }
        Ok(())
    }
}

struct VmRuntime {
    table_journal: Option<LuaTableJournal>,
    #[allow(dead_code)]
    id: VmId,
    #[allow(dead_code)]
    capabilities: ScriptCapabilities,
    limits: VmLimits,
    lua: Lua,
    budget: Option<Rc<RefCell<Budget>>>,
    events: Receiver<EventBatch>,
    pending: VecDeque<EventBatch>,
    pending_front: usize,
    subscribers: Subscribers,
    pending_sub_ops: Rc<RefCell<Vec<SubOp>>>,
    active_module: ActiveOwner,
    next_generation: i64,
    modules: HashMap<String, ModuleEntry>,
    last_error: Option<String>,
    loader: Option<ScriptLoader>,
}

impl VmRuntime {
    fn new(
        config: VmConfig,
        id: VmId,
        capabilities: ScriptCapabilities,
        fs: Option<Arc<dyn ScriptFs>>,
        events: Receiver<EventBatch>,
        cancelled: Arc<AtomicBool>,
    ) -> ScriptResult<Self> {
        // `Strict` VMs are hermetic: no script file system, no loader commands.
        let loader = match config.sandbox {
            SandboxLevel::Strict => None,
            _ => fs.map(ScriptLoader::new),
        };
        let lua = create_lua(&config, loader.as_ref())?;
        let budget = if config.limits.is_unlimited() {
            None
        } else {
            Some(install_budget_hook(&lua, &config.limits, cancelled)?)
        };
        let pending_sub_ops = Rc::new(RefCell::new(Vec::new()));
        let active_module = Rc::new(RefCell::new(None));
        register_script_events(&lua, &pending_sub_ops, &active_module)
            .map_err(|error| map_lua_error("builtins", error))?;
        Ok(Self {
            table_journal: None,
            id,
            capabilities,
            limits: config.limits,
            lua,
            budget,
            events,
            pending: VecDeque::new(),
            pending_front: 0,
            subscribers: Subscribers::default(),
            pending_sub_ops,
            active_module,
            next_generation: 0,
            modules: HashMap::new(),
            last_error: None,
            loader,
        })
    }

    fn execute(&mut self, command: Command) {
        match command {
            Command::Eval { source, reply } => {
                let result = self.guarded(|rt| rt.op_eval(&source));
                let _ = reply.send(result);
            }
            Command::LoadModule { name, source, reply } => {
                let result = self.op_load_module(&name, &source);
                let _ = reply.send(result);
            }
            Command::ReloadModule { name, source, reply } => {
                let result = self.op_reload_module(&name, &source);
                let _ = reply.send(result);
            }
            Command::UnloadModule { name, reply } => {
                let result = self.op_unload_module(&name);
                let _ = reply.send(result);
            }
            Command::ModuleNames { reply } => {
                let mut names: Vec<String> = self.modules.keys().cloned().collect();
                names.sort();
                let _ = reply.send(Ok(names));
            }
            Command::RegisterFn { name, function, reply } => {
                let result = self.op_register_fn(&name, function);
                let _ = reply.send(result);
            }
            Command::Call {
                function,
                args,
                reply,
            } => {
                let strict = matches!(function.as_str(),
                    "gwe.save._strict_save" | "gwe.save._strict_load");
                if strict {
                    self.lua.set_app_data(StrictHook);
                }
                let result = self.guarded(|rt| rt.op_call(&function, &args));
                if strict {
                    self.lua.remove_app_data::<StrictHook>();
                }
                let _ = reply.send(result);
            }
            Command::Subscribe { event, function, reply } => {
                let result = self.op_subscribe(&event, &function);
                let _ = reply.send(result);
            }
            Command::SubscriberCount { event, reply } => {
                self.collect_sub_ops();
                let _ = reply.send(Ok(self.subscribers.len_for(&event)));
            }
            Command::DrainEvents { budget, reply } => {
                let result = self.guarded(|rt| rt.op_drain(&budget));
                let _ = reply.send(result);
            }
            Command::LastError { reply } => {
                let _ = reply.send(Ok(self.last_error.clone()));
            }
            Command::LoadScriptNamespace { name, reply } => {
                let result = self.guarded(|rt| rt.op_load_script_namespace(&name));
                let _ = reply.send(result);
            }
            Command::LoadScriptGlobal { name, reply } => {
                let result = self.guarded(|rt| rt.op_load_script_global(&name));
                let _ = reply.send(result);
            }
            Command::RequireScript { name, reply } => {
                let result = self.guarded(|rt| rt.op_require_script(&name));
                let _ = reply.send(result);
            }
            Command::ScriptErrors { reply } => {
                let _ = reply.send(Ok(self.script_errors()));
            }
            Command::InvalidateScriptCache { reply } => {
                let result = self.loader().map(|loader| loader.invalidate());
                let _ = reply.send(result);
            }
            Command::Shutdown { .. } => unreachable!("shutdown is handled by the VM loop"),
        }
    }

    /// Runs `body` with the per-call budget armed (no-op without limits).
    fn guarded<T>(&mut self, body: impl FnOnce(&mut Self) -> ScriptResult<T>) -> ScriptResult<T> {
        let Some(budget) = self.budget.clone() else {
            return body(self);
        };
        run_with_budget(&budget, self.limits, || body(self))
            .map_err(|kind| ScriptError::BudgetExceeded(kind.to_owned()))?
    }

    fn collect_sub_ops(&mut self) {
        let ops: Vec<SubOp> = self.pending_sub_ops.borrow_mut().drain(..).collect();
        if ops.is_empty() {
            return;
        }
        for op in ops {
            match op {
                SubOp::Add(sub) => self.subscribers.subs.push(sub),
                SubOp::Remove {
                    event,
                    module,
                    func,
                } => {
                    self.subscribers.subs.retain(|sub| {
                        if sub.event != event || sub.module != module {
                            return true;
                        }
                        match &func {
                            Some(func) => !same_function(func, &sub.func),
                            None => false,
                        }
                    });
                }
            }
        }
        self.subscribers.rebuild();
    }

    fn discard_pending_sub_ops(&mut self) {
        self.pending_sub_ops.borrow_mut().clear();
    }

    fn new_module_env(&self) -> ScriptResult<Table> {
        let env = self
            .lua
            .create_table()
            .map_err(|error| map_lua_error("module", error))?;
        let mt = self
            .lua
            .create_table()
            .map_err(|error| map_lua_error("module", error))?;
        mt.set("__index", self.lua.globals())
            .map_err(|error| map_lua_error("module", error))?;
        env.set_metatable(Some(mt))
            .map_err(|error| map_lua_error("module", error))?;
        Ok(env)
    }

    fn run_module_chunk(&self, name: &str, source: &str, env: &Table) -> ScriptResult<Table> {
        let chunk = self
            .lua
            .load(source)
            .set_name(name.to_owned())
            .set_environment(env.clone());
        match chunk.eval::<Value>() {
            Ok(Value::Nil) => Ok(env.clone()),
            Ok(Value::Table(table)) => Ok(table),
            Ok(other) => Err(ScriptError::native(format!(
                "module `{name}` must return a table or nothing, got {}",
                other.type_name()
            ))),
            Err(error) => Err(map_lua_error(name, error)),
        }
    }

    fn call_module_hook(&self, name: &str, export: &Table, hook: &str) -> ScriptResult<bool> {
        let value: Value = export.get(hook).map_err(|error| map_lua_error(name, error))?;
        match value {
            Value::Nil => Ok(false),
            Value::Function(function) => {
                function
                    .call::<()>(())
                    .map_err(|error| map_lua_error(name, error))?;
                Ok(true)
            }
            other => Err(ScriptError::native(format!(
                "module `{name}`: `{hook}` must be a function, got {}",
                other.type_name()
            ))),
        }
    }

    fn script_errors(&self) -> Vec<String> {
        self.loader
            .as_ref()
            .map(|loader| loader.errors())
            .unwrap_or_default()
    }

    fn loader(&self) -> ScriptResult<ScriptLoader> {
        self.loader
            .clone()
            .ok_or_else(|| ScriptError::native("script loader is not configured for this VM"))
    }

    fn op_load_script_namespace(&mut self, name: &str) -> ScriptResult<()> {
        let loader = self.loader()?;
        loader
            .load_namespace(&self.lua, name)
            .map(|_| ())
            .map_err(script_load_error)
    }

    fn op_load_script_global(&mut self, name: &str) -> ScriptResult<()> {
        let loader = self.loader()?;
        loader.load_global(&self.lua, name).map_err(script_load_error)
    }

    fn op_require_script(&mut self, name: &str) -> ScriptResult<()> {
        let _loader = self.loader()?;
        let require: Value = self
            .lua
            .globals()
            .raw_get("require")
            .map_err(|error| map_lua_error(name, error))?;
        match require {
            Value::Function(function) => {
                function
                    .call::<Value>(name.to_owned())
                    .map_err(|error| map_lua_error(name, error))?;
                self.collect_sub_ops();
                Ok(())
            }
            _ => Err(ScriptError::native(format!(
                "require is not available in this VM (sandbox level has no VFS loader); cannot load `{name}`"
            ))),
        }
    }

    fn op_eval(&mut self, source: &str) -> ScriptResult<ScriptValue> {
        let _z = gwe_profiler::tracy_zone!("worker/lua/eval");
        *self.active_module.borrow_mut() = None;
        let result = self.lua.load(source).set_name("eval").eval::<Value>();
        self.collect_sub_ops();
        let value = result.map_err(|error| map_lua_error("eval", error))?;
        from_lua(&value).map_err(|error| map_lua_error("eval", error))
    }

    fn op_load_module(&mut self, name: &str, source: &str) -> ScriptResult<()> {
        let _z = gwe_profiler::tracy_zone!("worker/lua/load_module");
        validate_module_name(name)?;
        if self.modules.contains_key(name) {
            return Err(ScriptError::native(format!(
                "module `{name}` is already loaded; use reload_module to replace it"
            )));
        }
        self.change_module(name, Some(source), None).map(|_| ())
    }

    fn op_reload_module(&mut self, name: &str, source: &str) -> ScriptResult<ReloadReport> {
        validate_module_name(name)?;
        let old = self.modules.get(name).cloned()
            .ok_or_else(|| ScriptError::NotFound(format!("module `{name}`")))?;
        self.change_module(name, Some(source), Some(old))
    }

    fn op_unload_module(&mut self, name: &str) -> ScriptResult<()> {
        let old = self.modules.get(name).cloned()
            .ok_or_else(|| ScriptError::NotFound(format!("module `{name}`")))?;
        self.change_module(name, None, Some(old)).map(|_| ())
    }

    /// The whole lifecycle runs in one command. Only user code is budgeted:
    /// cleanup must still run after the instruction hook has tripped.
    fn change_module(
        &mut self,
        name: &str,
        source: Option<&str>,
        old: Option<ModuleEntry>,
    ) -> ScriptResult<ReloadReport> {
        self.collect_sub_ops();
        let globals = self.lua.globals();
        let previous = globals.raw_get::<Value>(name).map_err(|e| map_lua_error(name, e))?;
        self.next_generation += 1;
        let owner = Owner { name: Rc::from(name), generation: self.next_generation, live: Rc::new(Cell::new(true)) };
        let begin = self.lua.named_registry_value::<Option<Function>>("gwe.lifecycle")
            .map_err(|e| map_lua_error(name, e))?;
        let finish = begin.map(|f| f.call::<Function>((
            name, old.as_ref().map(|m| m.owner.generation), source.map(|_| owner.generation)
        ))).transpose().map_err(|e| map_lua_error(name, e))?;
        let phase = |action: &str| -> ScriptResult<()> {
            if let Some(finish) = &finish {
                finish.call::<()>(action).map_err(|e| map_lua_error(name, e))?;
            }
            Ok(())
        };
        let mut loaded = false;
        let mut unloaded = false;
        let mut new_ops = Vec::new();
        let result = (|| {
            let new = if let Some(source) = source {
                let export = self.guarded(|rt| {
                    with_owner(&rt.lua, &rt.active_module, Some(owner.clone()), || {
                        let env = rt.new_module_env()?;
                        let export = rt.run_module_chunk(name, source, &env)?;
                        // The candidate can look up its own export during on_load.
                        globals.raw_set(name, export.clone()).map_err(|e| map_lua_error(name, e))?;
                        loaded = rt.call_module_hook(name, &export, "on_load")?;
                        Ok(export)
                    })
                })?;
                new_ops = std::mem::take(&mut *self.pending_sub_ops.borrow_mut());
                Some(ModuleEntry { owner: owner.clone(), export })
            } else {
                None
            };
            if let Some(old) = &old {
                globals.raw_set(name, previous.clone()).map_err(|e| map_lua_error(name, e))?;
                phase("retire")?;
                unloaded = self.guarded(|rt| {
                    with_owner(&rt.lua, &rt.active_module, Some(old.owner.clone()), || {
                        rt.call_module_hook(name, &old.export, "on_unload")
                    })
                })?;
            }
            globals.raw_set(name, new.as_ref().map(|m| m.export.clone()))
                .map_err(|e| map_lua_error(name, e))?;
            phase("commit")?;
            Ok::<_, ScriptError>(new)
        })();
        self.discard_pending_sub_ops();
        let new = match result {
            Ok(new) => new,
            Err(error) => {
                owner.live.set(false);
                let _ = globals.raw_set(name, previous);
                let cleanup = phase("rollback");
                self.discard_pending_sub_ops();
                cleanup?;
                return Err(error);
            }
        };
        if let Some(old) = old {
            old.owner.live.set(false);
            self.subscribers.subs.retain(|s| s.module.as_ref() != Some(&old.owner));
            // An empty replacement still invalidates all cached subscriber indices.
            self.subscribers.rebuild();
            self.modules.remove(name);
        }
        if let Some(new) = new {
            self.modules.insert(name.to_owned(), new);
            *self.pending_sub_ops.borrow_mut() = new_ops;
            self.collect_sub_ops();
        }
        Ok(ReloadReport { module: name.to_owned(), reloaded: true, unloaded, loaded })
    }

    fn op_register_fn(&mut self, name: &str, function: NativeFn) -> ScriptResult<()> {
        let budget = self.budget.clone();
        let check = move || -> mlua::Result<()> {
            if let Some(slot) = &budget {
                let mut b = slot.borrow_mut();
                if b.active && b.interrupted() {
                    return Err(mlua::Error::runtime(BUDGET_MARKER));
                }
            }
            Ok(())
        };
        let save_native = name.starts_with("gwe.save.");
        let callback = self
            .lua
            .create_function(move |lua, args: Variadic<Value>| -> mlua::Result<Value> {
                if !save_native {
                    check_hook_access(lua)?;
                }
                let mut script_args = Vec::with_capacity(args.len());
                for arg in args.iter() {
                    script_args.push(from_lua(arg)?);
                }
                check()?;
                let result = function(&script_args).map_err(to_lua_err)?;
                check()?;
                to_lua(lua, result)
            })
            .map_err(|error| map_lua_error(name, error))?;
        self.set_global_path(name, Value::Function(callback))
    }

    fn set_global_path(&mut self, path: &str, value: Value) -> ScriptResult<()> {
        let parts: Vec<&str> = path.split('.').filter(|part| !part.is_empty()).collect();
        let Some((last, parents)) = parts.split_last() else {
            return Err(ScriptError::native("global name must not be empty"));
        };
        let mut table = self.lua.globals();
        for part in parents {
            let next: Value = table.get(*part).map_err(|error| map_lua_error(path, error))?;
            table = match next {
                Value::Table(next) => next,
                Value::Nil => {
                    let next = self
                        .lua
                        .create_table()
                        .map_err(|error| map_lua_error(path, error))?;
                    table
                        .set(*part, next.clone())
                        .map_err(|error| map_lua_error(path, error))?;
                    next
                }
                other => {
                    return Err(ScriptError::native(format!(
                        "cannot register `{path}`: `{part}` is a {}, not a table",
                        other.type_name()
                    )))
                }
            };
        }
        table
            .set(*last, value)
            .map_err(|error| map_lua_error(path, error))
    }

    fn resolve_function(&self, path: &str) -> ScriptResult<(Function, Option<Owner>)> {
        let parts: Vec<&str> = path.split('.').filter(|part| !part.is_empty()).collect();
        let Some((first, rest)) = parts.split_first() else {
            return Err(ScriptError::NotFound(format!("function `{path}`")));
        };
        let module = self.modules.get(*first).map(|m| m.owner.clone());
        let mut value: Value = self
            .lua
            .globals()
            .get(*first)
            .map_err(|error| map_lua_error(path, error))?;
        for part in rest {
            value = match value {
                Value::Table(table) => table
                    .get(*part)
                    .map_err(|error| map_lua_error(path, error))?,
                Value::Nil => {
                    return Err(ScriptError::NotFound(format!(
                        "function `{path}` (`{part}` is missing)"
                    )))
                }
                other => {
                    return Err(ScriptError::native(format!(
                        "`{path}`: `{part}` is looked up on a {}, not a table",
                        other.type_name()
                    )))
                }
            };
        }
        match value {
            Value::Function(function) => Ok((function, module)),
            Value::Nil => Err(ScriptError::NotFound(format!("function `{path}`"))),
            other => Err(ScriptError::native(format!(
                "`{path}` is a {}, not a function",
                other.type_name()
            ))),
        }
    }

    fn op_call(&mut self, function: &str, args: &[ScriptValue]) -> ScriptResult<ScriptValue> {
        let _z = gwe_profiler::tracy_zone!("worker/lua/call");
        // Host-only dispatch, independent of globals overwritten by a hook.
        match function {
            "gwe.save._begin_journal" => {
                if self.table_journal.is_some() {
                    return Err(ScriptError::native("nested strict save/load"));
                }
                self.table_journal = Some(LuaTableJournal::capture(self)
                    .map_err(|error| map_lua_error(function, error))?);
                return Ok(ScriptValue::Nil);
            }
            "gwe.save._commit_journal" | "gwe.save._rollback_journal" => {
                let journal = self.table_journal.take()
                    .ok_or_else(|| ScriptError::native("missing save journal"))?;
                if function == "gwe.save._rollback_journal" {
                    journal.restore().map_err(|error| map_lua_error(function, error))?;
                }
                return Ok(ScriptValue::Nil);
            }
            _ => {}
        }
        let (func, module) = self.resolve_function(function)?;
        let mut lua_args = Vec::with_capacity(args.len());
        for arg in args {
            lua_args.push(
                to_lua(&self.lua, arg.clone()).map_err(|error| map_lua_error(function, error))?,
            );
        }
        let result = with_owner(&self.lua, &self.active_module, module, || {
            func.call::<Value>(mlua::MultiValue::from_vec(lua_args))
        });
        self.collect_sub_ops();
        let value = result.map_err(|error| map_lua_error(function, error))?;
        from_lua(&value).map_err(|error| map_lua_error(function, error))
    }

    fn op_subscribe(&mut self, event: &str, function: &str) -> ScriptResult<()> {
        if event.is_empty() {
            return Err(ScriptError::native("event name must not be empty"));
        }
        let (func, module) = self.resolve_function(function)?;
        self.subscribers.subs.push(Subscription {
            event: event.to_owned(),
            module,
            func,
        });
        self.subscribers.rebuild();
        Ok(())
    }

    fn op_drain(&mut self, budget: &DrainBudget) -> ScriptResult<DrainStats> {
        let _z = gwe_profiler::tracy_zone!("worker/lua/drain");
        let started = Instant::now();
        let mut stats = DrainStats::default();
        'outer: loop {
            if self.pending.is_empty() {
                while let Ok(batch) = self.events.try_recv() {
                    self.pending.push_back(batch);
                }
                // The cursor belongs to the front batch; a new batch always
                // starts at its first event.
                self.pending_front = 0;
                if self.pending.is_empty() {
                    break;
                }
            }
            // Check the budget before taking the next event (quota 0 delivers
            // nothing) and only report exhaustion when a batch event or a
            // queued/channel event actually remains.
            if drain_budget_spent(budget, &stats, started) {
                stats.budget_exhausted = self.has_pending_events();
                break;
            }
            let Some(batch) = self.pending.pop_front() else {
                break;
            };
            let start = self.pending_front;
            self.pending_front = 0;
            if start >= batch.events.len() {
                continue;
            }
            if start == 0 {
                stats.batches += 1;
            }
            let mut cache: Vec<Option<mlua::LuaString>> = Vec::new();
            let mut index = start;
            while index < batch.events.len() {
                if drain_budget_spent(budget, &stats, started) {
                    // Partially delivered: keep the cursor with the batch.
                    self.pending_front = index;
                    self.pending.push_front(batch);
                    stats.budget_exhausted = true;
                    break 'outer;
                }
                let event = batch.events[index];
                index += 1;
                self.deliver(&batch, &event, &mut cache, &mut stats)?;
            }
        }
        self.collect_sub_ops();
        stats.elapsed = started.elapsed();
        Ok(stats)
    }

    /// Whether at least one undelivered event remains in the local queue or
    /// on the channel (empty batches do not count as remaining work). Any
    /// ready channel batch is moved into the local queue first: `std::mpsc`
    /// has no non-destructive emptiness probe.
    fn has_pending_events(&mut self) -> bool {
        while let Ok(batch) = self.events.try_recv() {
            self.pending.push_back(batch);
        }
        let mut batches = self.pending.iter();
        let Some(front) = batches.next() else {
            return false;
        };
        if self.pending_front < front.events.len() {
            return true;
        }
        batches.any(|batch| !batch.events.is_empty())
    }

    fn deliver(
        &mut self,
        batch: &EventBatch,
        event: &gwe_script::ScriptEvent,
        cache: &mut Vec<Option<mlua::LuaString>>,
        stats: &mut DrainStats,
    ) -> ScriptResult<()> {
        stats.events += 1;
        let name = batch.symbols.get(event.name).unwrap_or("");
        let Some(handlers) = self.subscribers.index.get(name) else {
            stats.skipped += 1;
            return Ok(());
        };
        let name_string = cached_lua_string(&self.lua, &batch.symbols, event.name, cache)
            .map_err(|error| map_lua_error(name, error))?;
        let text_string = cached_lua_string(&self.lua, &batch.symbols, event.text, cache)
            .map_err(|error| map_lua_error(name, error))?;
        let table = self
            .lua
            .create_table_with_capacity(0, 5)
            .map_err(|error| map_lua_error(name, error))?;
        table
            .set("name", name_string)
            .and_then(|()| table.set("subject", event.subject as i64))
            .and_then(|()| table.set("int", event.int))
            .and_then(|()| table.set("number", event.number))
            .and_then(|()| table.set("text", text_string))
            .map_err(|error| map_lua_error(name, error))?;
        // Registration changes are collected after the drain. The index
        // selects the generation active at delivery (also for queued events).
        for &idx in handlers {
            let handler = &self.subscribers.subs[idx];
            let result = with_owner(&self.lua, &self.active_module, handler.module.clone(), || {
                handler.func.call::<()>(table.clone())
            });
            match result {
                Ok(()) => stats.deliveries += 1,
                Err(error) => {
                    stats.failed += 1;
                    self.last_error = Some(format!(
                        "event `{name}` handler failed: {}",
                        map_lua_error(name, error)
                    ));
                }
            }
        }
        Ok(())
    }
}

/// Whether a drain budget stops taking further events.
fn drain_budget_spent(budget: &DrainBudget, stats: &DrainStats, started: Instant) -> bool {
    let out_of_events = budget
        .max_events
        .is_some_and(|limit| stats.events >= limit as u64);
    let out_of_time = budget
        .max_time
        .is_some_and(|limit| started.elapsed() >= limit);
    out_of_events || out_of_time
}

fn same_function(a: &Function, b: &Function) -> bool {
    a.to_pointer() == b.to_pointer()
}

fn cached_lua_string(
    lua: &Lua,
    symbols: &SymbolTable,
    symbol: Sym,
    cache: &mut Vec<Option<mlua::LuaString>>,
) -> mlua::Result<mlua::LuaString> {
    let index = symbol.index() as usize;
    if cache.len() <= index {
        cache.resize(index + 1, None);
    }
    if let Some(existing) = &cache[index] {
        return Ok(existing.clone());
    }
    let text = symbols.get(symbol).unwrap_or("");
    let created = lua.create_string(text)?;
    cache[index] = Some(created.clone());
    Ok(created)
}

/// Splits a script loader error text into the message and its Lua traceback.
fn script_load_error(message: String) -> ScriptError {
    match message.find("stack traceback:") {
        Some(index) => {
            let line_start = message[..index].rfind('\n').map(|i| i + 1).unwrap_or(0);
            ScriptError::Runtime {
                message: message[..line_start]
                    .trim()
                    .trim_start_matches('>')
                    .trim()
                    .to_owned(),
                traceback: Some(message[line_start..].trim().to_owned()),
            }
        }
        None => ScriptError::Runtime {
            message: message.trim().to_owned(),
            traceback: None,
        },
    }
}

fn validate_module_name(name: &str) -> ScriptResult<()> {
    let mut chars = name.chars();
    let valid = match chars.next() {
        Some(first) if first.is_ascii_alphabetic() || first == '_' => {
            chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
        }
        _ => false,
    };
    if valid {
        Ok(())
    } else {
        Err(ScriptError::native(format!(
            "invalid module name `{name}` (expected a Lua identifier)"
        )))
    }
}

/// Registers `on(event, fn)` / `off(event[, fn])` in Lua globals.
fn register_script_events(
    lua: &Lua,
    ops: &Rc<RefCell<Vec<SubOp>>>,
    active_module: &ActiveOwner,
) -> mlua::Result<()> {
    let globals = lua.globals();

    let slot = active_module.clone();
    globals.set("__gwe_owner", lua.create_function(move |_, ()| {
        let owner = slot.borrow();
        Ok((owner.as_ref().map(|o| o.name.to_string()), owner.as_ref().map(|o| o.generation)))
    })?)?;
    // The returned native stores only owner data. Keeping the Lua function
    // itself in a Rust closure would root a callback cycle in the registry.
    let slot = active_module.clone();
    globals.set("__gwe_context", lua.create_function(move |lua, ()| {
        let slot = slot.clone();
        let owner = slot.borrow().clone();
        lua.create_function(move |lua, (f, args): (Function, mlua::MultiValue)| {
            if owner.as_ref().is_some_and(|o| !o.live.get()) {
                return Err(mlua::Error::runtime("module callback has been retired"));
            }
            with_owner(lua, &slot, owner.clone(), || f.call::<mlua::MultiValue>(args))
        })
    })?)?;
    globals.set("__gwe_install_lifecycle", lua.create_function(|lua, begin: Function| {
        lua.set_named_registry_value("gwe.lifecycle", begin)
    })?)?;

    let on_ops = ops.clone();
    let on_module = active_module.clone();
    let on = lua.create_function(move |lua, (event, func): (String, Function)| {
        check_hook_access(lua)?;
        if event.is_empty() {
            return Err(mlua::Error::runtime("on(): event name must not be empty"));
        }
        let module = on_module.borrow().clone();
        on_ops.borrow_mut().push(SubOp::Add(Subscription {
            event,
            module,
            func,
        }));
        Ok(())
    })?;
    globals.set("on", on)?;

    let off_ops = ops.clone();
    let off_module = active_module.clone();
    let off = lua.create_function(move |lua, args: Variadic<Value>| {
        check_hook_access(lua)?;
        let event = match args.first() {
            Some(Value::String(s)) => s.to_str()?.to_owned(),
            _ => return Err(mlua::Error::runtime("off(name[, fn]): name must be a string")),
        };
        let func = match args.get(1) {
            None | Some(Value::Nil) => None,
            Some(Value::Function(f)) => Some(f.clone()),
            Some(other) => {
                return Err(mlua::Error::runtime(format!(
                    "off(name[, fn]): fn must be a function, got {}",
                    other.type_name()
                )))
            }
        };
        let module = off_module.borrow().clone();
        off_ops.borrow_mut().push(SubOp::Remove {
            event,
            module,
            func,
        });
        Ok(())
    })?;
    globals.set("off", off)?;

    Ok(())
}
// Enforce the restriction at dispatch, even for native functions cached by Lua.
struct StrictHook;

pub(crate) fn check_hook_access(lua: &Lua) -> mlua::Result<()> {
    if lua.app_data_ref::<StrictHook>().is_some() {
        return Err(mlua::Error::runtime("native operation unavailable in strict save/load hook"));
    }
    Ok(())
}
