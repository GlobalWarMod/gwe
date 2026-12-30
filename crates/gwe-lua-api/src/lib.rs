//! GWE Lua API v0 — the mod-facing application layer over `gwe-script` /
//! `gwe-script-lua`.
//!
//! # Model
//!
//! * One [`LuaApi`] owns one Lua VM (a "script island" on its own thread) and
//!   one [`AssetRoot`] the mod modules are loaded from.
//! * Mods are plain Lua modules in the VFS (`scripts/<mod>/...lua`), loaded
//!   with [`LuaApi::load_module_vfs`], hot-reloaded with
//!   [`LuaApi::reload_module_vfs`] (rollback on any error) and removed with
//!   [`LuaApi::unload_module`].
//! * World → Lua: the host pushes typed [`GweEvent`]s
//!   ([`LuaApi::emit_batch`] / [`LuaApi::emit_event`]), then drives the VM with
//!   [`LuaApi::dispatch`] / [`LuaApi::tick`] under a [`DrainBudget`].
//! * Lua → world: mods only queue [`GweCommand`]s via `gwe.command(...)`; the
//!   host applies them in its commit phase after [`LuaApi::take_commands`].
//!   Lua never writes the simulation directly.
//! * State reads: a read-only [`WorldView`] snapshot (`gwe.entity(id)`,
//!   `gwe.entity_pos(id)`) that the host maintains (and that is updated from
//!   `entity_moved`/`goal_reached` events by default).
//!
//! # Lua surface (`gwe`)
//!
//! | Lua | Meaning |
//! |---|---|
//! | `gwe.version` | `"v0"` |
//! | `gwe.log(...)` | write a message to the host log (`log::info!`, target `gwe_lua`) |
//! | `gwe.tick()` | tick number set by the host via [`LuaApi::set_tick`] / [`LuaApi::tick`] |
//! | `gwe.time()` | seconds since [`LuaApi::open`] |
//! | `gwe.on(event, fn)` / `gwe.off(event[, fn])` | subscribe to world events (module-scoped) |
//! | `gwe.command(name, ...)` | queue a command (see [`GweCommand`]) → `true` if queued |
//! | `gwe.entity(id)` | `Entity` userdata snapshot (`id`, `name`, `position`) from [`WorldView`] |
//! | `gwe.entity_pos(id)` | `Vector` userdata position or `nil` when unknown |
//! | `gwe.vector(x, y, z)` | `Vector` userdata (also `Vector.new`, `vector(...)`) |
//! | `gwe.loc(id[, fallback])` | localized string from the X-Ray string table (`gamedata/configs/text/<lang>`); unknown id → `fallback` or the id itself (logged once) |
//! | `gwe.loc_lang()` | localization language loaded for `gwe.loc` ([`LuaApiConfig::lang`]) |
//! | `gwe.loc_has(id)` | whether the string table has an entry for `id` |
//! | `gwe.items.*` / `gwe.inventory.*` / `gwe.actor.*` | item registry, live inventory + wallet, actor vitals, equipment (`equip`, `unequip`, `equipped`, `equipment_stats`, `apply_upgrade`) and `gwe.events.*` (`item_picked`, `money_changed`, `player_damaged`) |
//! | `gwe.trade.*` | traders from the configs (`list_traders`, `trader`), `price`, transactional `buy` / `sell`, `register_trader` |
//! | `gwe.ui.*` | UI-4 bindings: declarative retained screens, callbacks, themes, hot reload ([`LuaUi`]) |
//! | `gwe.input.*` | Input bindings: actions, current bindings, rebind/unbind/reset + `appdata/controls.ltx`, conflicts, live context, key capture ([`LuaInput`]) |
//! | `gwe.save.*` | Save hooks + binary IO (plan 44, 44C): `on_save(writer)` / `on_load(reader)`, `slot()`, `is_loading()`, `write(name, fn)`, `read(name)`, writer/reader primitives, pure-table `table` codec ([`LuaSave`]) |
//!
//! Event handlers receive one table `{ name, subject, int, number, text }`
//! (see [`GweEvent`] for the slot mapping). `class(parent)`, `Vector`,
//! `Entity`, `on`/`off` come from the adapter prelude.
//!
//! # UI bindings (`gwe.ui.*`, UI-4)
//!
//! [`LuaApi::ui`] exposes [`LuaUi`]: named screens built declaratively from
//! Lua (`gwe.ui.screen("menu", function(v) ... end)`), stable node names
//! (`id`/`name` props), Lua callbacks (`on_click`, `on_change`, `on_checked`,
//! `on_tab`, `on_select`, `on_dismiss`), runtime setters/getters
//! (`gwe.ui.set_text(screen, id, text)`, ...), theme tokens
//! (`gwe.ui.theme{...}`) and hot reload with rollback
//! ([`LuaUi::reload_screen`]). The host lays out and draws the retained tree
//! through [`LuaUi::access`]; Lua is never executed in the frame path.
//!
//! # Threading
//!
//! [`LuaApi`] is `Send + Sync` but expected to live on one host thread. The VM
//! runs on its own thread and is never entered concurrently: `emit_batch` is
//! non-blocking, `dispatch`/`tick` perform a bounded drain, `take_commands`
//! swaps a host-side queue. Lua code is never executed in the engine's hot
//! path.
//!
//! # Limitations (v0)
//!
//! * No direct world writes from Lua — only [`GweCommand`]s.
//! * One VM / island; a second island means a second [`LuaApi`].
//! * `Entity` ids crossing into userdata are `u32` (adapter `Entity`), larger
//!   ids stay numeric in commands/events.
//! * Per-call budgets (`VmLimits`) disable the LuaJIT JIT for the VM; they are
//!   off by default.
//!
//! # Example
//!
//! ```no_run
//! use gwe_lua_api::{DrainBudget, GweEvent, LuaApi, LuaApiConfig};
//! use gwe_lua_api::Vector;
//!
//! let api = LuaApi::open("D:/Games/GlobalWarRust", LuaApiConfig::new())?;
//! api.load_module_vfs("my_mod", "scripts/my_mod/main.lua")?;
//! api.emit_batch([
//!     GweEvent::SimTick { tick: 1 },
//!     GweEvent::GoalReached { entity: 7, goal: "patrol".into(), pos: Vector::new(1.0, 0.0, 2.0) },
//! ])?;
//! let report = api.tick(1, DrainBudget::UNLIMITED)?;
//! for command in &report.commands {
//!     println!("{command:?}");
//! }
//! # Ok::<(), gwe_lua_api::LuaApiError>(())
//! ```

#![forbid(unsafe_code)]
#![warn(missing_docs)]

mod api;
mod classes;
mod command;
mod configs;
mod cvars;
mod db_compat;
mod db_lua_a;
mod db_lua_b;
mod dialogs;
mod error;
mod event;
mod gameplay;
mod input;
mod logic;
mod lifecycle;
mod save;
mod script_store;
mod scripts;
mod trade;
mod net;
mod xray_compat;
mod xray_fs_lua;
mod xray_ini;
mod xray_ini_lua;
mod xray_vfs;
pub use net::{
    NetIncomingRpc, NetNamedEvent, NetOutgoingRpc, NetPeerInfo, NetRpcValue, NetStats, SharedNet,
    MAX_INCOMING_EVENTS, MAX_INCOMING_RPC, MAX_OUTGOING_RPC, MAX_RPC_ARGS, MAX_RPC_NAME_BYTES,
    MAX_RPC_STRING_BYTES,
};
mod ui;
mod world;

pub use api::{LuaApi, LuaApiConfig, NetPumpReport, TickReport};
/// X-Ray `class "name"(parent)` declaration rewrite used when loading modules
/// (see [`classes::transform`]).
pub use classes::transform_class_syntax;
pub use command::GweCommand;
/// Lazily parsed, shared typed config database used by the equipment and
/// trade layers (`gwe.actor.equip*`, `gwe.trade.*`).
pub use configs::LazyConfigs;
pub use error::LuaApiError;
pub use event::{
    GweEvent, EVENT_DAMAGE, EVENT_ENTITY_MOVED, EVENT_GOAL_REACHED, EVENT_SIM_TICK,
};
pub use input::{LuaInput, SharedInput};
pub use logic::{
    AgentLogicView, LogicCommand, LogicRule, LogicShared, LogicSnapshot,
};
/// Save hooks + binary IO layer (`gwe.save.*`, plan 44): hook registry,
/// writer/reader and the `Lua` section blocks ([`LuaSave`]).
pub use save::{LoadReport, LuaSave, SaveCollection, SaveHookFailure, UnconsumedBlock};
pub use dialogs::{
    DialogReplyInfo, DialogSnapshot, DialogStepInfo, QuestJournalEntry, SharedDialogs, MAX_DIALOG_ACTIONS,
    MAX_DIALOG_PREDICATES,
};
pub use trade::SharedTrade;
pub use gameplay::{
    ActorSnapshot, ActorState, ConditionRates, EventValue, SharedActor, SharedEquipment, SharedInventory,
    SharedItems,
};
pub use ui::{
    LuaUi, LuaUiError, UiActionEvent, UiActionResult, UiScreenInfo, UiScreenRef, UiStats,
};
pub use scripts::AssetFs;
pub use script_store::{ScriptScalar, ScriptStoreHost, ScriptStoreRef};
pub use world::{EntityInfo, WorldView};
pub use xray_compat::XrayCompat;
/// Where `ini_file` / `getFS` writes of config paths go
/// ([`XrayCompat::ini_save_mode`], `gwe_assets::LtxSaveMode`).
pub use gwe_assets::LtxSaveMode;

/// Re-exported contract items used by the API surface (events, commands,
/// drain budget, script errors).
pub use gwe_script::{
    DrainBudget, DrainStats, ReloadReport, ScriptError, ScriptValue,
};
/// Re-exported userdata types that appear in [`GweEvent`] / [`GweCommand`]
/// payloads and in the Lua `Entity` / `Vector` API.
pub use gwe_script_lua::{Entity, Vector};
/// Shared cvar registry handle (`Arc<Mutex<CVars>>` from `gwe-core`) backing
/// `gwe.cvars.*` (see [`LuaApiConfig::with_cvars`]).
pub use gwe_core::SharedCVars;
