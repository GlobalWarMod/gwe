//! `LuaApi`: the Lua API v0 facade over `gwe-script` / `gwe-script-lua`.
//!
//! # What the layer does
//!
//! * Opens an [`AssetRoot`] (the `gamedata` tree) and one Lua VM ("island",
//!   `SandboxLevel::Standard` by default, no limits by default so LuaJIT stays
//!   JIT-compiled) on its own thread.
//! * Registers the `gwe` table in Lua: `gwe.log`, `gwe.time`, `gwe.tick`,
//!   `gwe.on` / `gwe.off` (subscriptions attributed to the calling module, so
//!   hot-reload/unload drops them), `gwe.command`, `gwe.entity`,
//!   `gwe.entity_pos`, `gwe.vector`.
//! * Gameplay bindings: `gwe.items.*` (item registry), `gwe.inventory.*` (live
//!   inventory + wallet), `gwe.actor.*` (vitals, equipment:
//!   `equip` / `unequip` / `equipped` / `equipment_stats` / `apply_upgrade`),
//!   `gwe.events.*` (`item_picked`, `money_changed`, `player_damaged`) and
//!   `gwe.trade.*` (traders, prices, transactional `buy` / `sell`). The
//!   item registry, the equipment database and the trade market are taken
//!   from the host when it hands them in; otherwise the item definitions are
//!   loaded from the configs of the opened root and the equipment/trade
//!   configs are parsed lazily on their first use (one shared `ConfigDb`).
//! * Loads / hot-reloads / unloads Lua modules from VFS paths via
//!   [`LuaApi::load_module_vfs`] / [`LuaApi::reload_module_vfs`] /
//!   [`LuaApi::unload_module`].
//! * Turns typed [`GweEvent`]s into an interned [`EventBatch`] and delivers
//!   them to Lua handlers on the VM thread with a bounded
//!   [`DrainBudget`] ([`LuaApi::emit_batch`], [`LuaApi::dispatch`],
//!   [`LuaApi::tick`]).
//! * Collects [`GweCommand`]s issued by Lua back through
//!   [`LuaApi::take_commands`] (or the [`TickReport`] of [`LuaApi::tick`]).
//! * Provides a read-only [`WorldView`] snapshot for `gwe.entity` /
//!   `gwe.entity_pos` ([`LuaApi::world`], [`LuaApi::set_world_view`]).
//!
//! # Threading
//!
//! [`LuaApi`] is `Send + Sync` (all shared state is `Arc`-based) but is meant
//! to be owned by one host thread: the Lua VM lives on its own thread and is
//! only entered through commands / event batches. `emit_batch` never blocks;
//! `dispatch` / `tick` block until the VM finished the bounded drain, which is
//! how the host learns that handlers ran; `take_commands` only locks a small
//! host-side queue. Lua never runs in the world's hot path.
//!
//! # Profiling zones
//!
//! `lua_api/emit_batch`, `lua_api/dispatch`, `lua_api/commands`,
//! `lua_api/reload` (via [`gwe_profiler::zone`]).

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::Instant;

use gwe_assets::{decode_text, AssetRoot};
use gwe_script::{
    DrainBudget, DrainStats, NativeFn, ReloadReport, SandboxLevel, ScriptHost, ScriptResult,
    ScriptValue, VmConfig, VmLimits,
};
use gwe_script_lua::LuaEngine;
use gwe_ui_xray::StringTable;

use crate::classes::transform_class_syntax;
use crate::scripts::AssetFs;
use crate::script_store::{ScriptScalar, ScriptStoreRef};
use crate::xray_compat::{self, XrayCompat};
use crate::logic::{self, LogicShared};
use crate::dialogs::{self, SharedDialogs};
use crate::command::{parse_command, GweCommand};
use crate::cvars;
use crate::save;
use crate::error::LuaApiError;
use crate::net::{self, SharedNet};
use crate::event::{build_batch, GweEvent};
use crate::input::{self, LuaInput, SharedInput};
use crate::trade::{self, SharedTrade};
use crate::gameplay::events::{payload_table, EVENTS_PRELUDE};
use crate::gameplay::inventory::INVENTORY_PRELUDE;
use crate::gameplay::actor::ACTOR_PRELUDE;
use crate::gameplay::{
    self, EventValue, SharedActor, SharedEquipment, SharedInventory, SharedItems,
};
use crate::ui::{natives, prelude::UI_PRELUDE, LuaUi, UiInner};
use crate::world::WorldView;
/// Lua prelude that extends the `gwe` table registered by native functions.
///
/// `gwe.on`/`gwe.off` delegate to the adapter's `on`/`off` so subscriptions
/// made from a module's `on_load` (or its chunk) are attributed to that module
/// and dropped when the module is reloaded or unloaded. `gwe.entity` and
/// `gwe.entity_pos` build real `Entity`/`Vector` userdata from the world
/// snapshot so Lua keeps the full userdata API (fields, methods, operators).
const PRELUDE: &str = r#"
gwe = gwe or {}
gwe.version = "v0"
function gwe.on(event, fn) return on(event, fn) end
function gwe.off(event, fn) return off(event, fn) end
function gwe.vector(x, y, z) return Vector.new(x or 0, y or 0, z or 0) end
function gwe.entity(id)
    local info = gwe._entity_info(id)
    if info then
        return Entity.new(id, info.name, info.x, info.y, info.z)
    end
    return Entity.new(id, "", 0, 0, 0)
end
function gwe.entity_pos(id)
    local info = gwe._entity_info(id)
    if not info then return nil end
    return Vector.new(info.x, info.y, info.z)
end
gwe.level = gwe.level or {}
function gwe.level.name() return gwe._level_name() end
-- Game clock: GWE has no game time in the Lua API yet (W2: `gwe.time`), so the
-- queries answer 0 instead of failing; `level.get_time_*` of the X-Ray shim
-- forwards here.
function gwe.level.get_time_hours() return 0 end
function gwe.level.get_time_minutes() return 0 end
function gwe.level.get_time_days() return 0 end
"#;

/// Configuration of [`LuaApi::open`].
#[derive(Clone, Debug)]
pub struct LuaApiConfig {
    /// VM name (used in the VM thread name `gwe-script-<name>-<id>`).
    /// Default: `"mods"`.
    pub vm_name: String,
    /// Sandbox level exposed to mods. Default: [`SandboxLevel::Standard`]
    /// (no `io` / `package` / `dofile` / `loadfile` / `os.execute`).
    pub sandbox: SandboxLevel,
    /// Per-call instruction/time budgets. Default: [`VmLimits::UNLIMITED`],
    /// which keeps the LuaJIT JIT compiler enabled; setting any limit disables
    /// the JIT for the whole VM (budgets use a debug hook).
    pub limits: VmLimits,
    /// Maximum number of queued commands between Lua and `take_commands`.
    /// Overflowing `gwe.command` calls return `false`, are dropped and counted
    /// in [`LuaApi::commands_dropped`]. Default: `65_536`.
    pub max_pending_commands: usize,
    /// When `true` (default), emitting [`GweEvent::EntityMoved`] /
    /// [`GweEvent::GoalReached`] updates positions in the shared [`WorldView`]
    /// before the batch is handed to the VM.
    pub sync_world_view_from_events: bool,
    /// Localization language of `gwe.loc` (`gamedata/configs/text/<lang>`).
    /// Default: `"rus"`.
    pub lang: String,
    /// Live input layout shared with the application (`AppInput`) so that
    /// `gwe.input.rebind/unbind/reset` take effect immediately. Default: the
    /// built-in default layout.
    pub input: SharedInput,
    /// Shared item registry (`gwe.items.*`, `gwe.inventory.weight`, trade
    /// prices). Default: empty registry, which [`LuaApi::open`] fills from the
    /// configs of the opened root when they exist.
    pub items: SharedItems,
    /// Live inventory + wallet (`gwe.inventory.*`, `gwe.actor.state().money`).
    /// Default: empty inventory.
    pub inventory: SharedInventory,
    /// Live actor vitals (`gwe.actor.*`); its wallet is `inventory`.
    /// Default: fresh actor (`hp 100 / stamina 100 / ammo 0`) over `inventory`.
    pub actor: SharedActor,
    /// Shared scheme/selector layer state (`gwe.logic.*`, `gwe.ai.*`).
    /// Default: fresh empty state.
    pub logic: LogicShared,
    /// Shared trade market (`gwe.trade.*`). `None` (default): [`LuaApi::open`]
    /// binds the market to a lazily parsed config database of the opened root
    /// (the traders of `configs/misc/trade/**` are read on the first
    /// `gwe.trade.*` call, so a session that never trades parses nothing).
    /// `Some` ([`LuaApiConfig::with_trade`]): the host-supplied market is used
    /// as is, even when it holds no traders yet.
    pub trade: Option<SharedTrade>,
    /// Shared dialogue state (`gwe.dialogs.*`): the dialogue database of the
    /// opened root, the actor dialogue state (info flags, facts, relation),
    /// the active session and the script hook registries. Default: empty —
    /// [`LuaApi::open`] builds one from the opened root and the shared
    /// inventory (the catalogue is read lazily on the first `gwe.dialogs.*`
    /// call).
    pub dialogs: SharedDialogs,
    /// Shared equipment database + equipped state (`gwe.actor.equip`,
    /// `gwe.actor.unequip`, `gwe.actor.equipped`, `gwe.actor.apply_upgrade`).
    /// `None` (default): [`LuaApi::open`] binds the equipment layer to a
    /// lazily parsed config database of the opened root
    /// (`configs/misc/outfit/**`, `misc/outfit_upgrades/**`). `Some`
    /// ([`LuaApiConfig::with_equipment`]): the host-supplied state is used as
    /// is, even when it holds no outfits yet.
    pub equipment: Option<SharedEquipment>,
    /// Name of the current level (`gwe.level.name()`, X-Ray `level.name()`).
    /// Default: `""`. The host sets it when it loads a level
    /// ([`LuaApi::set_level_name`]).
    pub level_name: String,
    /// Writable area for scripts (`io.open("appdata/...", "w")`): the directory
    /// backing virtual `appdata/...` paths. `None` (default) = auto: the
    /// `appdata` directory of the game root when it exists, otherwise writes
    /// are disabled with an explicit error. See
    /// [`LuaApiConfig::with_script_write_dir`] / [`LuaApiConfig::without_script_writes`].
    pub script_write_dir: Option<PathBuf>,
    /// X-Ray compatibility layer (plan 49, W0/W1): shim globals, `_g.script`
    /// load, eager namespaces. Default: off. See [`XrayCompat`].
    pub xray: XrayCompat,
    /// Host script store behind `gwe.script.*` / the `db.storage` mirror
    /// (plan 50 §3.5, hybrid C+D): `gwe-sim::script_store::SharedScriptStore`
    /// implements [`crate::ScriptStoreHost`]. Default: `None` — no Rust mirror,
    /// the Lua `db.storage` records stay plain Lua tables (`gwe.script.*`
    /// answers `false`/`nil`).
    pub script_store: Option<ScriptStoreRef>,
    /// Shared cvar registry (`gwe.cvars.*`, [`gwe_core::SharedCVars`]).
    /// Default: a fresh registry with the built-in engine cvars
    /// (`gwe_core::register_engine_cvars`). Pass the application's registry
    /// with [`LuaApiConfig::with_cvars`] so mods see the console / renderer
    /// values and mod changes reach the game.
    pub cvars: gwe_core::SharedCVars,
}

/// Default registry handed to Lua when the host does not share its own: a
/// fresh registry with the built-in engine cvars.
fn default_cvars() -> gwe_core::SharedCVars {
    let mut registry = gwe_core::CVars::new();
    gwe_core::register_engine_cvars(&mut registry);
    Arc::new(Mutex::new(registry))
}

impl Default for LuaApiConfig {
    fn default() -> Self {
        let inventory = SharedInventory::empty();
        Self {
            vm_name: "mods".to_owned(),
            sandbox: SandboxLevel::Standard,
            limits: VmLimits::UNLIMITED,
            max_pending_commands: 65_536,
            sync_world_view_from_events: true,
            lang: "rus".to_owned(),
            input: SharedInput::default_map(),
            items: SharedItems::empty(),
            actor: SharedActor::new(Default::default(), inventory.clone()),
            inventory,
            logic: LogicShared::new(),
            trade: None,
            equipment: None,
            dialogs: SharedDialogs::empty(),
            level_name: String::new(),
            script_write_dir: None,
            xray: XrayCompat::default(),
            script_store: None,
            cvars: default_cvars(),
        }
    }
}

impl LuaApiConfig {
    /// Default configuration (see [`LuaApiConfig::default`]).
    pub fn new() -> Self {
        Self::default()
    }

    /// Sets the VM name.
    pub fn with_vm_name(mut self, name: impl Into<String>) -> Self {
        self.vm_name = name.into();
        self
    }

    /// Sets the sandbox level.
    pub fn with_sandbox(mut self, sandbox: SandboxLevel) -> Self {
        self.sandbox = sandbox;
        self
    }

    /// Sets per-call budgets (setting any limit turns the JIT off).
    pub fn with_limits(mut self, limits: VmLimits) -> Self {
        self.limits = limits;
        self
    }

    /// Sets the command queue capacity.
    pub fn with_max_pending_commands(mut self, max: usize) -> Self {
        self.max_pending_commands = max;
        self
    }

    /// Enables or disables syncing the [`WorldView`] from emitted events.
    pub fn with_sync_world_view_from_events(mut self, enabled: bool) -> Self {
        self.sync_world_view_from_events = enabled;
        self
    }

    /// Sets the localization language loaded for `gwe.loc` (`"rus"`, `"eng"`).
    pub fn with_lang(mut self, lang: impl Into<String>) -> Self {
        self.lang = lang.into();
        self
    }

    /// Sets the live input layout shared with the application
    /// ([`SharedInput`], `gwe.input.*`). Default: the built-in default layout.
    pub fn with_input(mut self, input: SharedInput) -> Self {
        self.input = input;
        self
    }

    /// Sets the shared cvar registry (`gwe.cvars.*`, [`gwe_core::SharedCVars`]).
    /// Default: a fresh registry with the built-in engine cvars. Pass the
    /// application's registry so the console, the renderer and mods see the
    /// same values.
    pub fn with_cvars(mut self, cvars: gwe_core::SharedCVars) -> Self {
        self.cvars = cvars;
        self
    }

    /// Sets the shared item registry (`gwe.items.*`,
    /// `gwe.inventory.weight`). Without it [`LuaApi::open`] loads the item
    /// definitions of the opened root's configs.
    pub fn with_items(mut self, items: SharedItems) -> Self {
        self.items = items;
        self
    }

    /// Sets the shared inventory + wallet (`gwe.inventory.*`). Default: empty
    /// inventory. When [`LuaApiConfig::with_actor`] is not called the default
    /// actor is rebuilt over this inventory so `gwe.actor.state().money`
    /// reads the same wallet.
    pub fn with_inventory(mut self, inventory: SharedInventory) -> Self {
        self.actor = SharedActor::new(Default::default(), inventory.clone());
        self.inventory = inventory;
        self
    }

    /// Sets the shared actor vitals (`gwe.actor.*`). Call after
    /// [`LuaApiConfig::with_inventory`] so both share one wallet.
    pub fn with_actor(mut self, actor: SharedActor) -> Self {
        self.actor = actor;
        self
    }

    /// Sets the shared scheme/selector logic state (`gwe.logic.*`, `gwe.ai.*`).
    pub fn with_logic(mut self, logic: LogicShared) -> Self {
        self.logic = logic;
        self
    }

    /// Sets the shared equipment database (`gwe.actor.equip`,
    /// `gwe.actor.apply_upgrade`). Without it [`LuaApi::open`] binds the
    /// equipment layer to a lazily parsed config database of the opened root.
    /// A handle passed here is used as is, even when it holds no outfits yet
    /// (the host can fill it later through [`SharedEquipment`] methods).
    pub fn with_equipment(mut self, equipment: SharedEquipment) -> Self {
        self.equipment = Some(equipment);
        self
    }

    /// Sets the shared trade market (`gwe.trade.*`). Without it
    /// [`LuaApi::open`] binds the market to a lazily parsed config database of
    /// the opened root. A handle passed here is used as is, even when it holds
    /// no traders yet (the host can register traders later through
    /// [`SharedTrade`] methods and Lua sees the same object).
    pub fn with_trade(mut self, trade: SharedTrade) -> Self {
        self.trade = Some(trade);
        self
    }

    /// Sets the shared dialogue state (`gwe.dialogs.*`). Without it
    /// [`LuaApi::open`] reads the dialogue catalog of the opened root.
    pub fn with_dialogs(mut self, dialogs: SharedDialogs) -> Self {
        self.dialogs = dialogs;
        self
    }

    /// Sets the level name returned by `gwe.level.name()` (X-Ray `level.name()`).
    pub fn with_level_name(mut self, name: impl Into<String>) -> Self {
        self.level_name = name.into();
        self
    }

    /// Sets the directory backing virtual `appdata/...` script writes
    /// (`io.open("appdata/...", "w")`).
    pub fn with_script_write_dir(mut self, dir: impl Into<PathBuf>) -> Self {
        self.script_write_dir = Some(dir.into());
        self
    }

    /// Disables script writes: `io.open(path, "w")` fails with an explicit
    /// message (reads stay available).
    pub fn without_script_writes(mut self) -> Self {
        self.script_write_dir = Some(PathBuf::new());
        self
    }

    /// Enables the X-Ray compatibility layer (plan 49, W0/W1): shim globals,
    /// `_g.script` loaded as the global namespace script, eager namespaces.
    pub fn with_xray_compat(mut self, compat: XrayCompat) -> Self {
        self.xray = compat;
        self
    }

    /// Attaches the host script store (`gwe.script.*`, `db.storage` mirror).
    pub fn with_script_store(mut self, store: ScriptStoreRef) -> Self {
        self.script_store = Some(store);
        self
    }
    fn vm_config(&self) -> VmConfig {
        VmConfig::new(&self.vm_name)
            .with_sandbox(self.sandbox)
            .with_limits(self.limits)
    }
}


/// Outcome of [`LuaApi::pump_net`]: how many incoming RPC / named events were dispatched.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct NetPumpReport {
    /// Incoming RPC calls dispatched to `gwe.net` handlers.
    pub rpcs: usize,
    /// Incoming named events dispatched to `gwe.events` handlers.
    pub events: usize,
}
/// Result of one [`LuaApi::tick`] call: drain statistics and collected commands.
#[derive(Clone, Debug)]
pub struct TickReport {
    /// Tick number passed to [`LuaApi::tick`].
    pub tick: u64,
    /// Statistics of the event drain performed during the tick.
    pub drain: DrainStats,
    /// Commands issued by Lua handlers since the previous collection.
    pub commands: Vec<GweCommand>,
}

/// Lua API v0: one Lua VM plus VFS module loading, world events, commands and
/// a read-only world snapshot.
pub struct LuaApi {
    assets: AssetRoot,
    pub(crate) host: Arc<dyn ScriptHost>,
    tick: Arc<AtomicU64>,
    world: Arc<RwLock<Arc<WorldView>>>,
    commands: Arc<Mutex<Vec<GweCommand>>>,
    dropped_commands: Arc<AtomicU64>,
    sync_world_view_from_events: bool,
    opened_at: Instant,
    ui: LuaUi,
    input: LuaInput,
    items: SharedItems,
    inventory: SharedInventory,
    actor: SharedActor,
    strings: Arc<StringTable>,
    loc_missing: Arc<Mutex<HashSet<String>>>,
    logic: LogicShared,
    trade: SharedTrade,
    equipment: SharedEquipment,
    dialogs: SharedDialogs,
    cvars: gwe_core::SharedCVars,
    save: save::LuaSave,
    net: SharedNet,
    level_name: Arc<RwLock<String>>,
    script_store: Option<ScriptStoreRef>,
}
impl LuaApi {
    /// Opens an asset root, spawns the Lua VM and registers the `gwe` API.
    ///
    /// `root` may be a directory that contains `gamedata/` or the `gamedata`
    /// directory itself (see [`AssetRoot::open`]). The VM runs on its own
    /// thread; this call waits for it to become ready.
    pub fn open(root: impl AsRef<Path>, config: LuaApiConfig) -> Result<Self, LuaApiError> {
        let root = root.as_ref();
        let assets = AssetRoot::open(root)?;
        let engine = LuaEngine::new();
        // The script file system: `gamedata` is read-only, `appdata/...` is the
        // writable area (`None` when the config disabled it).
        let write_root = match &config.script_write_dir {
            Some(dir) if dir.as_os_str().is_empty() => None,
            Some(dir) => Some(dir.clone()),
            None => default_write_root(&assets),
        };
        let fs = Arc::new(AssetFs::new(assets.clone(), write_root.clone()));
        let host = engine.spawn_vm_with_fs(config.vm_config(), fs)?;
        let opened_at = Instant::now();
        let level_name: Arc<RwLock<String>> = Arc::new(RwLock::new(config.level_name.clone()));
        let tick = Arc::new(AtomicU64::new(0));
        let world: Arc<RwLock<Arc<WorldView>>> =
            Arc::new(RwLock::new(Arc::new(WorldView::new())));
        let commands: Arc<Mutex<Vec<GweCommand>>> = Arc::new(Mutex::new(Vec::new()));
        let dropped_commands = Arc::new(AtomicU64::new(0));
        let strings = Arc::new(StringTable::load(root, &config.lang));
        let loc_missing: Arc<Mutex<HashSet<String>>> = Arc::new(Mutex::new(HashSet::new()));
        log::debug!(
            target: "gwe_lua",
            "loc: lang '{}' loaded {} strings from {} text files ({} warnings)",
            strings.language,
            strings.len(),
            strings.files_loaded,
            strings.warnings.len()
        );
        let logic = config.logic.clone();
        // Dialogs: the host may hand a shared dialogue state in; otherwise
        // the dialogue catalog of the opened root is bound to the shared
        // inventory (the database itself is read lazily on the first
        // `gwe.dialogs.*` call: parsing 87 XML files takes longer than the
        // whole API open).
        let dialogs = if config.dialogs.is_empty() {
            SharedDialogs::from_root(root, config.inventory.clone())
        } else {
            config.dialogs.clone()
        };
        // Items: the host normally hands its item registry in; without one the
        // configs of the opened root are parsed (gwe.items.*,
        // gwe.inventory.weight(), trade prices and weights).
        let items = if config.items.is_empty() {
            SharedItems::new(gwe_items::ItemRegistry::load(root))
        } else {
            config.items.clone()
        };
        // Equipment + trade: a handle handed in by the host is used as is
        // (`Some`, even when it is still empty). Otherwise both layers share
        // one *lazy* `ConfigDb` of the opened root: it is parsed on the first
        // equipment / trade call, so a UI-only session pays nothing, and the
        // traders / outfits are read at most once per session (previously
        // `open` parsed the config tree up to three times eagerly).
        let configs = crate::configs::LazyConfigs::new(root);
        let equipment = match config.equipment.clone() {
            Some(equipment) => equipment,
            None => SharedEquipment::lazy(configs.clone()),
        };
        let trade = match config.trade.clone() {
            Some(trade) => trade,
            None => trade::SharedTrade::lazy(configs.clone(), items.clone()),
        };
        // The trade weight limit follows the equipped set (`50 kg + outfit
        // bonus`) unless the host overrides it with `set_max_weight`.
        trade.attach_equipment(equipment.clone());
        let ui = LuaUi::new(host.clone(), assets.clone());
        let input = LuaInput::new(
            host.clone(),
            config.input.clone(),
            root.join("appdata").join("controls.ltx"),
        );
        input::natives::register(&host, input.inner())?;
        register_natives(
            &host,
            opened_at,
            tick.clone(),
            world.clone(),
            commands.clone(),
            dropped_commands.clone(),
            config.max_pending_commands,
            ui.shared(),
            strings.clone(),
            loc_missing.clone(),
            level_name.clone(),
        )?;
        host.eval(PRELUDE)?;
        host.eval(UI_PRELUDE)?;
        host.eval(input::prelude::INPUT_PRELUDE)?;
        cvars::register_natives(&host, &config.cvars)?;
        host.eval(cvars::CVARS_PRELUDE)?;
        gameplay::register_all(
            &host,
            &items,
            &config.inventory,
            &config.actor,
            &equipment,
        )?;
        host.eval(EVENTS_PRELUDE)?;
        host.eval(INVENTORY_PRELUDE)?;
        host.eval(ACTOR_PRELUDE)?;
        host.eval(gameplay::equipment::EQUIPMENT_PRELUDE)?;
        logic::register_natives(&host, &logic)?;
        host.eval(logic::LOGIC_PRELUDE)?;
        trade::register_natives(&host, &trade, &config.inventory)?;
        host.eval(trade::TRADE_PRELUDE)?;
        dialogs::register_natives(&host, &dialogs)?;
        host.eval(dialogs::DIALOGS_PRELUDE)?;
        let save = save::register(&host)?;
        let net = SharedNet::new();
        net::register_natives(&host, &net)?;
        host.eval(net::NET_PRELUDE)?;
        crate::classes::register_all(&host, root, configs)?;
        // X-Ray compatibility layer (plan 49, W0/W1): the shim needs the
        // `gwe.classes` `class` it wraps, so it is installed last. The
        // `getFS()` / `ini_file` facades read the same asset root and write
        // through the `appdata` overlay (`write_root`) / the game root.
        xray_compat::install(
            &host,
            &config.xray,
            config.script_store.as_ref(),
            &assets,
            write_root.as_deref(),
            root,
        )?;
        if let Some(global) = &config.xray.global_script {
            host.eval(&format!(
                "return __gwe_script_load_global({})",
                crate::scripts::lua_literal(global)
            ))?;
        }
        for name in &config.xray.preload {
            host.eval(&format!(
                "return __gwe_script_load_namespace({})",
                crate::scripts::lua_literal(name)
            ))?;
        }
        Ok(Self {
            assets,
            host,
            tick,
            world,
            commands,
            dropped_commands,
            sync_world_view_from_events: config.sync_world_view_from_events,
            opened_at,
            ui,
            input,
            items,
            inventory: config.inventory,
            actor: config.actor,
            logic,
            trade,
            equipment,
            dialogs,
            cvars: config.cvars.clone(),
            save,
            net,
            strings,
            loc_missing,
            level_name,
            script_store: config.script_store,
        })
    }

    /// Sets the level name returned by `gwe.level.name()` (X-Ray `level.name()`).
    pub fn set_level_name(&self, name: impl Into<String>) {
        let mut slot = self
            .level_name
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        *slot = name.into();
    }

    /// Name of the current level (`gwe.level.name()`); empty when the host has
    /// not set one yet.
    pub fn level_name(&self) -> String {
        self.level_name
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }


    /// Host script store behind `gwe.script.*` / the `db.storage` mirror
    /// (`None` when [`LuaApiConfig::with_script_store`] was not called).
    pub fn script_store(&self) -> Option<&ScriptStoreRef> {
        self.script_store.as_ref()
    }

    /// Pushes a native mirror field write into the Lua record backing
    /// (`__gwe_script_store_push(id, key, value)`): `db.storage[id].<key>` (or
    /// `db.actor.<key>` for actor vitals) sees the value immediately. `None`
    /// clears the field. No-op when the shim / Lua facade is not installed.
    pub fn script_store_push(
        &self,
        id: u32,
        key: &str,
        value: Option<&ScriptScalar>,
    ) -> Result<(), LuaApiError> {
        let literal = match value {
            Some(scalar) => scalar.lua_literal(),
            None => "nil".to_owned(),
        };
        self.eval(&format!(
            "if __gwe_script_store_push then return __gwe_script_store_push({id}, {}, {literal}) end return false",
            crate::scripts::lua_literal(key)
        ))?;
        Ok(())
    }

    /// Drops the Lua record `db.storage[id]` (native `net_destroy` / entity
    /// removal path; the Rust record is released by the store itself).
    pub fn script_store_drop(&self, id: u32) -> Result<(), LuaApiError> {
        self.eval(&format!(
            "if __gwe_db_drop_record then return __gwe_db_drop_record({id}) end return false"
        ))?;
        Ok(())
    }

    /// Reconciles the Rust store with the Lua `db.storage` map: records whose
    /// Lua entry was removed with `db.storage[id] = nil` (which bypasses
    /// `__newindex` in LuaJIT) are released. Returns the number released.
    pub fn script_store_sync(&self) -> Result<usize, LuaApiError> {
        let value = self.eval(
            "if __gwe_script_store_sync then return __gwe_script_store_sync() end return 0",
        )?;
        Ok(value.as_i64().unwrap_or(0).max(0) as usize)
    }
    /// Scheme/selector Lua layer shared state (`gwe.logic.*`, `gwe.ai.*`):
    /// the host publishes logic snapshots and drains queued logic commands.
    pub fn logic(&self) -> &LogicShared {
        &self.logic
    }

    /// Shared dialogue state (`gwe.dialogs.*`): the dialogue database of the
    /// opened root, the actor dialogue state (info flags, facts, relation), the
    /// active session and the script hook registries. The application UI reads
    /// and drives the same state.
    pub fn dialogs(&self) -> &SharedDialogs {
        &self.dialogs
    }

    /// Localization string table backing `gwe.loc` (`gamedata/configs/text`
    /// of [`LuaApiConfig::lang`]); the application uses it to translate the
    /// dialogue texts it shows.
    pub fn strings(&self) -> Arc<StringTable> {
        self.strings.clone()
    }

    /// Equipment database + equipped state backing `gwe.actor.equip` /
    /// `gwe.actor.unequip` / `gwe.actor.apply_upgrade`.
    pub fn equipment(&self) -> &SharedEquipment {
        &self.equipment
    }

    /// Trade market backing `gwe.trade.*` (traders, stock, prices). The host
    /// can inspect or replace it; Lua calls it through the natives.
    pub fn trade(&self) -> &SharedTrade {
        &self.trade
    }

    /// UI binding layer (`gwe.ui.*`): declarative screens, runtime setters,
    /// theme patches, hot reload and cached layout/draw access.
    pub fn ui(&self) -> &LuaUi {
        &self.ui
    }

    /// Input binding layer (`gwe.input.*`): live action layout shared with
    /// the application, rebind/unbind/reset persisted to
    /// `appdata/controls.ltx`, conflict queries and key capture delivery.
    pub fn input(&self) -> &LuaInput {
        &self.input
    }

    /// Shared cvar registry (`gwe.cvars.*`): the same handle the console,
    /// the renderer and the archive file use when the host shared it through
    /// [`LuaApiConfig::with_cvars`].
    pub fn cvars(&self) -> &gwe_core::SharedCVars {
        &self.cvars
    }

    /// Save hooks + binary IO layer (`gwe.save.*`, plan 44, stage 44C): hook
    /// registry (`on_save`/`on_load`), the limit-aware Lua writer/reader and
    /// table codec, `Lua` section block collection and load invocation
    /// ([`LuaSave`]). The application save loader drives it; the VM itself
    /// never saves on its own.
    pub fn save(&self) -> &save::LuaSave {
        &self.save
    }

    /// Network bridge (`gwe.net.*`, wave 22C): the application installs a clone of this handle
    /// into the active network session, which feeds it peer info, RPC calls and named events.
    pub fn net(&self) -> &SharedNet {
        &self.net
    }

    /// Drains the incoming RPC calls and named events queued in [`SharedNet`] and dispatches
    /// them to `gwe.net` / `gwe.events` handlers on the VM. Handler failures are isolated with
    /// `pcall` in the Lua prelude. `rpcs` counts RPC calls delivered, `events` counts event
    /// handler invocations.
    pub fn pump_net(&self) -> NetPumpReport {
        let mut report = NetPumpReport::default();
        for rpc in self.net.take_incoming_rpc() {
            let args = [
                ScriptValue::Str(rpc.name),
                ScriptValue::Int(i64::from(rpc.sender)),
                crate::net::args_table(&rpc.args),
            ];
            match self.host.call("gwe.net._dispatch", &args) {
                Ok(_) => report.rpcs += 1,
                Err(error) => {
                    log::warn!(target: "gwe_lua", "gwe.net: rpc dispatch failed: {error}")
                }
            }
        }
        for event in self.net.take_incoming_events() {
            let fields: Vec<(&str, EventValue)> = event
                .fields
                .iter()
                .map(|(key, value)| (key.as_str(), value.clone()))
                .collect();
            match self.emit_named(&event.name, &fields) {
                Ok(count) => report.events += count,
                Err(error) => log::warn!(
                    target: "gwe_lua",
                    "gwe.net: event '{}' dispatch failed: {error}",
                    event.name
                ),
            }
        }
        report
    }

    /// Shared item registry backing `gwe.items.*`.
    pub fn items(&self) -> &SharedItems {
        &self.items
    }

    /// Shared inventory + wallet backing `gwe.inventory.*`.
    pub fn inventory(&self) -> &SharedInventory {
        &self.inventory
    }

    /// Shared actor vitals backing `gwe.actor.*`.
    pub fn actor(&self) -> &SharedActor {
        &self.actor
    }

    /// Localized string for `id` from the X-Ray string table loaded at
    /// [`LuaApi::open`] (`gamedata/configs/text/<lang>/*.xml`, language from
    /// [`LuaApiConfig::lang`]). Unknown ids are returned unchanged (X-Ray
    /// `translate` rule) and logged once. Mirrors the Lua `gwe.loc(id)` helper.
    pub fn loc(&self, id: &str) -> String {
        match self.strings.resolve(id) {
            Some(value) => value.to_owned(),
            None => {
                self.warn_missing_loc(id);
                id.to_owned()
            }
        }
    }

    /// Localization language loaded for `gwe.loc` (e.g. `"rus"`).
    pub fn loc_lang(&self) -> &str {
        &self.strings.language
    }

    /// Number of string table entries loaded for `gwe.loc`.
    pub fn loc_len(&self) -> usize {
        self.strings.len()
    }

    fn warn_missing_loc(&self, id: &str) {
        let mut missing = self
            .loc_missing
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if missing.len() < 4096 && missing.insert(id.to_owned()) {
            log::warn!(
                target: "gwe_lua",
                "gwe.loc: unknown string id `{id}` (lang '{}')",
                self.strings.language
            );
        }
    }

    /// The underlying scripting host (for `eval`/`call`/introspection beyond
    /// the `gwe` API).
    pub fn host(&self) -> &Arc<dyn ScriptHost> {
        &self.host
    }

    /// The asset root modules are loaded from.
    pub fn assets(&self) -> &AssetRoot {
        &self.assets
    }

    /// Evaluates a Lua chunk in the global environment.
    pub fn eval(&self, source: &str) -> Result<ScriptValue, LuaApiError> {
        Ok(self.host.eval(source)?)
    }

    /// Calls a Lua function by path (`"mod.stats"`, `"update"`, ...).
    pub fn call(
        &self,
        function: &str,
        args: &[ScriptValue],
    ) -> Result<ScriptValue, LuaApiError> {
        Ok(self.host.call(function, args)?)
    }

    // ---- modules from VFS ------------------------------------------------

    /// Loads module `module_name` from the VFS file at `virtual_path`
    /// (e.g. `"scripts/mod_x/gwe_main.lua"` relative to `gamedata/`).
    ///
    /// Source bytes are decoded with [`decode_text`] (UTF-8 or legacy
    /// CP1251-style single-byte). Compile/runtime errors are returned as
    /// [`LuaApiError::Script`] with the module name as chunk and the Lua
    /// traceback for runtime failures; nothing panics.
    ///
    /// While the module chunk runs, every screen committed with
    /// `gwe.ui.screen(...)` records `virtual_path` as its source script for
    /// [`LuaUi::reload_screen`].
    pub fn load_module_vfs(
        &self,
        module_name: &str,
        virtual_path: &str,
    ) -> Result<(), LuaApiError> {
        let source = transform_class_syntax(&self.read_vfs_source(virtual_path)?);
        self.ui.set_loading_script(Some(virtual_path.to_owned()));
        let result = self.host.load_module(module_name, &source);
        self.ui.set_loading_script(None);
        if let Err(error) = result {
            // A chunk that registered `gwe.net.on_rpc` handlers and then failed leaves no
            // handlers behind (the VM keeps `gwe.events` subscriptions from failed chunks).
            let token = self.detach_net_module(module_name);
            self.finish_net_reload(token, true);
            // Objects created by the failed chunk end their lifecycle too.
            crate::classes::drop_module(&self.host, module_name);
            return Err(error.into());
        }
        Ok(())
    }

    /// Re-reads `virtual_path` from the VFS and hot-reloads `module_name`.
    ///
    /// The old module stays active until the new one compiles, runs its chunk
    /// and its `on_load` hook; on any failure the previous version,
    /// its subscriptions and its global are kept (rollback in the adapter).
    /// UI screens rebuilt by the new chunk are rolled back as well (tree,
    /// names and Lua callbacks) when the module reload fails.
    pub fn reload_module_vfs(
        &self,
        module_name: &str,
        virtual_path: &str,
    ) -> Result<ReloadReport, LuaApiError> {
        let _zone = gwe_profiler::zone!("lua_api/reload");
        let source = transform_class_syntax(&self.read_vfs_source(virtual_path)?);
        let snapshot = self.ui.snapshot();
        self.ui.set_loading_script(Some(virtual_path.to_owned()));
        // Logic selectors / switch rules are module-owned: the new version
        // re-registers them while the old ones are still present, and the
        // reload cycle drops what the new version did not keep (or rolls back
        // the failed attempt).
        self.logic.begin_module_reload(module_name);
        self.dialogs.begin_module_reload(module_name);
        crate::classes::begin_module_reload(&self.host, module_name);
        if let Err(error) = self.save.begin_module_reload(module_name) {
            log::warn!(
                target: "gwe_lua",
                "gwe.save: starting reload hooks of `{module_name}` failed: {error}"
            );
        }
        let net_token = self.detach_net_module(module_name);
        let result = self.host.reload_module(module_name, &source);
        self.ui.set_loading_script(None);
        match result {
            Ok(report) => {
                let dropped = self.logic.finish_module_reload(module_name, true);
                self.clear_lua_selector_names(&dropped);
                let dropped_dialogs = self.dialogs.finish_module_reload(module_name, true);
                if let Err(error) = self.save.finish_module_reload(module_name, true) {
                    log::warn!(
                        target: "gwe_lua",
                        "gwe.save: committing reload hooks of `{module_name}` failed: {error}"
                    );
                }
                self.clear_lua_dialog_hooks(&dropped_dialogs);
                self.finish_net_reload(net_token, true);
                crate::classes::finish_module_reload(&self.host, module_name, true);
                Ok(report)
            }
            Err(error) => {
                self.ui.restore(snapshot);
                let dropped = self.logic.finish_module_reload(module_name, false);
                self.clear_lua_selector_names(&dropped);
                let dropped_dialogs = self.dialogs.finish_module_reload(module_name, false);
                if let Err(error) = self.save.finish_module_reload(module_name, false) {
                    log::warn!(
                        target: "gwe_lua",
                        "gwe.save: rolling back reload hooks of `{module_name}` failed: {error}"
                    );
                }
                self.clear_lua_dialog_hooks(&dropped_dialogs);
                self.finish_net_reload(net_token, false);
                crate::classes::finish_module_reload(&self.host, module_name, false);
                Err(error.into())
            }
        }
    }

    /// Unloads a module (runs `on_unload`, drops its subscriptions and global).
    ///
    /// The module's `gwe.ai` logic selectors and switch rules are dropped as
    /// well (see [`LogicShared::drop_module`]); other modules' registrations and
    /// host-registered ones stay untouched.
    pub fn unload_module(&self, module_name: &str) -> Result<(), LuaApiError> {
        self.host.unload_module(module_name)?;
        if let Err(error) = self.save.drop_module(module_name) {
            log::warn!(
                target: "gwe_lua",
                "gwe.save: dropping hooks of module `{module_name}` failed: {error}"
            );
        }
        crate::classes::drop_module(&self.host, module_name);
        let dropped = self.logic.drop_module(module_name);
        self.clear_lua_selector_names(&dropped);
        let dropped_dialogs = self.dialogs.drop_module(module_name);
        self.clear_lua_dialog_hooks(&dropped_dialogs);
        Ok(())
    }
    /// Clears dropped selectors from the Lua-side `gwe.ai._selectors` table.
    fn clear_lua_selector_names(&self, names: &[String]) {
        if names.is_empty() {
            return;
        }
        use std::fmt::Write;
        let mut source = String::new();
        for name in names {
            let escaped = name.replace('\\', "\\\\").replace('"', "\\\"");
            let _ = writeln!(
                source,
                "if gwe and gwe.ai and gwe.ai._selectors then gwe.ai._selectors[\"{escaped}\"] = nil end"
            );
        }
        let _ = self.host.eval(&source);
    }

    /// Clears dropped `gwe.dialogs` script hooks (`predicate:<name>` /
    /// `action:<name>`) from the Lua-side tables after a module unload or
    /// hot-reload.
    fn clear_lua_dialog_hooks(&self, names: &[String]) {
        if names.is_empty() {
            return;
        }
        use std::fmt::Write;
        let mut source = String::new();
        for tagged in names {
            let (kind, name) = match tagged.split_once(':') {
                Some(parts) => parts,
                None => ("predicate", tagged.as_str()),
            };
            let field = if kind == "action" {
                "_actions"
            } else {
                "_predicates"
            };
            let escaped = name.replace('\\', "\\\\").replace('"', "\\\"");
            let _ = writeln!(
                source,
                "if gwe and gwe.dialogs and gwe.dialogs.{field} then gwe.dialogs.{field}[\"{escaped}\"] = nil end"
            );
        }
        let _ = self.host.eval(&source);
    }


    /// Hot reload: detaches the RPC handlers of `module` into the Lua stash (`gwe.net`) and
    /// suspends the VM's module-scoped drop for it while the new chunk runs. Returns the token
    /// used by [`Self::finish_net_reload`] (0 when nothing was detached / the eval failed).
    fn detach_net_module(&self, module: &str) -> i64 {
        let escaped = module.replace('\\', "\\\\").replace('"', "\\\"");
        match self
            .host
            .eval(&format!("return gwe.net._detach_module(\"{escaped}\")"))
        {
            Ok(value) => value.as_i64().unwrap_or(0),
            Err(error) => {
                log::warn!(
                    target: "gwe_lua",
                    "gwe.net: detaching handlers of `{module}` failed: {error}"
                );
                0
            }
        }
    }

    /// Hot reload: commits (`commit == true`) or rolls back the detached RPC handlers of
    /// `gwe.net`.
    fn finish_net_reload(&self, token: i64, commit: bool) {
        if token <= 0 {
            return;
        }
        let source = if commit {
            format!("return gwe.net._finish_reload({token})")
        } else {
            format!("return gwe.net._restore_module({token})")
        };
        if let Err(error) = self.host.eval(&source) {
            log::warn!(
                target: "gwe_lua",
                "gwe.net: finishing reload token {token} (commit={commit}) failed: {error}"
            );
        }
    }
    /// Names of all loaded modules.
    pub fn module_names(&self) -> Result<Vec<String>, LuaApiError> {
        Ok(self.host.module_names()?)
    }

    fn read_vfs_source(&self, virtual_path: &str) -> Result<String, LuaApiError> {
        let bytes = self.assets.read(virtual_path)?;
        Ok(decode_text(&bytes))
    }

    // ---- events: world -> Lua --------------------------------------------

    /// Enqueues one typed event (non-blocking). See [`Self::emit_batch`].
    pub fn emit_event(&self, event: GweEvent) -> Result<(), LuaApiError> {
        self.emit_batch(std::iter::once(event)).map(|_| ())
    }

    /// Converts typed events into one [`gwe_script::EventBatch`] and enqueues
    /// it for the VM thread (non-blocking). Returns the number of events
    /// sent (0 = nothing enqueued).
    ///
    /// When [`LuaApiConfig::sync_world_view_from_events`] is enabled, positions
    /// from `EntityMoved`/`GoalReached` update the shared [`WorldView`] before
    /// the batch is handed over.
    pub fn emit_batch<I>(&self, events: I) -> Result<usize, LuaApiError>
    where
        I: IntoIterator<Item = GweEvent>,
    {
        let _zone = gwe_profiler::zone!("lua_api/emit_batch");
        let view = if self.sync_world_view_from_events {
            Some(self.world())
        } else {
            None
        };
        let (batch, count) = build_batch(events, view.as_deref());
        if count == 0 {
            return Ok(0);
        }
        self.host.emit(batch)?;
        Ok(count)
    }

    /// Dispatches one named gameplay event (`gwe.events.on(name, fn)`
    /// handlers) with a table payload built from `fields`. Runs on the host
    /// thread (the Lua `gwe.events._dispatch` prelude helper invokes the
    /// handlers synchronously, isolating failures with `pcall`). Returns the
    /// number of handlers invoked (`0` when nobody is subscribed).
    pub fn emit_named(
        &self,
        name: &str,
        fields: &[(&str, EventValue)],
    ) -> Result<usize, LuaApiError> {
        let payload = payload_table(fields);
        let value = self.host.call(
            "gwe.events._dispatch",
            &[ScriptValue::Str(name.to_owned()), payload],
        )?;
        Ok(value.as_i64().unwrap_or(0).max(0) as usize)
    }

    // ---- driving the VM --------------------------------------------------

    /// Delivers queued events on the VM thread within `budget` and returns the
    /// drain statistics. Blocks until the VM finished this bounded drain;
    /// failing handlers are reported in [`DrainStats::failed`] and never abort
    /// the drain.
    pub fn dispatch(&self, budget: DrainBudget) -> Result<DrainStats, LuaApiError> {
        let _zone = gwe_profiler::zone!("lua_api/dispatch");
        Ok(self.host.drain_events(budget)?)
    }

    /// Takes every command queued by Lua since the last collection.
    pub fn take_commands(&self) -> Vec<GweCommand> {
        let _zone = gwe_profiler::zone!("lua_api/commands");
        let mut queue = self
            .commands
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        std::mem::take(&mut *queue)
    }

    /// Convenience loop body for the host: sets the tick counter readable from
    /// Lua (`gwe.tick()`), drains pending events within `budget` and collects
    /// the commands Lua issued. Equivalent to [`Self::set_tick`] +
    /// [`Self::dispatch`] + [`Self::take_commands`].
    ///
    /// `sim_tick` is not emitted implicitly: the host includes
    /// [`GweEvent::SimTick`] in its own batch (or calls [`Self::emit_event`]).
    pub fn tick(&self, tick: u64, budget: DrainBudget) -> Result<TickReport, LuaApiError> {
        self.set_tick(tick);
        let drain = self.dispatch(budget)?;
        let commands = self.take_commands();
        Ok(TickReport {
            tick,
            drain,
            commands,
        })
    }

    // ---- tick context / world view / stats -------------------------------

    /// Sets the tick number returned by Lua `gwe.tick()` (lock-free).
    pub fn set_tick(&self, tick: u64) {
        self.tick.store(tick, Ordering::Relaxed);
    }

    /// Last tick number set by [`Self::set_tick`] / [`Self::tick`].
    pub fn current_tick(&self) -> u64 {
        self.tick.load(Ordering::Relaxed)
    }

    /// Seconds elapsed since [`LuaApi::open`] (host clock, matches `gwe.time()`).
    pub fn elapsed_seconds(&self) -> f64 {
        self.opened_at.elapsed().as_secs_f64()
    }

    /// The current world snapshot shared with Lua (`gwe.entity` /
    /// `gwe.entity_pos`). Mutate it to publish entity positions/names.
    pub fn world(&self) -> Arc<WorldView> {
        self.world
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    /// Replaces the shared world snapshot (the VM reads the new one on the
    /// next `gwe.entity` / `gwe.entity_pos` call).
    pub fn set_world_view(&self, view: Arc<WorldView>) {
        let mut slot = self
            .world
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        *slot = view;
    }

    /// Number of `gwe.command` calls dropped because the command queue was full.
    pub fn commands_dropped(&self) -> u64 {
        self.dropped_commands.load(Ordering::Relaxed)
    }

    /// Stops the VM thread and joins it. Dropping [`LuaApi`] does the same.
    pub fn shutdown(&self) -> Result<(), LuaApiError> {
        self.host.shutdown()?;
        Ok(())
    }
}

/// `appdata` directory of the game root when it exists: the default writable
/// area of the script loader (`$app_data_root$` of X-Ray).
fn default_write_root(assets: &AssetRoot) -> Option<PathBuf> {
    let root = assets.root_path();
    let game_root = if root
        .file_name()
        .map(|name| name.eq_ignore_ascii_case("gamedata"))
        .unwrap_or(false)
    {
        root.parent()?
    } else {
        root
    };
    let appdata = game_root.join("appdata");
    appdata.is_dir().then_some(appdata)
}

/// Wraps a closure as a contract-level [`NativeFn`].
fn native<F>(function: F) -> NativeFn
where
    F: Fn(&[ScriptValue]) -> ScriptResult<ScriptValue> + Send + Sync + 'static,
{
    Arc::new(function)
}

/// Human-readable form of a script argument for `gwe.log`.
fn format_arg(value: &ScriptValue) -> String {
    match value {
        ScriptValue::Nil => "nil".to_owned(),
        ScriptValue::Bool(flag) => flag.to_string(),
        ScriptValue::Int(number) => number.to_string(),
        ScriptValue::Number(number) => number.to_string(),
        ScriptValue::Str(text) => text.clone(),
        ScriptValue::Object(object) => object.to_display(),
        ScriptValue::Table(_) => "<table>".to_owned(),
    }
}

/// Reads a numeric entity id argument for `gwe._entity_info`.
fn entity_id_value(value: Option<&ScriptValue>) -> Option<u64> {
    match value {
        Some(ScriptValue::Int(id)) if *id >= 0 => Some(*id as u64),
        Some(ScriptValue::Number(n)) if n.is_finite() && *n >= 0.0 && n.fract() == 0.0 => {
            Some(*n as u64)
        }
        _ => None,
    }
}

fn register_natives(
    host: &Arc<dyn ScriptHost>,
    opened_at: Instant,
    tick: Arc<AtomicU64>,
    world: Arc<RwLock<Arc<WorldView>>>,
    commands: Arc<Mutex<Vec<GweCommand>>>,
    dropped_commands: Arc<AtomicU64>,
    max_pending_commands: usize,
    ui: &Arc<UiInner>,
    strings: Arc<StringTable>,
    loc_missing: Arc<Mutex<HashSet<String>>>,
    level_name: Arc<RwLock<String>>,
) -> Result<(), LuaApiError> {
    natives::register(host, ui)?;
    // gwe.log(...) -> log::info!
    host.register_fn(
        "gwe.log",
        native(|args| {
            let message = args
                .iter()
                .map(format_arg)
                .collect::<Vec<_>>()
                .join(" ");
            log::info!(target: "gwe_lua", "{message}");
            Ok(ScriptValue::Nil)
        }),
    )?;

    // gwe._level_name() -> level name set by the host (gwe.level.name()).
    let level_reader = level_name.clone();
    host.register_fn(
        "gwe._level_name",
        native(move |_args| {
            Ok(ScriptValue::Str(
                level_reader
                    .read()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .clone(),
            ))
        }),
    )?;

    // gwe.time() -> seconds since the API was opened.
    host.register_fn(
        "gwe.time",
        native(move |_args| Ok(ScriptValue::Number(opened_at.elapsed().as_secs_f64()))),
    )?;

    // gwe.tick() -> tick number set from Rust via LuaApi::set_tick.
    let tick_reader = tick.clone();
    host.register_fn(
        "gwe.tick",
        native(move |_args| {
            Ok(ScriptValue::Int(
                tick_reader.load(Ordering::Relaxed) as i64
            ))
        }),
    )?;

    // gwe.command(name, ...args) -> queue a GweCommand.
    host.register_fn(
        "gwe.command",
        native(move |args| {
            let command = parse_command(args)?;
            let mut queue = commands
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if queue.len() >= max_pending_commands {
                dropped_commands.fetch_add(1, Ordering::Relaxed);
                return Ok(ScriptValue::Bool(false));
            }
            queue.push(command);
            Ok(ScriptValue::Bool(true))
        }),
    )?;

    // gwe._entity_info(id) -> { name, x, y, z } | nil (used by the prelude).
    host.register_fn(
        "gwe._entity_info",
        native(move |args| {
            let id = entity_id_value(args.first())
                .ok_or_else(|| gwe_script::ScriptError::native("gwe.entity: expected a numeric entity id"))?;
            let view = world
                .read()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .clone();
            Ok(match view.info(id) {
                Some(info) => ScriptValue::Table(vec![
                    (ScriptValue::Str("name".into()), ScriptValue::Str(info.name)),
                    (
                        ScriptValue::Str("x".into()),
                        ScriptValue::Number(f64::from(info.position.x)),
                    ),
                    (
                        ScriptValue::Str("y".into()),
                        ScriptValue::Number(f64::from(info.position.y)),
                    ),
                    (
                        ScriptValue::Str("z".into()),
                        ScriptValue::Number(f64::from(info.position.z)),
                    ),
                ]),
                None => ScriptValue::Nil,
            })
        }),
    )?;

    // gwe.loc(id[, fallback]) -> localized string from the X-Ray string table.
    // Unknown ids return `fallback` when given, otherwise the id itself (the
    // X-Ray `translate` rule); misses are logged once per id.
    let loc_strings = strings.clone();
    let loc_missing_ids = loc_missing.clone();
    host.register_fn(
        "gwe.loc",
        native(move |args| {
            let Some(ScriptValue::Str(id)) = args.first() else {
                return Err(gwe_script::ScriptError::native(
                    "gwe.loc: expected a string id",
                ));
            };
            if let Some(value) = loc_strings.resolve(id) {
                return Ok(ScriptValue::Str(value.to_owned()));
            }
            {
                let mut missing = loc_missing_ids
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                if missing.len() < 4096 && missing.insert(id.clone()) {
                    log::warn!(
                        target: "gwe_lua",
                        "gwe.loc: unknown string id `{id}` (lang '{}')",
                        loc_strings.language
                    );
                }
            }
            if let Some(fallback) = args.get(1) {
                return Ok(fallback.clone());
            }
            Ok(ScriptValue::Str(id.clone()))
        }),
    )?;

    // gwe.loc_lang() -> language of the loaded string table.
    let lang_strings = strings.clone();
    host.register_fn(
        "gwe.loc_lang",
        native(move |_args| Ok(ScriptValue::Str(lang_strings.language.clone()))),
    )?;

    // gwe.loc_has(id) -> whether the string table has an entry for `id`.
    let has_strings = strings.clone();
    host.register_fn(
        "gwe.loc_has",
        native(move |args| {
            let Some(ScriptValue::Str(id)) = args.first() else {
                return Ok(ScriptValue::Bool(false));
            };
            Ok(ScriptValue::Bool(has_strings.resolve(id).is_some()))
        }),
    )?;
    Ok(())
}
