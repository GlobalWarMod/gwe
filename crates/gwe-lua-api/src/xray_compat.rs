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
//! | `db.actor` | proxy over `gwe.actor` / `gwe.dialogs` (`id()`, `money()`, `has_info()`, ...); `db.add_actor(obj)` replaces it like in GW |
//! | `level.*` | `level.name()` is real (`gwe.level.name()`); every other field is `nil`, so GW guard patterns (`if level.get_target_obj then`) stay false |
//! | `sound_object` | callable stub class (`s2d`/`s3d`/`looped` flags, no-op playback methods) |
//! | `alife()`, `getFS()`, `system_ini()`, `ini_file`, `device()`, `get_hud()` | explicit stubs: known methods answer `nil`/`false`, unknown fields stay `nil` (see `docs/scripting.md`, limitations) |
//! | `utils.*`, `db` when the script file is missing | stub tables through `__gwe_xray_stub_global` |
//!
//! The shim also provides `package.preload` entries for `lua_extensions` and
//! `marshal` (the GW `gamedata` has no such files; `_g.script:322-324` requires
//! them at load time): both resolve to `nil`, so `USE_MARSHAL` is false, the GW
//! marshal save path stays off and `gwe.save` is the serialization path. `lfs`
//! is a minimal stub (`dir` iterates nothing, `attributes` returns `nil`).

use std::sync::Arc;

use gwe_script::ScriptHost;

use crate::error::LuaApiError;

/// X-Ray compatibility options of [`crate::LuaApiConfig`] (plan 49, W0/W1).
///
/// Default: everything off (a plain GWE session: no shim globals, no `_g.script`).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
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
}

impl XrayCompat {
    /// The W0 compatibility profile: shim on, `_g.script` loaded as the global
    /// namespace script, nothing preloaded, actor id `0`, empty command line.
    pub fn enabled() -> Self {
        Self {
            shim: true,
            global_script: Some("_g".to_owned()),
            preload: Vec::new(),
            actor_id: 0,
            command_line: String::new(),
        }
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

/// Evaluates the shim prelude (and its configuration) in the VM.
pub(crate) fn install(host: &Arc<dyn ScriptHost>, compat: &XrayCompat) -> Result<(), LuaApiError> {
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
    host.eval(SHIM_PRELUDE)?;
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

-- db.actor proxy -----------------------------------------------------------
local actor = {}
function actor:id() return config.actor_id or 0 end
function actor:name() return "actor" end
function actor:alive() return true end
function actor:position() return gwe.vector(0, 0, 0) end
function actor:level_vertex_id() return 0 end
function actor:game_vertex_id() return 0 end
function actor:money()
  if gwe.actor and gwe.actor.state then
    local state = gwe.actor.state()
    return (state and state.money) or 0
  end
  return 0
end
function actor:has_info(id)
  if gwe.dialogs and gwe.dialogs.has_info then
    return gwe.dialogs.has_info(tostring(id))
  end
  return false
end
function actor:give_info_portion(id)
  if gwe.dialogs and gwe.dialogs.set_info then
    gwe.dialogs.set_info(tostring(id), true)
  end
end
function actor:disable_info_portion(id)
  if gwe.dialogs and gwe.dialogs.set_info then
    gwe.dialogs.set_info(tostring(id), false)
  end
end
function actor:is_talking() return false end
function actor:object() return nil end
function actor:iterate_inventory() end
function actor:transfer_item() return false end
function actor:active_item() return nil end
function actor:active_slot() return 0 end
function actor:give_money() end
function actor:give_game_news() end

-- Callback registry (`axr_main` stub used by `_g.script`) ------------------
local callbacks = {}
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

local function invoker(target)
  if type(target) == "function" then
    return target
  end
  if type(target) == "table" or type(target) == "userdata" then
    local call = target.Call
    if type(call) == "function" then
      return function(...) return call(target, ...) end
    end
  end
  return nil
end

local axr_main = {}
axr_main.config = nil
function axr_main.callback_set(name, target, throttle_ms)
  local fn = invoker(target)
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
    if list[i].fn == fn or list[i].target == target then
      list[i].throttle = throttle_ms
      return true
    end
  end
  list[#list + 1] = { fn = fn, target = target, throttle = throttle_ms, last = nil }
  return true
end
function axr_main.callback_unset(name, target)
  local list = callbacks[name]
  if list == nil then
    return false
  end
  for i = #list, 1, -1 do
    if list[i].target == target then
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
function axr_main.make_callback(name, ...)
  local list = callbacks[name]
  if list == nil or #list == 0 then
    return 0
  end
  local now = time_global()
  local snapshot = {}
  for i = 1, #list do
    snapshot[i] = list[i]
  end
  local delivered = 0
  for i = 1, #snapshot do
    local entry = snapshot[i]
    local run = true
    if entry.throttle ~= nil and entry.throttle > 0 and entry.last ~= nil then
      if (now - entry.last) < entry.throttle then
        run = false
      end
    end
    if run then
      entry.last = now
      delivered = delivered + 1
      entry.fn(...)
    end
  end
  return delivered
end
_G.axr_main = axr_main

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

local fs_stub = {}
function fs_stub.update_path(_, alias, relative) return relative or "" end
function fs_stub.exist() return false end
function fs_stub.file_list_open() return nil end
function fs_stub.file_list_open_ex() return nil end

local ini_stub = {}
function ini_stub.section_exist() return false end
function ini_stub.line_exist() return false end
function ini_stub.r_string() return nil end
function ini_stub.r_bool() return false end
function ini_stub.r_float() return 0 end
function ini_stub.r_line() return nil end
function system_ini() return ini_stub end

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

ini_file = setmetatable({}, {
  __call = function(_, path)
    warn_once("ini_file", "ini_file('" .. tostring(path) ..
      "') is not available in GWE yet (W0 shim returns nil)")
    return nil
  end,
})

-- `alife()` is an engine export in X-Ray; the ALife object/registry bindings are
-- a W2 item (`gwe.alife.object(id)`, `spawn`, `release`), so the stub answers
-- `nil` to every call it knows about and has no other fields.
local alife_stub = {}
function alife_stub:object() return nil end
function alife_stub:actor() return nil end
function alife_stub:release() end
function alife_stub:create() return nil end
function alife_stub:level_name() return nil end
function alife_stub:level_id() return nil end
function alife_stub:objects() return nil end
function alife() return alife_stub end
function getFS() return fs_stub end
function get_hud() return nil end
function game_graph() return nil end
function patrol() return nil end
function get_story_object() return nil end
function get_story_object_id() return nil end

-- Missing-script stubs (called by the loader when no .script exists) ------
local db_stub = nil
local function make_db_stub()
  if db_stub ~= nil then
    return db_stub
  end
  db_stub = { actor = actor, storage = {}, OnlineStalkers = {}, offline_objects = {} }
  -- `db.add_actor(obj)` replaces the proxy with the real actor object, as
  -- `db.script` does; `db.del_actor()` puts the proxy back.
  function db_stub.add_actor(obj)
    if obj ~= nil then
      db_stub.actor = obj
      db_stub.storage[obj:id()] = { object = obj }
    end
  end
  function db_stub.del_actor()
    db_stub.actor = actor
  end
  return db_stub
end

function __gwe_xray_stub_global(name)
  if name == "utils" then return utils_stub end
  if name == "db" then return make_db_stub() end
  if name == "level" then return level_stub end
  return nil
end

-- Namespace hook: runs after a `gamedata/scripts/<name>.script` was loaded --
function __gwe_xray_on_namespace(name, table)
  if name == "db" and rawget(table, "actor") == nil then
    rawset(table, "actor", actor)
  end
end

-- Optional modules `_g.script` requires at load time (`lua_extensions`,
-- `marshal`): the GW gamedata has no such files, `marshal` stays nil so
-- `USE_MARSHAL` is false (serialization is `gwe.save`'s job).
if type(package) == "table" and type(package.preload) == "table" then
  package.preload["lua_extensions"] = function() return __gwe_optional_module end
  package.preload["marshal"] = function() return __gwe_optional_module end
  -- `lfs` is not built into X-Ray either (the engine never registers it); GW
  -- only uses it in the debug menu. A minimal VFS-less stub keeps `require("lfs")`
  -- from raising and makes `for f in lfs.dir(p)` iterate nothing.
  package.preload["lfs"] = function()
    return {
      _VERSION = "LuaFileSystem (GWE stub)",
      attributes = function() return nil end,
      symlinkattributes = function() return nil end,
      dir = function() return function() return nil end end,
      currentdir = function() return "." end,
      mkdir = function() return nil, "lfs.mkdir is not available in GWE" end,
      rmdir = function() return nil, "lfs.rmdir is not available in GWE" end,
      remove = function() return nil, "lfs.remove is not available in GWE" end,
    }
  end
end
"##;