//! Scripting contract for the GWE engine.
//!
//! This crate is a **contract**: it defines the traits, POD structs and value
//! types that the rest of the engine uses to talk to scripting VMs, without
//! depending on any concrete VM (no `mlua`, no `lua` types leak through).
//! Concrete backends live in adapter crates (`gwe-script-lua` today, a
//! `gwe-script-wasm` may follow).
//!
//! # Model
//!
//! * A [`ScriptEngine`] is a factory of VMs. Each [`ScriptHost`] handle owns a
//!   VM that lives on a **dedicated thread**; the handle is `Send + Sync` and
//!   is driven through commands. Script code is never entered by arbitrary
//!   engine worker threads: the host posts commands or event batches and the
//!   VM thread executes them in order.
//! * Values crossing the boundary are [`ScriptValue`] (plain data plus
//!   [`ScriptObject`] references for userdata-like engine objects such as
//!   `Vector` or `Entity`).
//! * World → script traffic is batched: the world fills an [`EventBatch`]
//!   (POD events + a per-batch [`SymbolTable`] for names/strings) and calls
//!   [`ScriptHost::emit`]; the VM thread drains batches on its own turn with
//!   [`ScriptHost::drain_events`].
//! * Capabilities are queried, never assumed ([`ScriptCapabilities`]).
//!
//! See `gwe/plans/08-scripting.md` (§5) for the architectural background.

#![forbid(unsafe_code)]
#![warn(missing_docs)]

mod capabilities;
mod error;
mod event;
mod host;
mod value;

pub use capabilities::{SandboxLevel, ScriptCapabilities, VmConfig, VmLimits};
pub use error::{ScriptError, ScriptResult};
pub use event::{EventBatch, ScriptEvent, Sym, SymbolTable};
pub use host::{
    DrainBudget, DrainStats, NativeFn, ReloadReport, ScriptEngine, ScriptHost, VmId,
};
pub use value::{ObjectRef, ScriptObject, ScriptValue};
