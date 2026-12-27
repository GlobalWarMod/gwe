//! `db` facade Lua prelude, part 1 (helpers, `gwe.script.*` Lua surface,
//! record proxy and `_gw_internal.npc_storage`).
//!
//! Concatenated with [`crate::db_lua_b::LUA_PART_B`] into one chunk by
//! [`crate::db_compat::prelude`], so the `local` helpers stay shared.

pub(crate) const LUA_PART_A: &str = r##"-- db facade (plan 50 sec 3.5, hybrid C+D): db.storage records, db.actor proxy,
-- _gw_internal.npc_storage bridge and the gwe.script.* Lua surface.
gwe = gwe or {}
gwe.script = gwe.script or {}

local config = __gwe_xray_config or {}
local store_acquire_n = __gwe_script_store_acquire
local store_release_n = __gwe_script_store_release
local store_has_n = __gwe_script_store_has
local store_ids_n = __gwe_script_store_ids
local store_count_n = __gwe_script_store_count
local store_clear_n = __gwe_script_store_clear
local store_handle_n = __gwe_script_store_handle
local store_entity_n = __gwe_script_store_entity
local store_release_entity_n = __gwe_script_store_release_entity
local field_set_n = __gwe_script_field_set
local field_get_n = __gwe_script_field_get
local field_keys_n = __gwe_script_field_keys

local function db_log(text)
  if gwe and gwe.log then
    gwe.log(text)
  end
end

-- Actor state (kept beside the proxy; the proxy table itself never changes).
local actor_state = { object = nil }
local actor_fields = {}

local function actor_id()
  local obj = actor_state.object
  if obj ~= nil then
    local idf = obj.id
    if type(idf) == "function" then
      local value = obj:id()
      if type(value) == "number" then return value end
    elseif type(idf) == "number" then
      return idf
    end
  end
  return config.actor_id or 0
end

local function object_id(obj)
  if obj == nil then return nil end
  local idf = obj.id
  if type(idf) == "function" then
    local value = obj:id()
    if type(value) == "number" then return value end
    return nil
  end
  if type(idf) == "number" then return idf end
  return nil
end

local function object_clsid(obj)
  if obj == nil then return nil end
  local fn = obj.clsid
  if type(fn) == "function" then return obj:clsid() end
  -- A legacy numeric `clsid` field (no method): still usable as the CLSID.
  if type(fn) == "number" then return fn end
  return nil
end

-- Ends the lifecycle of a class instance (`on_unregister` once) through the
-- `gwe.classes` prelude; plain tables without a class are ignored.
local function unregister_object(obj)
  local classes = gwe and gwe.classes
  if classes ~= nil and type(classes._unregister) == "function" then
    return classes._unregister(obj)
  end
  return true
end

local function is_script_stalker(cls)
  if cls == nil then return false end
  local c = rawget(_G, "clsid")
  if type(c) ~= "table" then return false end
  local stalker = c.script_stalker
  return stalker ~= nil and cls == stalker
end

-- Backings of the live records ([id] = backing table); used to push native
-- writes back into the Lua record (__gwe_script_store_push).
local backings = {}

local function push_backing(id, key, value)
  if type(key) ~= "string" then return false end
  if id == actor_id() then
    actor_fields[key] = value
  end
  local backing = backings[id]
  if backing == nil then return false end
  local sub, field = string.match(key, "^([^.]+)%.([^.]+)$")
  if sub ~= nil then
    local sub_table = rawget(backing, sub)
    local mt = type(sub_table) == "table" and getmetatable(sub_table)
    local sub_backing = mt and mt.backing
    if sub_backing == nil then return false end
    if value == nil then rawset(sub_backing, field, nil) else rawset(sub_backing, field, value) end
    return true
  end
  if value == nil then rawset(backing, key, nil) else rawset(backing, key, value) end
  return true
end
rawset(_G, "__gwe_script_store_push", push_backing)

local function current_storage()
  local db = rawget(_G, "db")
  if type(db) ~= "table" then
    -- `db` may be provided lazily by the X-Ray `_G` index (`db` stub when
    -- `scripts/db.script` is missing): resolve and pin it once.
    db = _G.db
    if type(db) == "table" then rawset(_G, "db", db) end
  end
  if type(db) == "table" then
    local storage = rawget(db, "storage")
    if type(storage) == "table" then return storage end
  end
  return nil
end

local function drop_record(id)
  backings[id] = nil
  local storage = current_storage()
  if storage ~= nil then
    rawset(storage, id, nil)
  end
  return true
end
rawset(_G, "__gwe_db_drop_record", drop_record)

-- The object that owns `db.storage[id]`, if the record has one. A `db.storage`
-- record is owned by the object that registered it, so a second object built
-- with the same explicit id neither takes the record over (`db.add_obj`) nor
-- drops it (`db.del_obj`).
local function record_owner(id)
  local storage = current_storage()
  if storage == nil or id == nil then return nil end
  local record = rawget(storage, id)
  if type(record) ~= "table" then return nil end
  local owner = record.object
  if type(owner) == "table" then return owner end
  return nil
end

local function record_owned_by(id, obj)
  local owner = record_owner(id)
  return owner == nil or owner == obj
end

local function clear_records()
  local storage = current_storage()
  if storage ~= nil then
    local keys = {}
    for k in pairs(storage) do keys[#keys + 1] = k end
    for i = 1, #keys do rawset(storage, keys[i], nil) end
  end
  for k in pairs(backings) do backings[k] = nil end
  return true
end

-- Drops Rust records whose Lua entry disappeared (db.storage[id] = nil on an
-- existing key bypasses __newindex in Lua 5.1/LuaJIT). Returns released count.
local function sync_records()
  local ids = store_ids_n()
  if type(ids) ~= "table" then return 0 end
  local storage = current_storage()
  local released = 0
  for i = 1, #ids do
    local id = ids[i]
    -- Only records created through `db.storage[id] = {...}` have a backing;
    -- API-only records (e.g. `gwe.script.store_acquire` or actor vitals) stay.
    if backings[id] ~= nil and (storage == nil or rawget(storage, id) == nil) then
      store_release_n(id)
      backings[id] = nil
      released = released + 1
    end
  end
  return released
end
rawset(_G, "__gwe_script_store_sync", sync_records)

-- gwe.script Lua surface ---------------------------------------------------
local gs = gwe.script

function gs.store_acquire(id)
  return store_acquire_n(id)
end

function gs.store_release(id)
  local released = store_release_n(id)
  drop_record(id)
  return released
end

function gs.store_has(id)
  if store_has_n(id) then
    local storage = current_storage()
    if backings[id] ~= nil and (storage == nil or rawget(storage, id) == nil) then
      store_release_n(id)
      backings[id] = nil
      return false
    end
    return true
  end
  return false
end

function gs.store_ids()
  sync_records()
  return store_ids_n()
end

function gs.store_count()
  sync_records()
  return store_count_n()
end

function gs.store_handle(id)
  return store_handle_n(id)
end

function gs.store_entity(id)
  return store_entity_n(id)
end

function gs.store_release_entity(entity)
  local id = store_release_entity_n(entity)
  if id ~= nil then drop_record(id) end
  return id
end

function gs.field_set(id, key, value)
  return field_set_n(id, key, value)
end

function gs.field_get(id, key)
  return field_get_n(id, key)
end

function gs.field_keys()
  return field_keys_n()
end

function gs.store_clear()
  local removed = store_clear_n()
  clear_records()
  return removed
end

-- Record proxy (same model as the GW npc_storage_bridge.script) --------------
local key_sets = nil
local empty_keys = {}

local function build_key_sets()
  local mirrored = { [""] = {} }
  local subs = {}
  local keys = field_keys_n()
  if type(keys) == "table" then
    for i = 1, #keys do
      local key = keys[i]
      if type(key) == "string" then
        local sub, field = string.match(key, "^([^.]+)%.([^.]+)$")
        if sub ~= nil then
          local bucket = mirrored[sub]
          if bucket == nil then
            bucket = {}
            mirrored[sub] = bucket
          end
          bucket[field] = key
          subs[sub] = true
        else
          mirrored[""][key] = key
        end
      end
    end
  end
  key_sets = { mirrored = mirrored, subs = subs }
end

local function keys_for(prefix)
  if key_sets == nil then build_key_sets() end
  return key_sets.mirrored[prefix] or empty_keys
end

local function is_mirrored_sub(name)
  if key_sets == nil then build_key_sets() end
  return key_sets.subs[name] == true
end

local function proxy_backing(t)
  local mt = type(t) == "table" and getmetatable(t)
  return mt and mt.npc_storage_id and mt.backing or nil
end

local function clear_sub(id, sub)
  for _, full in pairs(keys_for(sub)) do
    field_set_n(id, full, nil)
  end
end

local function send_sub(id, sub, src)
  for field, full in pairs(keys_for(sub)) do
    field_set_n(id, full, src[field])
  end
end

local make_proxy

make_proxy = function(id, t, prefix)
  local keys = keys_for(prefix)
  local is_entry = prefix == ""
  local backing = {}
  for k, v in pairs(t) do
    backing[k] = v
  end
  for k in pairs(backing) do
    rawset(t, k, nil)
  end

  local mt = { backing = backing, npc_storage_id = id, prefix = prefix }
  mt.__index = function(_, k)
    local v = rawget(backing, k)
    if v ~= nil then return v end
    local full = keys[k]
    if full ~= nil then
      local rv = field_get_n(id, full)
      if rv ~= nil then
        rawset(backing, k, rv)
        return rv
      end
    end
    return nil
  end
  mt.__newindex = function(_, k, v)
    local full = keys[k]
    if full ~= nil then
      rawset(backing, k, v)
      field_set_n(id, full, v)
    elseif is_entry and is_mirrored_sub(k) then
      if rawget(backing, k) == v then
        return
      end
      rawset(backing, k, v)
      local sub_backing = proxy_backing(v)
      if sub_backing ~= nil then
        send_sub(id, k, sub_backing)
      else
        clear_sub(id, k)
        if type(v) == "table" and getmetatable(v) == nil then
          make_proxy(id, v, k)
        end
      end
    else
      rawset(backing, k, v)
    end
  end
  setmetatable(t, mt)

  if is_entry then
    backings[id] = backing
    store_acquire_n(id)
  end
  for k, v in pairs(backing) do
    local full = keys[k]
    if full ~= nil then
      field_set_n(id, full, v)
    elseif is_entry and is_mirrored_sub(k) and type(v) == "table" then
      local sub_backing = proxy_backing(v)
      if sub_backing ~= nil then
        send_sub(id, k, sub_backing)
      elseif getmetatable(v) == nil then
        make_proxy(id, v, k)
      end
    end
  end
  return t
end

local function install_record(id, t)
  if getmetatable(t) ~= nil then
    return t
  end
  -- A fresh table for an existing id starts a new record lifetime.
  store_release_n(id)
  return make_proxy(id, t, "")
end

local storage_mt = {
  __newindex = function(map, id, value)
    if value == nil then
      store_release_n(id)
      backings[id] = nil
      rawset(map, id, nil)
      return
    end
    if type(value) == "table" and type(id) == "number" then
      value = install_record(id, value)
    end
    rawset(map, id, value)
  end,
}

-- _gw_internal.npc_storage (compatible with GW npc_storage_bridge.script) ---
local npc_storage_instance = nil

local function npc_storage()
  if npc_storage_instance ~= nil then return npc_storage_instance end
  local ns = {}
  function ns.keys()
    return field_keys_n()
  end
  function ns.set(id, key, value)
    return field_set_n(id, key, value)
  end
  function ns.get(id, key)
    return field_get_n(id, key)
  end
  function ns.acquire(id, backing)
    if type(backing) == "table" then backings[id] = backing end
    return store_acquire_n(id)
  end
  function ns.release(id)
    store_release_n(id)
    drop_record(id)
    return true
  end
  function ns.handle(id)
    return store_handle_n(id)
  end
  function ns.push(id, key, value)
    return push_backing(id, key, value)
  end
  npc_storage_instance = ns
  return ns
end

local internal = rawget(_G, "_gw_internal")
if type(internal) ~= "table" then
  internal = {}
  rawset(_G, "_gw_internal", internal)
end
if rawget(internal, "npc_storage") == nil then
  local previous = getmetatable(internal)
  local previous_index = type(previous) == "table" and previous.__index or nil
  local mt = type(previous) == "table" and previous or {}
  mt.__index = function(t, k)
    if k == "npc_storage" then
      local ns = npc_storage()
      rawset(t, "npc_storage", ns)
      return ns
    end
    if type(previous_index) == "function" then return previous_index(t, k) end
    if type(previous_index) == "table" then return previous_index[k] end
    return nil
  end
  setmetatable(internal, mt)
end

"##;
