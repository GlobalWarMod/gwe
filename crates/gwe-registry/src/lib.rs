//! Extension-point primitives of GWE (plan 45 "Addon & Plugin API foundations",
//! stage API-0).
//!
//! A dependency-free contract crate that provides the common mechanisms every
//! subsystem builds its extension points from (plan 45 §4.1):
//!
//! | module | contents |
//! |---|---|
//! | [`ids`] | [`AddonId`], [`BuiltinId`], [`Owner`], [`Order`], [`Ctx`], [`RegistryKey`] |
//! | [`registry`] | [`Registry`] — typed named records with owners, order, conflict policy and version |
//! | [`list`] | [`ListRegistry`] — ordered keyless contributions (tabs, widgets, passes) |
//! | [`slot`] | [`ProviderSlot`] — one active provider of a subsystem slot |
//! | [`patch`] | [`Value`], [`PatchOp`], [`Patch`], [`PatchLayer`], [`AtomTrace`] — data patches with rollback |
//! | [`events`] | [`EventBus`] — typed + named events with schemas, ordered delivery, panic isolation |
//! | [`hooks`] | [`HookRegistry`] — priority-ordered `before`/`after`/`around`/`replace` hooks |
//! | [`scope`] | [`Scope`] / [`ScopeHandle`] — owner cleanup and deterministic rollback |
//! | [`hub`] | [`RegistryHub`] / [`RegistryRef`] — typed handles to domain registries |
//!
//! # Ownership and order (plan 45 §3.3, §4.1, Q3)
//!
//! Every registration carries an [`Owner`] taken from a [`Ctx`] (the active
//! addon scope) and an [`Order`] `(order, rank, seq)`. Iteration is ascending
//! by `Order`; higher values are applied later and win overrides/conflicts, so
//! "higher in the load list wins" holds uniformly for registries, patches and
//! provider slots.
//!
//! # Zero-cost without addons (P8)
//!
//! `is_empty()` / atomic counters guard the hot paths: [`EventBus::emit_typed`]
//! and [`HookRegistry::run`] return through a single atomic load when nothing
//! is subscribed/registered; an empty [`Registry`] is one `Vec::is_empty`.
//!
//! # Thread safety
//!
//! [`Registry`], [`ListRegistry`], [`ProviderSlot`], [`Scope`] are plain
//! `Send + Sync` value types (`T: Send + Sync`); [`EventBus`], [`HookRegistry`]
//! and [`RegistryHub`] are internally synchronized (`RwLock` + atomics) and
//! callable through `&self` from any thread.

#![forbid(unsafe_code)]
#![warn(missing_docs)]

pub mod error;
pub mod events;
pub mod hooks;
pub mod hub;
pub mod ids;
pub mod list;
pub mod patch;
pub mod registry;
pub mod scope;
pub mod slot;

pub use error::{EventError, HookError, HubError, RegistryError};
pub use events::{
    validate_event_name, EventBus, EventCall, EventFlags, EventName, EventReply, EventSchema,
    EventType, NamedHandler, SubOptions, SubscriptionId, TypedHandler, EVENT_FLAG_BATCH,
    EVENT_FLAG_CRITICAL, EVENT_FLAG_HAS_RESULT, MAX_EMIT_DEPTH, MAX_EVENT_NAME_LEN,
};
pub use hooks::{
    AfterFn, AroundFn, BeforeFn, HookConflict, HookFn, HookId, HookInfo, HookKind, HookOutcome,
    HookRegistry, HookRun, ReplaceFn, MAX_HOOK_POINT_LEN,
};
pub use hub::{RegistryHub, RegistryRef};
pub use ids::{
    validate_addon_id, AddonId, AddonIdError, BuiltinId, Ctx, Order, Owner, RegistryKey,
    ADDON_ID_MAX_LEN,
};
pub use list::{ListEntry, ListId, ListRegistry};
pub use patch::{
    apply_layers, apply_op, merge_value, AtomTrace, Patch, PatchError, PatchLayer, PatchOp,
    PatchReport, PatchResult, PatchTarget, Patchable, Value,
};
pub use registry::{
    ConflictPolicy, ConflictRecord, ConflictResolution, Entry, EntryState, PatchOutcome,
    RegisterOutcome, Registry,
};
pub use scope::{Scope, ScopeHandle};
pub use slot::ProviderSlot;
