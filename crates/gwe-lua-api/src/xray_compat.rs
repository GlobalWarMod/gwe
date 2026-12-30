//! X-Ray compatibility shim (plan 49, W0/W1).
//!
//! Installs the engine-side globals the real GlobalWar scripts expect
//! (`_g.script`, `utils.script`, `db.script`, `class_registrator.script`) on
//! top of the `gwe.*` API:
//!
//! | X-Ray global | Shim |
//! |---|---|
//! | `log`, `log1`, `error_log`, `flush`, `prefetch`, `print_stack` | `gwe.log` / no-ops |
//! | `command_line()`, `get_path_separator()`, `get_platform()`, `editor()` | config / constants |
//! | `time_global()`, `time_global_async()` | monotonic milliseconds from the first VM of the process (`__gwe_xray_time_ms`), not `gwe.time()` and not game time |
//! | `game.translate_string(id)` | `gwe.loc(id)` |
//! | `game.time()`, `game.CTime()`, `game.get_game_time()` | `0` and a zeroed `CTime` stub (no game clock in the Lua API yet) |
//! | `get_console():execute(cmd)` | `gwe.cvars.set` for `name value`, otherwise logged |
//! | `class "name"(base)` | `gwe.classes` classes + the X-Ray `this[name]` placement, callable as a constructor |
//! | `axr_main.*` (`callback_set` / `callback_unset` / `make_callback` / `is_declared`) | Lua callback registry used by `_g.script`'s `RegisterScriptCallback` / `SendScriptCallback` |
//! | `db` | facade (plan 50 §3.5, hybrid C+D): `db.storage` real Lua map with proxy records + Rust mirror (`gwe.script.*`), `db.actor` proxy table over `gwe.actor` / `gwe.inventory` / `gwe.dialogs`, `_gw_internal.npc_storage` bridge; see `docs/scripting.md` and [`crate::db_compat`] |
//! | `level.*` | `level.name()`, `get_time_hours/minutes/days` are real (`gwe.level.*`; the game clock is 0 until `gwe.time` exists, W2); every other field is `nil`, so GW guard patterns (`if level.get_target_obj then`) stay false |
//! | `sound_object` | callable stub class (`s2d`/`s3d`/`looped` flags, no-op playback methods) |
//! | `getFS()`, `FS`, `lfs`, `bit_or`/`bit_and`/... | X-Ray VFS facade over the asset root + `appdata` overlay: `update_path`, `exist`, `physical_path`, `file_copy`, `file_delete`, `file_list_open(_ex)`; `lfs` mini-VFS (`dir`/`attributes`/`currentdir`/`mkdir`/`touch`/`remove`/`rmdir`); see [`crate::xray_vfs`] and [`crate::xray_fs_lua`] |
//! | `system_ini()`, `ini_file`, `game_ini()`, `openxray_ini()`, `create_ini_file`, `reload_system_ini()`, `reload_faction_editor_config()` | real LTX access over `gwe-assets` (`LtxEditor`): reads with `#include`/`[section]:base`, line-preserving writes through the `LtxSaveMode` targets (`gamedata/configs` by default, as GW, or the `appdata` overlay / both); see [`crate::xray_ini`] |
//! | `alife()`, `device()`, `get_hud()` | explicit stubs: known methods answer `nil`/`false`, unknown fields stay `nil` (see `docs/scripting.md`, limitations) |
//! | `utils.*` when the script file is missing | stub table through `__gwe_xray_stub_global`; `db` falls back to `__gwe_xray_make_db` (same surface as `db.script`) |
//!
//! The shim also provides `package.preload` entries for `lua_extensions` and
//! `marshal` (the GW `gamedata` has no such files; `_g.script:322-324` requires
//! them at load time): both resolve to `nil`, so `USE_MARSHAL` is false, the GW
//! marshal save path stays off and `gwe.save` is the serialization path. `lfs`
//! is the VFS-backed mini library of `xray_fs_lua.rs` (`require("lfs")` and the
//! global `lfs`). `clsid` is a nil-yielding table when the engine does not
//! provide one.

use std::path::Path;
use std::sync::Arc;

use gwe_assets::{AssetRoot, LtxSaveMode};
use gwe_script::ScriptHost;

use crate::db_compat;
use crate::error::LuaApiError;
use crate::script_store::ScriptStoreRef;
use crate::xray_fs_lua;
use crate::xray_ini;
use crate::xray_ini_lua;
use crate::xray_vfs::XrayVfs;

/// X-Ray compatibility options of [`crate::LuaApiConfig`] (plan 49, W0/W1).
///
/// Default: everything off (a plain GWE session: no shim globals, no `_g.script`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct XrayCompat {
    /// Install the `gwe`-backed shim (`printf`-support globals, `axr_main`
    /// callback registry, `db.actor` proxy, `level.*` / `alife()` / `game.*`
    /// stubs, `class "name"` placement, `package.preload` stubs).
    pub shim: bool,
    /// Script loaded into the Lua globals right after `LuaApi::open`
    /// (`"_g"` → `gamedata/scripts/_g.script`, as `CScriptEngine::init` does).
    pub global_script: Option<String>,
    /// X-Ray script namespaces loaded eagerly at open (`["utils", "db"]`).
    pub preload: Vec<String>,
    /// Value returned by `db.actor:id()` and `__gwe_xray_config.actor_id`.
    pub actor_id: u32,
    /// String returned by `command_line()` (`_g.script` reads `-logs`, `-dbg`,
    /// `-dbgdev`, `-fatal`, `-npc_update_profile`, ... from it).
    pub command_line: String,
    /// Where `ini_file` / `getFS` writes of config paths (`configs/...`,
    /// `system.ltx`) go (plan 50 §10 п.6-7): [`LtxSaveMode::GamedataConfigs`]
    /// (default — `gamedata/configs` next to the game configs, as GW),
    /// [`LtxSaveMode::AppData`] (the `appdata` overlay only) or
    /// [`LtxSaveMode::Both`]. Reads always check the overlay first, then the
    /// game tree. `appdata/...` paths always write the overlay.
    pub ini_save_mode: LtxSaveMode,
}

impl Default for XrayCompat {
    fn default() -> Self {
        Self {
            shim: false,
            global_script: None,
            preload: Vec::new(),
            actor_id: 0,
            command_line: String::new(),
            ini_save_mode: LtxSaveMode::GamedataConfigs,
        }
    }
}

impl XrayCompat {
    /// The W0 compatibility profile: shim on, `_g.script` loaded as the global
    /// namespace script, nothing preloaded, actor id `0`, empty command line,
    /// config writes to `gamedata/configs` as GW.
    pub fn enabled() -> Self {
        Self {
            shim: true,
            global_script: Some("_g".to_owned()),
            ..Self::default()
        }
    }

    /// Sets where `ini_file` / `getFS` writes of config paths go
    /// ([`LtxSaveMode`]).
    pub fn with_ini_save_mode(mut self, mode: LtxSaveMode) -> Self {
        self.ini_save_mode = mode;
        self
    }

    /// Sets the value returned by `command_line()` (e.g. `"-logs"`).
    pub fn with_command_line(mut self, command_line: impl Into<String>) -> Self {
        self.command_line = command_line.into();
        self
    }

    /// Sets `db.actor:id()`.
    pub fn with_actor_id(mut self, actor_id: u32) -> Self {
        self.actor_id = actor_id;
        self
    }

    /// Adds X-Ray namespaces to load eagerly at open.
    pub fn with_preload<I, S>(mut self, names: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.preload = names.into_iter().map(Into::into).collect();
        self
    }

    /// Replaces the global-namespace script (`None` = none).
    pub fn with_global_script(mut self, name: Option<&str>) -> Self {
        self.global_script = name.map(str::to_owned);
        self
    }
}

/// Evaluates the shim prelude (and its configuration) in the VM and installs
/// the `getFS()` / `lfs` / `ini_file` natives.
///
/// `assets`, `write_root` and `game_root` are the opened game root of the VM:
/// reads come from `assets` (plus the `appdata` overlay), writes go through
/// `write_root` / `game_root` following `compat.ini_save_mode`.
/// `script_store` is the host script store behind `gwe.script.*` / the
/// `db.storage` mirror ([`crate::script_store::ScriptStoreHost`]); `None`
/// keeps the Lua records pure Lua (no mirror).
pub(crate) fn install(
    host: &Arc<dyn ScriptHost>,
    compat: &XrayCompat,
    script_store: Option<&ScriptStoreRef>,
    assets: &AssetRoot,
    write_root: Option<&Path>,
    game_root: &Path,
) -> Result<(), LuaApiError> {
    if !compat.shim {
        return Ok(());
    }
    let command_line = compat
        .command_line
        .replace('\\', "\\\\")
        .replace('"', "\\\"");
    let config = format!(
        "__gwe_xray_config = {{ actor_id = {}, command_line = \"{command_line}\" }}",
        compat.actor_id
    );
    db_compat::register_natives(host, script_store)?;
    // X-Ray file system: `getFS()`, `FS`, `lfs` and the ini store share one
    // path model (asset root + appdata overlay + save mode).
    let vfs = XrayVfs::new(
        assets.clone(),
        write_root.map(Path::to_path_buf),
        game_root.to_path_buf(),
        compat.ini_save_mode,
    );
    xray_fs_lua::register_natives(host, &vfs)?;
    xray_ini::register_natives(host, &vfs)?;
    host.eval(&config)?;
    // Monotonic milliseconds from the first VM of the process: `time_global()`
    // of the shim. Deliberately independent from `gwe.time()` (seconds since
    // `LuaApi::open`), so a reopened VM keeps a monotonic X-Ray clock.
    let started = *process_start();
    host.register_fn(
        "__gwe_xray_time_ms",
        Arc::new(move |_args| {
            Ok(gwe_script::ScriptValue::Int(
                started.elapsed().as_millis() as i64
            ))
        }),
    )?;
    host.register_fn(
        "__gwe_xray_time_us",
        Arc::new(move |_args| {
            Ok(gwe_script::ScriptValue::Int(started.elapsed().as_micros() as i64))
        }),
    )?;
    host.eval(SHIM_PRELUDE)?;
    host.eval(xray_fs_lua::FS_PRELUDE)?;
    host.eval(xray_ini_lua::INI_PRELUDE)?;
    host.eval(&db_compat::prelude())?;
    host.eval(include_str!("campaign_enums.lua"))?;
    host.eval(include_str!("campaign_values.lua"))?;
    host.eval(include_str!("campaign_data.lua"))?;
    host.eval(include_str!("campaign_ui.lua"))?;
    Ok(())
}

/// Start of the monotonic clock shared by every `time_global()` of the process.
fn process_start() -> &'static std::time::Instant {
    static START: std::sync::OnceLock<std::time::Instant> = std::sync::OnceLock::new();
    START.get_or_init(std::time::Instant::now)
}

/// Lua source of the shim (see the module documentation for the surface).
pub(crate) const SHIM_PRELUDE: &str = r##"
-- X-Ray compatibility shim (plan 49, W0/W1). Runs after every `gwe.*` prelude.
local config = __gwe_xray_config or {}
local gwe_class = class
local warned = {}

-- Sentinel returned by `package.preload` loaders of optional modules: our
-- `require` turns it into `nil` instead of raising "module not found".
__gwe_optional_module = {}

local function log_line(text)
  if gwe and gwe.log then
    gwe.log(text)
  end
end

local function warn_once(tag, text)
  if warned[tag] then
    return
  end
  warned[tag] = true
  log_line("WARNING: " .. text)
end


-- Engine exports -----------------------------------------------------------
function log(msg) log_line(tostring(msg)) end
function log1(msg) log_line(tostring(msg)) end
function error_log(msg) log_line("ERROR: " .. tostring(msg)) end
function lua_error(msg) error(tostring(msg), 0) end
function flush() end
function flush1() end
function print_stack() end
function prefetch(name) end
function verify_if_thread_is_running() end
function editor() return false end
function callstack() return "" end
function command_line() return config.command_line or "" end
function get_platform()
  if jit and jit.os == "Windows" then return "windows" end
  return "linux"
end
function get_path_separator()
  if jit and jit.os == "Windows" then return "\\" end
  return "/"
end
function time_global() return __gwe_xray_time_ms() end
function time_global_async() return time_global() end

function device()
  return { time_global = time_global, precalc_time = function() return 0 end }
end

-- game.* -------------------------------------------------------------------
game = game or {}
function game.translate_string(id) return gwe.loc(tostring(id)) end
-- Game time is NOT wall time: GWE has no game clock in the Lua API yet (W2),
-- so the stub stands still at 0 instead of mixing in `time_global()`.
function game.time() return 0 end
local ctime_methods = {
  get = function() return 0, 0, 0, 0, 0, 0, 0 end,
  set = function() end,
  diff = function() return 0 end,
  add = function() end,
  sub = function() end,
}
function game.CTime() return setmetatable({}, { __index = ctime_methods }) end
function game.get_game_time() return game.CTime() end

-- get_console() ------------------------------------------------------------
local console = {}
function console:get_string(name)
  if not gwe.cvars or not gwe.cvars.get then return nil end
  local value = gwe.cvars.get(name)
  return value
end
function console:get_bool(name)
  local value = self:get_string(name)
  if value == nil then return nil end
  value = tostring(value):lower()
  return value == "true" or value == "1" or value == "on"
end
function console:execute(command)
  if type(command) ~= "string" then
    return
  end
  local name, value = string.match(command, "^%s*([%w_]+)%s+(.+)$")
  if name and gwe.cvars and gwe.cvars.set then
    gwe.cvars.set(name, value)
    return
  end
  log_line("console: " .. command)
end
function get_console() return console end

-- class "name"(base) -------------------------------------------------------
function class(a, b)
  if type(a) ~= "string" then
    return gwe_class(a)
  end
  local cls = gwe_class(a, b)
  local ns = __gwe_ns_current
  if type(ns) == "table" and ns ~= _G and rawget(ns, a) == nil then
    -- X-Ray: the class lives in the namespace table (`this.actor_proxy`), the
    -- global `<name>` stays the namespace table (`_G.actor_proxy = this`).
    rawset(ns, a, cls)
    rawset(_G, a, ns)
  end
  local mt = getmetatable(cls)
  if type(mt) == "table" and mt.__call == nil then
    mt.__call = function(c, ...)
      local classes = gwe and gwe.classes
      local obj = classes and classes._new and classes._new(c) or nil
      if obj == nil then
        obj = setmetatable({}, { __index = c })
      end
      local init = c.__init
      if type(init) == "function" then
        init(obj, ...)
      end
      return obj
    end
  end
  return cls
end

-- `db.actor` and the `db` facade live in `db_compat::DB_PRELUDE`.

if rawget(_G, "GetARGB") == nil then
  local function byte(x) return math.floor(x) % 256 end
  function GetARGB(a, r, g, b)
    return ((byte(a) * 256 + byte(r)) * 256 + byte(g)) * 256 + byte(b)
  end
end

-- Callback registry (`axr_main` stub used by `_g.script`) ------------------
local callbacks = {}
local bind_callback = gwe._bind
function gwe._xray_callbacks(next_set)
  local old = callbacks
  if next_set then callbacks = next_set end
  return old
end
local declared = {}
for _, name in ipairs({
  "actor_on_first_update", "actor_on_update", "actor_on_update_fast", "actor_on_update_slow",
  "actor_on_net_destroy", "actor_on_before_hit", "actor_on_hit_callback", "actor_on_before_death",
  "actor_on_item_use", "actor_on_item_take", "actor_on_item_drop", "actor_on_weapon_reload",
  "actor_on_weapon_jammed", "actor_on_weapon_zoom_in", "actor_on_weapon_zoom_out",
  "npc_on_update", "npc_on_net_spawn", "npc_on_hit_callback", "npc_on_death_callback",
  "monster_on_death_callback", "squad_on_update", "squad_on_npc_death",
  "smart_terrain_on_update", "on_game_load", "on_game_save", "on_level_changing",
  "on_key_press", "on_key_release", "on_key_hold", "opt_menu_on_accepted",
  "save_state", "load_state", "on_save_objects_skipped", "sim_initialized", "sim_on_activate",
  "on_actor_critical_power", "on_actor_bleeding", "on_actor_radiation", "on_actor_weapon_jammed",
}) do
  declared[name] = true
end

-- Listener resolution (plan 54 X3): the GW callback contract accepts a
-- function, an object with a method named after the event (called with
-- `self`, e.g. `dynamic_news_manager` subscribes `self`) and an object with
-- `Call`. Priority when several match: function > event method > `Call`.
local function invoker(name, target)
  if type(target) == "function" then
    return target
  end
  if type(target) == "table" or type(target) == "userdata" then
    local method = target[name]
    if type(method) == "function" then
      return function(...) return method(target, ...) end
    end
    local call = target.Call
    if type(call) == "function" then
      return function(...) return call(target, ...) end
    end
  end
  return nil
end

-- Listener errors: counted per event and isolated (`pcall`), so one failing
-- subscriber never stops the others. Repeated failure logs are rate limited:
-- gameplay events by the simulation tick (`gwe.tick()` when the host advances
-- it), UI events by the monotonic clock (`time_global()`).
local callback_errors = {}
local error_logged = {}
local UI_EVENTS = {
  on_key_press = true,
  on_key_release = true,
  on_key_hold = true,
  opt_menu_on_accepted = true,
}
local ERROR_LOG_MS = 1000
local ERROR_LOG_TICKS = 60

local function error_clock(name)
  if UI_EVENTS[name] then
    return time_global(), ERROR_LOG_MS
  end
  local tick = nil
  if gwe and type(gwe.tick) == "function" then
    local ok, value = pcall(gwe.tick)
    if ok and type(value) == "number" then tick = value end
  end
  if tick ~= nil and tick > 0 then
    return tick, ERROR_LOG_TICKS
  end
  return time_global(), ERROR_LOG_MS
end

local function record_callback_error(name, err)
  local count = (callback_errors[name] or 0) + 1
  callback_errors[name] = count
  local clock, interval = error_clock(name)
  local last = error_logged[name]
  if last == nil or clock < last or (clock - last) >= interval then
    error_logged[name] = clock
    log_line("! Script callback [" .. tostring(name) .. "] failed: " .. tostring(err) ..
      " (" .. count .. " errors)")
  end
end

local axr_main = {}
axr_main.config = nil
function axr_main.callback_set(name, target, throttle_ms)
  local fn = invoker(name, target)
  if fn == nil then
    warn_once("axr_main.callback_set:" .. tostring(name),
      "RegisterScriptCallback('" .. tostring(name) .. "'): unsupported handler type " ..
      type(target) .. " (W0 shim ignores it)")
    return false
  end
  local list = callbacks[name]
  if list == nil then
    list = {}
    callbacks[name] = list
  end
  for i = 1, #list do
    if list[i].target == target or list[i].fn == fn then
      list[i].throttle = throttle_ms
      return true
    end
  end
  list[#list + 1] = { fn = bind_callback(fn), target = target, throttle = throttle_ms, last = nil }
  return true
end
function axr_main.callback_unset(name, target)
  local list = callbacks[name]
  if list == nil then
    return false
  end
  for i = #list, 1, -1 do
    if list[i].target == target then
      -- Marked so an in-flight dispatch (`make_callback` snapshot) skips it.
      list[i].removed = true
      table.remove(list, i)
    end
  end
  if #list == 0 then
    callbacks[name] = nil
  end
  return true
end
function axr_main.is_declared(name) return declared[name] == true end
function axr_main.event_source(name) return "engine" end
function axr_main.callback_exists(name) return callbacks[name] ~= nil and #callbacks[name] > 0 end
function axr_main.callback_count(name)
  local list = callbacks[name]
  return list and #list or 0
end
function axr_main.callback_errors(name)
  if name == nil then
    local total = 0
    for _, count in pairs(callback_errors) do total = total + count end
    return total
  end
  return callback_errors[name] or 0
end
local function dispatch_callbacks(strict_save, name, ...)
  local list = callbacks[name]
  if list == nil or #list == 0 then
    return 0
  end
  -- Strict snapshots must serialize all listeners without native clock access.
  local now
  local snapshot = {}
  for i = 1, #list do
    snapshot[i] = list[i]
  end
  local delivered = 0
  for i = 1, #snapshot do
    local entry = snapshot[i]
    -- A listener unregistered during this dispatch is skipped; a listener
    -- that threw does not abort the loop (plan 54 X3).
    if not entry.removed then
      local run = true
      if entry.throttle ~= nil and entry.throttle > 0 and not strict_save then
        now = now or time_global()
        if entry.last ~= nil and (now - entry.last) < entry.throttle then
          run = false
        end
      end
      if run then
        if not strict_save then entry.last = now end
        local ok, err = pcall(entry.fn, ...)
        if ok then
          delivered = delivered + 1
        else
          record_callback_error(name, err)
        end
      end
    end
  end
  return delivered
end
function axr_main.make_callback(name, ...)
  return dispatch_callbacks(false, name, ...)
end
_G.axr_main = axr_main

-- The original axr_main replaces the global table when explicitly loaded.
-- Capture the existing dispatch functions to avoid recursion and keep listeners
-- registered before that transition in the same VM-local registry.
if rawget(_G, "event_bus") == nil then
  local schemas, adapters = {}, {}
  local bus = {
    subscribe = axr_main.callback_set,
    unsubscribe = axr_main.callback_unset,
    has_subscribers = axr_main.callback_exists,
    callback_errors = axr_main.callback_errors,
    callback_count = axr_main.callback_count,
    emit = axr_main.make_callback,
    _snapshot = function(state) return dispatch_callbacks(true, "save_state", state) end,
  }
  function bus.declare(name, schema)
    if type(name) ~= "string" or name == "" or type(schema) ~= "string" then return false end
    if schemas[name] ~= nil then return schemas[name] == schema end
    schemas[name], declared[name] = schema, true
    return true
  end
  function bus.schema(name) return schemas[name] end
  function bus.list()
    local rows = {}
    for name, schema in pairs(schemas) do
      rows[#rows + 1] = { name = name, schema = schema, builtin = false }
    end
    table.sort(rows, function(a, b) return a.name < b.name end)
    return rows
  end
  local internal = rawget(_G, "_gw_internal") or {}
  -- Declaring a Lua event does not imply a native producer in GWE.
  function internal.event_bus_is_engine_source(_) return false end
  function internal.event_bus_set_lua_adapter(name, fn)
    if type(name) ~= "string" or type(fn) ~= "function" then return false end
    adapters[name] = fn
    return true
  end
  -- Only native-origin calls use the adapters. Lua emit already carries
  -- binder objects and must preserve argument count, including trailing nils.
  function internal.event_bus_dispatch_native(name, ...)
    local adapt = adapters[name]
    if adapt then return bus.emit(name, adapt(...)) end
    return bus.emit(name, ...)
  end
  rawset(_G, "_gw_internal", internal)
  rawset(_G, "event_bus", bus)
end

-- `clsid` engine enum table: GW scripts compare `obj:clsid() == clsid.script_stalker`.
-- The engine does not provide one in GWE yet, so unknown names stay `nil`
-- (comparisons are false, no "index nil" error). A real `clsid` table from the
-- host or a script is left untouched.
if rawget(_G, "clsid") == nil then
  rawset(_G, "clsid", setmetatable({}, { __index = function() return nil end }))
end

-- Stub tables --------------------------------------------------------------
local utils_stub = {}
local function format_message(msg, ...)
  if select("#", ...) == 0 then
    return tostring(msg)
  end
  if type(strformat) == "function" then
    return strformat(tostring(msg), ...)
  end
  return tostring(msg) .. " " .. table.concat({ ... }, " ")
end
function utils_stub.debug(msg, ...)
  if DEV_DEBUG or DEV_DEBUG_DEV then
    log_line("DEBUG: " .. format_message(msg, ...))
  end
end
function utils_stub.debug_stack(msg, ...) utils_stub.debug(msg, ...) end
function utils_stub.warn(msg, ...) log_line("WARNING! " .. format_message(msg, ...)) end
function utils_stub.error(msg, ...) log_line("ERROR! " .. format_message(msg, ...)) end
function utils_stub.addon_quiet_call() return nil end
function utils_stub.addon_protected_call() return nil end
function utils_stub.clamp(value, minimum, maximum)
  if value < minimum then return minimum end
  if value > maximum then return maximum end
  return value
end

-- Stubs are plain tables with an explicit whitelist of methods: unknown fields
-- stay `nil`, so the GW guard patterns (`if level.get_target_obj then`,
-- `if level.evolution_end then`) stay false and fall back to their defaults.
local level_stub = {}
function level_stub.name() return gwe.level.name() end
-- The game clock does not exist in the Lua API yet (W2: `gwe.time`): the
-- `level.get_time_*` queries answer the `gwe.level` defaults (0), so GW
-- guards like `if level.get_time_hours() >= 2` stay valid Lua.
function level_stub.get_time_hours() return gwe.level.get_time_hours() end
function level_stub.get_time_minutes() return gwe.level.get_time_minutes() end
function level_stub.get_time_days() return gwe.level.get_time_days() end


-- `sound_object` is a luabind class in X-Ray: a callable factory with the
-- `s2d` / `s3d` / `looped` flags and a sound instance with the play/stop API.
-- GWE has no Lua audio binding yet (W2: `gwe.audio.*`), so playback is a no-op.
local sound_methods = {}
function sound_methods:play() return false end
function sound_methods:play_at_pos() return false end
function sound_methods:play_no_feedback() return false end
function sound_methods:stop() end
function sound_methods:playing() return false end
function sound_methods:length() return 0 end
function sound_methods:volume() return 0 end
function sound_methods:set_volume() end
function sound_methods:set_position() end
function sound_methods:set_frequency() end
function sound_methods:set_looped() end
function sound_methods:set_volume_db() end
function sound_methods:attach_tail() end
function sound_methods:get_distance() return 0 end
sound_object = setmetatable({
  s2d = 0,
  s3d = 1,
  looped = 2,
  _stub = true,
}, {
  __call = function(_, path)
    return setmetatable({ path = tostring(path or "") }, { __index = sound_methods })
  end,
})


-- `alife()` is an engine export in X-Ray; the ALife object/registry bindings are
-- a W2 item. Only actor info portions have an authoritative backing store.
local alife_stub = {}
function alife_stub:has_info(id, name)
  return id == 0 and db ~= nil and db.actor ~= nil and db.actor:has_info(name) or false
end
function alife_stub:object() return nil end
function alife_stub:actor() return nil end
function alife_stub:release() end
function alife_stub:create() return nil end
function alife_stub:level_name() return nil end
function alife_stub:level_id() return nil end
function alife_stub:objects() return nil end
function alife() return alife_stub end
function get_hud() return nil end
function game_graph() return nil end
function patrol() return nil end
function get_story_object() return nil end
function get_story_object_id() return nil end

-- Missing-script stubs (called by the loader when no .script exists) ------
function __gwe_xray_stub_global(name)
  if name == "utils" then return utils_stub end
  if name == "db" then return __gwe_xray_make_db() end
  if name == "level" then return level_stub end
  return nil
end

-- Namespace hook: runs after a `gamedata/scripts/<name>.script` was loaded --
function __gwe_xray_on_namespace(name, table)
  if name == "db" then
    return __gwe_xray_db_on_namespace(table)
  end
end

-- Optional modules `_g.script` requires at load time (`lua_extensions`,
-- `marshal`): the GW gamedata has no such files, `marshal` stays nil so
-- `USE_MARSHAL` is false (serialization is `gwe.save`'s job).
if type(package) == "table" and type(package.preload) == "table" then
  package.preload["lua_extensions"] = function() return __gwe_optional_module end
  package.preload["marshal"] = function() return __gwe_optional_module end
end

-- The loader's `require` only maps the optional sentinel when it was defined
-- before the loader prelude; the shim defines it later, so the optional
-- modules are answered `nil` here directly: `_g.script` sets
-- `marshal = require "marshal"` → `USE_MARSHAL = false` (the GW `.scoc` save
-- path stays off; serialization is `gwe.save`'s job).
if type(require) == "function" then
  local base_require = require
  require = function(name)
    if name == "marshal" or name == "lua_extensions" then
      return nil
    end
    return base_require(name)
  end
end
"##;