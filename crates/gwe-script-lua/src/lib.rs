//! Lua adapter for the [`gwe_script`] contract (LuaJIT 2.1 via `mlua`, vendored).
//!
//! # Model
//!
//! * [`LuaEngine`] implements [`gwe_script::ScriptEngine`] and spawns
//!   [`LuaHost`] handles. Each VM owns its `mlua::Lua` state on a dedicated
//!   thread; host threads only send commands and event batches over channels,
//!   so Lua is never entered from engine worker threads.
//! * Calls into Lua (`eval`, `call`, module loading, event delivery) are
//!   synchronous commands executed on the VM thread in submission order.
//!   Events are asynchronous: `emit` only enqueues an [`gwe_script::EventBatch`]
//!   and `drain_events` delivers queued batches on the VM thread.
//! * Engine types are exposed as userdata without LuaBind: [`Vector`] and
//!   [`Entity`] implement `mlua::UserData` (static fields/methods), the same
//!   types implement [`gwe_script::ScriptObject`] so they cross the contract
//!   boundary as `ScriptValue::Object`, and any other host object implementing
//!   [`gwe_script::ScriptObject`] is bridged through [`HostObject`].
//! * Lua-side OOP is plain metatable code (`class(parent)` prelude), events are
//!   subscribed with `on(name, fn)` / `off(name[, fn])` and receive one table
//!   `{ name, subject, int, number, text }` per event.
//! * Modules: `load_module` runs the chunk in a fresh environment (its
//!   returned table, or the environment itself, becomes the module export and
//!   the global of the same name). `reload_module` hot-reloads with
//!   `on_unload` / `on_load` hooks, drops the old version's subscriptions and
//!   rolls back on any failure.
//! * Sandbox: [`gwe_script::SandboxLevel`] selects the standard library subset
//!   (`Trusted` = all, `Standard` = safe libs without `io`/`package`/`dofile`/
//!   `loadfile`/`os.execute`..., `Strict` = base + `table`/`string`/`math`/
//!   `bit`).
//! * X-Ray-compatible script loader ([`ScriptFs`] + [`LuaEngine::spawn_vm_with_fs`]):
//!   when the VM is given a script file system, `Standard` gets VFS-only
//!   `package`/`require`/`dofile`/`loadfile`/`io` and a lazy `_G` index that
//!   loads `gamedata/scripts/<name>.script` on the first read of a missing
//!   global (with the X-Ray namespace table and `<name>_initialize`),
//!   `Trusted` keeps the stdlib `io`/`package` and gets the VFS searcher, and
//!   `Strict` stays hermetic (no loader at all).
//! * Limits: per-call instruction/time budgets use a Lua debug hook
//!   (`HookTriggers::every_nth_instruction(1000)`, enforced by
//!   `ScriptError::BudgetExceeded`). LuaJIT never calls count hooks from
//!   compiled traces, so a VM with configured limits disables the JIT engine on
//!   creation (`jit.off()`) and runs in interpreter mode; VMs without limits
//!   install no hook and run at full JIT speed. Limits are therefore opt-in per
//!   VM (see `bench` output for the measured cost).
//! * Hot reload runs the new version first (compile, chunk, `on_load`) while
//!   the old one stays active; only on success does the old version's
//!   `on_unload` run and the swap happen. Any failure leaves the previous
//!   version, its global and its subscriptions untouched.
#![forbid(unsafe_code)]
#![warn(missing_docs)]

mod convert;
mod engine;
mod fs;
mod init;
mod loader;
mod loader_lua;
mod types;
mod vm;

pub use engine::LuaEngine;
pub use fs::{
    FsResult, MemoryFs, ScriptFs, MAX_WRITE_FILE_BYTES, MAX_WRITE_TOTAL_BYTES,
};
pub use types::{Entity, EntityObject, HostObject, Vector, VectorObject};
pub use vm::LuaHost;