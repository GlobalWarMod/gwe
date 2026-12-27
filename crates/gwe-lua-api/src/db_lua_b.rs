//! `db` facade Lua prelude, part 2 (`db.actor` proxy, `db` table guard, the
//! missing-script `db` stub).

pub(crate) const LUA_PART_B: &str = r##"-- db.actor proxy -------------------------------------------------------------
local actor_methods = {}
local actor_props = {}
local actor_proxy = nil

local function object_method(obj, name, ...)
  if obj == nil then return nil end
  local fn = obj[name]
  if type(fn) == "function" then return fn(obj, ...) end
  return nil
end

function actor_methods:id() return actor_id() end
function actor_methods:object() return actor_state.object end
function actor_methods:clsid()
  return object_method(actor_state.object, "clsid")
end
function actor_methods:name()
  local value = object_method(actor_state.object, "name")
  if value ~= nil then return value end
  return "actor"
end
function actor_methods:alive()
  local value = object_method(actor_state.object, "alive")
  if value ~= nil then return value end
  return true
end
function actor_methods:position()
  local value = object_method(actor_state.object, "position")
  if value ~= nil then return value end
  if gwe and gwe.vector then return gwe.vector(0, 0, 0) end
  return { x = 0, y = 0, z = 0 }
end
function actor_methods:level_vertex_id()
  local value = object_method(actor_state.object, "level_vertex_id")
  if value ~= nil then return value end
  return 0
end
function actor_methods:game_vertex_id()
  local value = object_method(actor_state.object, "game_vertex_id")
  if value ~= nil then return value end
  return 0
end
function actor_methods:money()
  if gwe and gwe.inventory and gwe.inventory.money then
    local money = gwe.inventory.money()
    if type(money) == "number" then return money end
  end
  if gwe and gwe.actor and gwe.actor.state then
    local state = gwe.actor.state()
    if state and state.money then return state.money end
  end
  return 0
end
function actor_methods:give_money(amount)
  local value = tonumber(amount) or 0
  if gwe and gwe.inventory and gwe.inventory.add_money then
    return gwe.inventory.add_money(value)
  end
  return nil
end
function actor_methods:has_info(id)
  if gwe and gwe.dialogs and gwe.dialogs.has_info then
    return gwe.dialogs.has_info(tostring(id))
  end
  return false
end
function actor_methods:give_info_portion(id)
  if gwe and gwe.dialogs and gwe.dialogs.set_info then
    gwe.dialogs.set_info(tostring(id), true)
  end
end
function actor_methods:disable_info_portion(id)
  if gwe and gwe.dialogs and gwe.dialogs.set_info then
    gwe.dialogs.set_info(tostring(id), false)
  end
end
function actor_methods:is_talking() return false end
function actor_methods:item_in_slot(slot) return nil end
function actor_methods:active_item() return nil end
function actor_methods:active_slot() return 0 end
function actor_methods:activate_slot(slot) return nil end
function actor_methods:iterate_inventory() return nil end
function actor_methods:transfer_item() return false end
function actor_methods:give_game_news() return nil end
function actor_methods:set_actor_position(pos)
  return object_method(actor_state.object, "set_actor_position", pos)
end
function actor_methods:direction()
  return object_method(actor_state.object, "direction")
end

local function actor_field_get(key, default)
  local value = actor_fields[key]
  if value ~= nil then return value end
  local mirrored = field_get_n(actor_id(), key)
  if mirrored ~= nil then return mirrored end
  return default
end

local function actor_field_set(key, value)
  actor_fields[key] = value
  field_set_n(actor_id(), key, value)
  return value
end

local function actor_state_snapshot()
  if gwe and gwe.actor and gwe.actor.state then
    return gwe.actor.state()
  end
  return nil
end

-- A new actor object starts with an empty condition mirror: the previous
-- actor's values must not leak into the next one.
local function set_actor_object(obj)
  if actor_state.object ~= obj then
    actor_state.object = obj
    actor_fields = {}
  end
end

local function clamp01(value)
  local number = tonumber(value) or 0
  if number < 0 then return 0 end
  if number > 1 then return 1 end
  return number
end

-- Positive host maximum of an actor vitals field (`max_hp` / `max_stamina`),
-- with the GWE default scale (100) when the host does not report one.
local function host_max(value)
  if type(value) == "number" and value > 0 then return value end
  return 100
end

-- Confirmed fraction (`current / max`, 0..1) of an actor vitals field read
-- from the host (`gwe.actor.state()`); `nil` when the host state is missing.
local function host_fraction(current_key, max_key)
  local state = actor_state_snapshot()
  if state == nil then return nil end
  local current = state[current_key]
  local maximum = state[max_key]
  if type(current) ~= "number" or type(maximum) ~= "number" or maximum <= 0 then
    return nil
  end
  return current / maximum
end

-- X-Ray condition properties are `Change*` DELTAS (plan 54 X4): the value
-- assigned is a normalized 0..1 delta added to the confirmed host value
-- (`actor.health = 0.005` heals 0.5 HP at 50/100), never an absolute set.
-- Reads always return the confirmed fraction, not a cached mirror value.
actor_props.health = {
  get = function()
    local fraction = host_fraction("hp", "max_hp")
    if fraction ~= nil then return fraction end
    local value = actor_fields.health
    if value == nil then value = field_get_n(actor_id(), "health") end
    if value == nil then return 1.0 end
    return value
  end,
  set = function(_, value)
    local delta = tonumber(value) or 0
    local state = actor_state_snapshot()
    if state and gwe and gwe.actor and gwe.actor.change_hp then
      local max_hp = host_max(state.max_hp)
      local hp = gwe.actor.change_hp(delta * max_hp)
      if type(hp) == "number" then
        actor_field_set("health", hp / max_hp)
      end
      return
    end
    -- No host actor state: additive mirror clamped to 0..1.
    local base = actor_fields.health
    if base == nil then base = field_get_n(actor_id(), "health") end
    if base == nil then base = 1.0 end
    actor_field_set("health", clamp01(base + delta))
  end,
}

actor_props.power = {
  get = function()
    local fraction = host_fraction("stamina", "max_stamina")
    if fraction ~= nil then return fraction end
    local value = actor_fields.power
    if value == nil then value = field_get_n(actor_id(), "power") end
    if value == nil then return 1.0 end
    return value
  end,
  set = function(_, value)
    local delta = tonumber(value) or 0
    local state = actor_state_snapshot()
    if state and gwe and gwe.actor and gwe.actor.change_stamina then
      local max_stamina = host_max(state.max_stamina)
      local stamina = gwe.actor.change_stamina(delta * max_stamina)
      if type(stamina) == "number" then
        actor_field_set("power", stamina / max_stamina)
      end
      return
    end
    local base = actor_fields.power
    if base == nil then base = field_get_n(actor_id(), "power") end
    if base == nil then base = 1.0 end
    actor_field_set("power", clamp01(base + delta))
  end,
}

local function make_number_prop(key, default)
  return {
    get = function()
      local value = actor_fields[key]
      if value == nil then value = field_get_n(actor_id(), key) end
      if value == nil then return default end
      return value
    end,
    set = function(_, value)
      actor_field_set(key, tonumber(value) or 0)
    end,
  }
end

actor_props.radiation = make_number_prop("radiation", 0.0)
actor_props.bleeding = make_number_prop("bleeding", 0.0)
actor_props.satiety = make_number_prop("satiety", 1.0)
actor_props.psy_health = make_number_prop("psy_health", 1.0)

local function actor_proxy_table()
  if actor_proxy ~= nil then return actor_proxy end
  local proxy = {}
  local mt = {}
  mt.__index = function(_, k)
    local method = actor_methods[k]
    if method ~= nil then return method end
    local prop = actor_props[k]
    if prop ~= nil then return prop.get(proxy) end
    local obj = actor_state.object
    if obj ~= nil then
      local value = obj[k]
      if value ~= nil then return value end
    end
    return nil
  end
  mt.__newindex = function(_, k, v)
    local prop = actor_props[k]
    if prop ~= nil then
      prop.set(proxy, v)
      return
    end
    rawset(proxy, k, v)
  end
  setmetatable(proxy, mt)
  actor_proxy = proxy
  return proxy
end
rawset(_G, "__gwe_xray_actor_proxy", actor_proxy_table)

-- db table helpers -----------------------------------------------------------
local function guard_actor(db)
  local old_mt = getmetatable(db)
  local old_index = type(old_mt) == "table" and old_mt.__index or nil
  local old_newindex = type(old_mt) == "table" and old_mt.__newindex or nil
  local mt = type(old_mt) == "table" and old_mt or {}
  mt.__index = function(t, k)
    if k == "actor" then return actor_proxy_table() end
    if type(old_index) == "function" then return old_index(t, k) end
    if type(old_index) == "table" then return old_index[k] end
    return nil
  end
  mt.__newindex = function(t, k, v)
    if k == "actor" then
      set_actor_object(v)
      return
    end
    if type(old_newindex) == "function" then
      old_newindex(t, k, v)
      return
    end
    rawset(t, k, v)
  end
  setmetatable(db, mt)
end

local function prepare_storage(db)
  local storage = rawget(db, "storage")
  if type(storage) ~= "table" then
    storage = {}
    rawset(db, "storage", storage)
  end
  setmetatable(storage, storage_mt)
  return storage
end

local function replace_actor_proxy(db)
  local safe = {}
  function safe:init() end
  function safe:deinit() end
  function safe:net_spawn(obj)
    self.online = true
    self.actor = obj
  end
  function safe:net_destroy()
    self.online = false
    self.actor = nil
  end
  function safe:id() return actor_id() end
  function safe:has_info(name)
    if gwe and gwe.dialogs and gwe.dialogs.has_info then
      return gwe.dialogs.has_info(tostring(name))
    end
    return false
  end
  function safe:dont_has_info(name) return not safe:has_info(name) end
  rawset(db, "actor_proxy", safe)
end

local function wrap_add_obj(db)
  local original = rawget(db, "add_obj")
  if type(original) ~= "function" then return end
  rawset(db, "add_obj", function(obj)
    local id = object_id(obj)
    if id ~= nil and not record_owned_by(id, obj) then
      -- A second object with the same explicit id: the first owner keeps the
      -- `db.storage[id]` record instead of having it overwritten.
      return false
    end
    if id ~= nil and rawget(db.storage, id) == nil then
      db.storage[id] = {}
    end
    return original(obj)
  end)
end

local function wrap_del_obj(db)
  local original = rawget(db, "del_obj")
  if type(original) ~= "function" then return end
  rawset(db, "del_obj", function(obj)
    local id = object_id(obj)
    unregister_object(obj)
    if id ~= nil and not record_owned_by(id, obj) then
      -- The record of `id` belongs to another object: keep it.
      if is_script_stalker(object_clsid(obj)) and type(db.del_stalker) == "function" then
        db.del_stalker(obj)
      end
      return
    end
    local bridge = npc_storage_bridge
    if type(bridge) ~= "table" or type(bridge.release) ~= "function" then
      if id ~= nil then
        store_release_n(id)
        drop_record(id)
      end
      if is_script_stalker(object_clsid(obj)) and type(db.del_stalker) == "function" then
        db.del_stalker(obj)
      end
      return
    end
    return original(obj)
  end)
end

local function on_namespace(db)
  if type(db) ~= "table" then return end
  prepare_storage(db)
  replace_actor_proxy(db)
  wrap_add_obj(db)
  wrap_del_obj(db)
  guard_actor(db)
end
rawset(_G, "__gwe_xray_db_on_namespace", on_namespace)

-- db stub (used when gamedata/scripts/db.script is absent) -------------------
local db_stub = nil

local function make_db_stub()
  if db_stub ~= nil then return db_stub end
  local db = {}
  db.used_level_vertex_ids = {}
  db.OnlineStalkers = {}
  db.campfire_by_name = nil
  db.campfire_table_by_smart_names = {}
  db.zone_by_name = {}
  db.script_ids = {}
  db.storage = {}
  setmetatable(db.storage, storage_mt)
  db.heli = {}
  db.camp_storage = {}
  db.story_by_id = {}
  db.smart_terrain_by_id = {}
  db.info_restr = {}
  db.heli_enemies = {}
  db.anim_obj_by_name = {}
  db.goodwill = { sympathy = {}, relations = {} }
  db.story_object = {}
  db.signal_light = {}
  db.plastin = {}
  db.offline_objects = {}
  db.anomaly_by_name = {}
  db.level_doors = {}
  db.no_weap_zones = {}
  db.spawned_vertex_by_id = {}
  db.dynamic_ltx = {}
  db.sound = {}
  db.cc_npc = {}
  db.cc_vrb = {}
  db.cc_icc = {}
  db.trader = {}
  db.gameover_credits_started = false
  db.actor_binder = nil
  db.vehicle = nil

  function db.add_enemy(obj)
    local id = object_id(obj)
    if id ~= nil then db.heli_enemies[#db.heli_enemies + 1] = id end
  end
  function db.delete_enemy(obj)
    local id = object_id(obj)
    if id == nil then return end
    for i = #db.heli_enemies, 1, -1 do
      if db.heli_enemies[i] == id then
        table.remove(db.heli_enemies, i)
        break
      end
    end
  end
  function db.add_stalker(npc)
    local id = object_id(npc)
    if id == nil then return end
    for i = #db.OnlineStalkers, 1, -1 do
      if db.OnlineStalkers[i] == id then return end
    end
    db.OnlineStalkers[#db.OnlineStalkers + 1] = id
  end
  function db.del_stalker_by_id(id)
    for i = #db.OnlineStalkers, 1, -1 do
      if db.OnlineStalkers[i] == id then
        table.remove(db.OnlineStalkers, i)
        break
      end
    end
  end
  function db.del_stalker(npc)
    local id = object_id(npc)
    if id ~= nil then db.del_stalker_by_id(id) end
  end
  function db.add_obj(obj)
    local id = object_id(obj)
    if id == nil then return end
    if not record_owned_by(id, obj) then
      -- Duplicate explicit id: the first owner keeps the `db.storage[id]`
      -- record (its fields) and the second object is not registered over it.
      return false
    end
    if rawget(db.storage, id) == nil then db.storage[id] = {} end
    db.storage[id].object = obj
    if is_script_stalker(object_clsid(obj)) then db.add_stalker(obj) end
    return true
  end
  function db.del_obj(obj)
    local id = object_id(obj)
    unregister_object(obj)
    if id == nil then return end
    if not record_owned_by(id, obj) then
      -- The record belongs to another object with the same explicit id.
      if is_script_stalker(object_clsid(obj)) then db.del_stalker(obj) end
      return
    end
    store_release_n(id)
    drop_record(id)
    if is_script_stalker(object_clsid(obj)) then db.del_stalker(obj) end
  end
  function db.add_zone(zone)
    local name = zone and object_method(zone, "name")
    if name ~= nil then db.zone_by_name[name] = zone end
  end
  function db.del_zone(zone)
    local name = zone and object_method(zone, "name")
    if name ~= nil then db.zone_by_name[name] = nil end
  end
  function db.add_anomaly(anomaly)
    local name = anomaly and anomaly.object and object_method(anomaly.object, "name")
    if name ~= nil then db.anomaly_by_name[name] = anomaly end
  end
  function db.del_anomaly(anomaly)
    local name = anomaly and anomaly.object and object_method(anomaly.object, "name")
    if name ~= nil then db.anomaly_by_name[name] = nil end
  end
  function db.add_actor(obj)
    if obj == nil then return end
    set_actor_object(obj)
    db.add_obj(obj)
  end
  function db.del_actor()
    local obj = actor_state.object
    if obj ~= nil then db.del_obj(obj) end
    set_actor_object(nil)
  end
  function db.add_heli(obj)
    local id = object_id(obj)
    if id == nil then return end
    local current = db.heli[id]
    if current ~= nil and current ~= obj then return end
    db.heli[id] = obj
  end
  function db.del_heli(obj)
    local id = object_id(obj)
    if id ~= nil and db.heli[id] == obj then db.heli[id] = nil end
  end
  function db.add_smart_terrain(obj)
    if obj ~= nil and obj.id ~= nil then db.smart_terrain_by_id[obj.id] = obj end
  end
  function db.del_smart_terrain(obj)
    if obj ~= nil and obj.id ~= nil then db.smart_terrain_by_id[obj.id] = nil end
  end
  function db.add_anim_obj(anim_obj, binder)
    local name = object_method(anim_obj, "name")
    if name ~= nil then db.anim_obj_by_name[name] = binder end
    db.add_obj(anim_obj)
  end
  function db.del_anim_obj(anim_obj)
    local name = object_method(anim_obj, "name")
    if name ~= nil then db.anim_obj_by_name[name] = nil end
    db.del_obj(anim_obj)
  end

  replace_actor_proxy(db)
  guard_actor(db)
  db_stub = db
  return db
end
rawset(_G, "__gwe_xray_make_db", make_db_stub)
"##;
