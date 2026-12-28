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
local proxy_token = __gwe_script_proxy_token
local current_owner = __gwe_owner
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
local backings, records, tokens, owners = {}, {}, {}, {}
local released = 0
local function forget(id)
  records[id], backings[id], tokens[id], owners[id] = nil, nil, nil, nil
end

local function push_backing(id, key, value)
  if type(key) ~= "string" then return false end
  if id == actor_id() then
    if key == "radiation" or key == "bleeding" or key == "psy_health" or key == "satiety" then
      local default = (key == "psy_health" or key == "satiety") and 1 or 0
      gwe.actor._vital(key, value == nil and default or value)
    end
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
  forget(id)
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
  local record = storage[id]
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
  backings, records, tokens, owners = {}, {}, {}, {}
  released = 0
  return true
end

-- Map writes, including nil, now always go through __newindex. Only discard
-- detached Lua views here. A newer native generation must never be released.
local function discard_stale()
  for id, token in pairs(tokens) do
    if proxy_token(id) ~= token then forget(id) end
  end
end
local function sync_records()
  discard_stale()
  local count = released
  released = 0
  return count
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
  return store_has_n(id)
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

local make_proxy

-- Id alone is insufficient. A replaced subtable can even have the same
-- record generation as its successor, so check both table identities.
make_proxy = function(id, t, prefix, root, token, restore)
  local keys = keys_for(prefix)
  local is_entry = prefix == ""
  local backing = {}
  for k, v in pairs(t) do backing[k] = v end
  for k in pairs(backing) do rawset(t, k, nil) end
  if is_entry then
    records[id], backings[id], tokens[id] = t, backing, token
  end
  local function attached()
    return records[id] == root and (is_entry or rawget(backings[id], prefix) == t)
  end
  local function write(full, value)
    if token == nil then return false end
    return field_set_n(id, full, value, token)
  end
  local function replace_sub(name, value, restoring)
    if not restoring then
      for _, full in pairs(keys_for(name)) do write(full, nil) end
    end
    if type(value) == "table" then
      local src = proxy_backing(value)
      if src then
        value = {}
        for k, v in pairs(src) do value[k] = v end
      end
      if getmetatable(value) == nil then
        make_proxy(id, value, name, root, token, restoring)
      end
    end
    rawset(backing, name, value)
  end

  local mt = { backing = backing, npc_storage_id = id, prefix = prefix }
  mt.__index = function(_, k)
    local full = keys[k]
    if full and token then
      if not attached() or proxy_token(id) ~= token then return nil end
      -- Rust owns the scalar mirror. A missing field is authoritative too.
      return field_get_n(id, full)
    end
    return rawget(backing, k)
  end
  mt.__newindex = function(_, k, v)
    if not attached() then return end
    local full = keys[k]
    if full then
      if write(full, v) then rawset(backing, k, v) end
    elseif is_entry and is_mirrored_sub(k) then
      if rawget(backing, k) ~= v then replace_sub(k, v, false) end
    else
      rawset(backing, k, v)
    end
  end
  setmetatable(t, mt)
  if restore then
    for field, full in pairs(keys) do rawset(backing, field, field_get_n(id, full)) end
    if is_entry then
      for name in pairs(key_sets.subs) do
        for _, full in pairs(keys_for(name)) do
          if field_get_n(id, full) ~= nil then
            replace_sub(name, {}, true)
            break
          end
        end
      end
    end
  else
    for k, v in pairs(backing) do
      if keys[k] then write(keys[k], v)
      elseif is_entry and is_mirrored_sub(k) then replace_sub(k, v, false) end
    end
  end
  return t
end

local function bind_record(id, token)
  local t = {}
  return make_proxy(id, t, "", t, token, true)
end

-- Keep numeric keys out of the public table. Lua 5.1 otherwise bypasses
-- __newindex for replacement and deletion of an existing id.
local storage_mt = {}
storage_mt.__index = function(_, id)
  if type(id) ~= "number" then return records[id] end
  local token = proxy_token(id)
  if tokens[id] ~= token then
    forget(id)
    if token then return bind_record(id, token) end
  end
  return records[id]
end
storage_mt.__newindex = function(_, id, value)
  if type(id) ~= "number" then records[id] = value return end
  if records[id] == value and value ~= nil then return end
  local token = proxy_token(id)
  local previous = tokens[id]
  if value == nil then
    if (previous or token) and store_release_n(id, previous or token) then
      released = released + 1
    end
    forget(id)
    return
  end
  if previous and token == previous then
    if not store_release_n(id, previous) then return end
    token = nil
  end
  forget(id)
  if type(value) ~= "table" then records[id] = value return end
  if proxy_backing(value) then
    local copy = {}
    for k, v in pairs(proxy_backing(value)) do copy[k] = v end
    value = copy
  end
  if getmetatable(value) ~= nil then records[id] = value return end
  local restore = token ~= nil
  if not restore then
    store_acquire_n(id)
    token = proxy_token(id)
    local _, owner = current_owner()
    owners[id] = owner
  end
  make_proxy(id, value, "", value, token, restore)
end

local function refresh_records()
  discard_stale()
  for _, id in ipairs(store_ids_n()) do
    if records[id] == nil then bind_record(id, proxy_token(id)) end
  end
end
rawset(_G, "__gwe_script_store_rebind", function()
  local old_owners = owners
  owners = {}
  refresh_records()
  for id, owner in pairs(old_owners) do
    if records[id] then owners[id] = owner end
  end
end)

-- LuaJIT 5.1 builds without __pairs support still need pairs(db.storage).
-- Other tables retain their original iteration semantics.
local original_pairs, original_next = pairs, next
local function storage_pairs()
  refresh_records()
  return original_next, records, nil
end
storage_mt.__pairs = storage_pairs
if original_pairs(setmetatable({}, { __pairs = function() return false end })) ~= false then
  function _G.pairs(t)
    if type(t) == "table" and getmetatable(t) == storage_mt then return storage_pairs() end
    return original_pairs(t)
  end
end
function _G.next(t, key)
  if type(t) == "table" and getmetatable(t) == storage_mt then
    if key == nil then refresh_records() end
    return original_next(records, key)
  end
  return original_next(t, key)
end

-- Save table identities as well as contents. Detaching a provisional proxy
-- must not detach the original object held by a live module closure.
local function copy(t)
  local result = {}
  for k, v in pairs(t) do result[k] = v end
  return result
end
rawset(_G, "__gwe_db_checkpoint", function()
  local views, roots, stamps, modules = copy(records), copy(backings), copy(tokens), copy(owners)
  local count = released
  local fields = {}
  for _, backing in pairs(roots) do
    fields[backing] = copy(backing)
    for _, value in pairs(backing) do
      local sub = proxy_backing(value)
      if sub then fields[sub] = copy(sub) end
    end
  end
  return function()
    for backing, saved in pairs(fields) do
      for k in pairs(backing) do rawset(backing, k, nil) end
      for k, v in pairs(saved) do rawset(backing, k, v) end
    end
    records, backings, tokens, owners = views, roots, stamps, modules
    released = count
  end
end)
rawset(_G, "__gwe_db_retire", function(generation)
  for id, owner in pairs(owners) do
    if owner == generation then
      if tokens[id] then store_release_n(id, tokens[id]) end
      forget(id)
    end
  end
end)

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
