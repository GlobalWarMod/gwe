//! Lua prelude of the `gwe.classes.*` binding layer (wave 17C, D23).
//!
//! Evaluated once after the native `gwe.classes._*` functions are registered.
//! It installs the X-Ray Lua class model and the object factory:
//!
//! * `class(name, parent)` — defines a named class (`parent` may be `nil` or
//!   another class table) and exports it as a global (`function se_actor:...`
//!   in the X-Ray scripts keeps working because the class table is global).
//!   `class(parent)` / `class()` still create the legacy anonymous class from
//!   the `gwe-script-lua` prelude (`cls.new(...)`, `self:init(...)`).
//! * `super(...)` — calls the parent class method of the same name with the
//!   current `self` (see "super" below).
//! * `isinstance(obj, class_name_or_table)` / `get_class(obj)` — helpers.
//! * `cse_*` prototype tables — one global table per `cse_*` class of the
//!   `gwe-classes` registry, linked through `__index` to its registry parent,
//!   with default ALife methods (`__init(section)`, `on_register`,
//!   `on_unregister`, `update`, `name()`, `clsid()`, `position()`,
//!   `spawn_ini()`).
//! * `gwe.classes.register(class_or_clsid, script_class)`,
//!   `gwe.classes.set_section_class(section, class_name)`,
//!   `gwe.classes.spawn_all([opts])`, `gwe.classes.create(class, fields)`,
//!   `gwe.classes.resolve(key)`, `gwe.classes.registered()`,
//!   `gwe.classes.count()`, `gwe.classes.registry()`,
//!   `gwe.classes.is_a(class, base)`.
//! * `gwe.classes.destroy(obj)` / `gwe.classes.destroy_all()` — end the object
//!   lifecycle (`on_unregister`). Objects of `create` / `spawn_all` are live
//!   until destroyed, dropped with `db.del_obj` or replaced by the next
//!   `spawn_all` generation; `instantiate` objects never register.
//!
//! # Object id, `class_id` and `clsid`
//!
//! * `create` / `instantiate` give an object without an explicit `fields.id`
//!   (or with `fields.id == 0`) a fresh synthetic id (`0x40000001`, ...): every
//!   object has its own `id`, so `db.storage[id]` keys never collide.
//! * `class_id` (`obj:clsid()`) is the numeric CLSID of the class actually
//!   resolved (`fields.class_id`, else `fields.clsid`, else the registry
//!   definition). The method never returns itself.
//! * `clsid` is a **method** on instances (X-Ray `obj.clsid and obj:clsid()`
//!   pattern): the instance carries no raw `clsid` field unless the caller
//!   passed a numeric `fields.clsid`. That legacy numeric field shadows the
//!   method on that instance (documented incompatibility: read `class_id` or
//!   call `obj:clsid()` on objects created without `clsid`).
//!
//! # How `super` works (no `debug` library in the sandbox)
//!
//! X-Ray's `super(...)` is a compiler/runtime special: inside
//! `function se_actor:__init(section) super(section) end` it resolves the
//! parent method `__init` and passes the method's implicit `self`. The GWE
//! sandbox never loads `debug`, so the caller frame cannot be inspected.
//! Instead every method assigned to a class table (`function C:name(...)`
//! assigns `C.name`, which hits the class metatable's `__newindex`) is stored
//! wrapped in an internal per-class method table (not as a raw key of the
//! class table, so re-assigning/overriding a method is wrapped as well): the
//! wrapper pushes `{ self, method, class }` on an internal stack, calls the
//! body with the exact argument/return counts, and pops it. `super(...)`
//! looks the parent method up in the parent's method table (walking further
//! up the chain) and calls it with the recorded `self`. The parent method is
//! itself wrapped when it is a script class, so nested `super` calls work at
//! any depth.
//!
//! Limitations of the model (documented, not hidden):
//!
//! * a method set via `rawset` on the class table is not wrapped and cannot
//!   use `super` from inside;
//! * the wrapper uses `pcall` to pop its context on errors, so a method call
//!   costs one protected call and error tracebacks lose the inner frames;
//! * `super` in a method called without `self` (a plain function call instead
//!   of `obj:method(...)` / `cls.method(obj, ...)`) sees whatever first
//!   argument was passed as `self`.
//!
//! `class "name"(parent)` called again with the same name and parent (module
//! hot reload) clears the class table and its methods in place: live
//! instances keep their class identity (`_object_class`) and see the new
//! methods (clear semantics — methods not re-declared disappear). A
//! conflicting parent is an error.
//!
//! Everything else (instance fields, `__index` lookup through the parent
//! chain, `isinstance`, `section_name()`) uses plain Lua tables and
//! metatables; the shared string metatable is not modified.

/// Lua prelude extending `gwe` with `gwe.classes.*`, `class`, `super` and the
/// `cse_*` prototypes.
pub(crate) const CLASSES_PRELUDE: &str = r##"
gwe = gwe or {}
gwe.classes = gwe.classes or {}

local classes = gwe.classes
local current_owner = __gwe_owner
local finalize = rawget(_G, "__gwe_finalize") or function(method, obj) return method(obj) end
rawset(_G, "__gwe_finalize", nil)

local _defined = {}                       -- class name -> class table
local _is_class = {}                      -- class table -> true
local _class_parent = {}                  -- class table -> parent class table
local _class_name = {}                    -- class table -> name
local _inst_mt = {}                       -- class table -> instance metatable
local _methods = {}                       -- class table -> { method name -> wrapped function }
local _object_class = setmetatable({}, { __mode = "k" })
local _ctx = {}                           -- method call context stack (super)
local _section_class = {}                 -- lowercase section -> class name
local _section_prefix = {}                -- lowercase prefix -> class name (prefix rules)
local _registered = {}                    -- key (class name / clsid) -> script class name
local _defs_by_name = {}                  -- registry class name -> ClassDef table
local _defs_by_text = {}                  -- 8-char CLSID text -> ClassDef table
local _defs_by_clsid = {}                 -- numeric CLSID hash -> ClassDef table
local _defs_by_script = {}                -- default script class -> ClassDef table
local _live = setmetatable({}, { __mode = "k" })  -- object -> true (on_register ran)
local _owner = setmetatable({}, { __mode = "k" }) -- object -> owning module name
local _module_live = {}                   -- module -> live objects (creation order)
local _reload_old = {}                    -- module -> old generation during hot reload
local _synthetic_id = 0                   -- last synthetic object id handed out
-- Synthetic object ids start far above the 16-bit engine id space (spawn ids,
-- `gwe-world` legacy 0..0xFFFF / dynamic ids from 0x10000), so an object built
-- without an explicit `fields.id` never shares `db.storage[id]` with another.
local SYNTHETIC_ID_BASE = 0x40000000

-- Legacy anonymous class from the gwe-script-lua prelude: class(parent) /
-- class() keeps returning an anonymous class table with cls.new(...).
local function legacy_class(parent)
  local cls = {}
  cls.__index = cls
  cls.super = parent
  if parent then
    setmetatable(cls, { __index = parent })
  end
  function cls.new(...)
    local self = setmetatable({}, cls)
    if self.init then
      self:init(...)
    end
    return self
  end
  return cls
end

-- Finds a member of a class chain: wrapped methods live in `_methods[cls]`,
-- plain fields (and the `cse_*` default methods) are raw keys of the class
-- table. Methods are deliberately not raw keys, so assigning a method to a
-- class table always goes through `__newindex` (also on reassignment).
local function class_member(cls, k)
  while cls ~= nil do
    local methods = _methods[cls]
    if methods ~= nil then
      local method = methods[k]
      if method ~= nil then
        return method
      end
    end
    local raw = rawget(cls, k)
    if raw ~= nil then
      return raw
    end
    cls = _class_parent[cls]
  end
  return nil
end

local function class_index(t, k)
  return class_member(t, k)
end

-- Like `class_member`, but returns only callable methods (for `super`).
local function find_method(cls, k)
  while cls ~= nil do
    local methods = _methods[cls]
    if methods ~= nil then
      local method = methods[k]
      if type(method) == "function" then
        return method
      end
    end
    local raw = rawget(cls, k)
    if type(raw) == "function" then
      return raw
    end
    cls = _class_parent[cls]
  end
  return nil
end

-- Object lifecycle: `on_unregister()` runs once for every object that ran
-- `on_register()` (the `create` / `spawn_all` factories), when the object is
-- destroyed, dropped from `db` (`db.del_obj`), when `spawn_all` replaces
-- the published generation or when the owning Lua module is unloaded /
-- hot-reloaded (review 95 L2). Objects of `instantiate` never ran
-- `on_register` and are left alone. Internal entry point used by the `db`
-- shim as well.
local function module_detach(obj)
  local owner = _owner[obj]
  _owner[obj] = nil
  if type(owner) ~= "string" then
    return
  end
  local list = _module_live[owner]
  if type(list) ~= "table" then
    return
  end
  for i = #list, 1, -1 do
    if list[i] == obj then
      table.remove(list, i)
      break
    end
  end
end

function classes._unregister(obj)
  if type(obj) ~= "table" then
    return true
  end
  if not _live[obj] then
    return true
  end
  _live[obj] = nil
  module_detach(obj)
  local cls = _object_class[obj]
  if cls == nil then
    return true
  end
  local method = class_member(cls, "on_unregister")
  if type(method) ~= "function" then
    return true
  end
  local ok, err = pcall(finalize, method, obj)
  if ok then
    return true
  end
  return false, tostring(err)
end

-- gwe.classes.destroy(obj) -> true | nil, err
-- Ends the lifecycle of one object: calls its `on_unregister()` once (a second
-- call is a no-op). Objects built with `instantiate` were never registered,
-- so destroying them returns true without calling anything.
function classes.destroy(obj)
  if type(obj) ~= "table" then
    return nil, "gwe.classes.destroy: expected an object"
  end
  local ok, err = classes._unregister(obj)
  if ok then
    return true
  end
  return nil, "gwe.classes.destroy: " .. tostring(err)
end

-- gwe.classes.destroy_all() -> released, first error | nil
-- Unregisters the published generation (`gwe.classes.objects`), last spawned
-- first, and clears the list. An error of one `on_unregister` does not stop
-- the others; the first one is returned as the second value.
function classes.destroy_all()
  local published = classes.objects
  classes.objects = {}
  if type(published) ~= "table" then
    return 0, nil
  end
  local released = 0
  local first_error = nil
  for i = #published, 1, -1 do
    local ok, err = classes._unregister(published[i])
    released = released + 1
    if not ok and first_error == nil then
      first_error = err
    end
  end
  return released, first_error
end

-- Next synthetic object id (never 0, never reused in one VM).
local function next_synthetic_id()
  _synthetic_id = _synthetic_id + 1
  return SYNTHETIC_ID_BASE + _synthetic_id
end

-- Object id of a factory call: the explicit `fields.id` when given and not 0,
-- a fresh synthetic id otherwise (all objects get their own `object_id`).
local function factory_object_id(id)
  if id ~= nil and id ~= 0 then
    return id
  end
  return next_synthetic_id()
end

-- Registry `ClassDef` of the input key: a canonical class name, an 8-char
-- CLSID text, a numeric CLSID hash or (fallback) the default script class of
-- the resolved definition.
local function def_for(key, script_name)
  if type(key) == "number" then
    local d = _defs_by_clsid[key]
    if d ~= nil then
      return d
    end
  elseif type(key) == "string" then
    local d = _defs_by_name[key] or _defs_by_name[string.lower(key)]
    if d ~= nil then
      return d
    end
    d = _defs_by_text[key] or _defs_by_text[string.upper(key)]
    if d ~= nil then
      return d
    end
  end
  if type(script_name) == "string" then
    local d = _defs_by_script[script_name] or _defs_by_name[string.lower(script_name)]
    if d ~= nil then
      return d
    end
    -- A Lua script class (`class "se_actor"(cse_alife_creature_actor)`): the
    -- definition is the nearest registry class up its parent chain.
    local cls = _defined[script_name]
    while cls ~= nil do
      local name = _class_name[cls]
      if type(name) == "string" then
        d = _defs_by_name[name]
        if d ~= nil then
          return d
        end
      end
      cls = _class_parent[cls]
    end
  end
  return nil
end

local function pack(...)
  return { n = select("#", ...), ... }
end

-- Wraps an assigned class method so `super(...)` knows `self`, the method name
-- and the owning class. See the module docs for the limitations. Trailing
-- `nil` return values are preserved through `pack`/`unpack(..., 1, n)`.
local function wrap_method(cls, name, fn)
  return function(self, ...)
    local args = pack(...)
    local depth = #_ctx + 1
    _ctx[depth] = { self = self, method = name, class = cls }
    local r = pack(pcall(fn, self, unpack(args, 1, args.n)))
    _ctx[depth] = nil
    if not r[1] then
      error(r[2], 0)
    end
    return unpack(r, 2, r.n)
  end
end

local function class_newindex(t, k, v)
  if type(v) == "function" then
    local methods = _methods[t]
    if methods == nil then
      methods = {}
      _methods[t] = methods
    end
    methods[k] = wrap_method(t, k, v)
  else
    local methods = _methods[t]
    if methods ~= nil then
      methods[k] = nil
    end
    rawset(t, k, v)
  end
end

local function new_class_table()
  return setmetatable({}, { __index = class_index, __newindex = class_newindex })
end

-- X-Ray style class definition: class "name"(parent) -> class("name", parent).
-- Re-declaring an existing class with the same parent (hot reload of a module
-- with `class "se_actor"(cse_alife_creature_actor)`) clears the class table
-- and its methods in place: existing instances keep their class identity and
-- see the new methods (clear semantics: methods not re-declared disappear).
-- A conflicting parent is an error.
function class(a, b)
  if type(a) ~= "string" then
    return legacy_class(a)
  end
  local name = a
  local parent = b
  if name == "" then
    error("class: name must be a non-empty string", 2)
  end
  if parent ~= nil and (type(parent) ~= "table" or not _is_class[parent]) then
    error("class '" .. name .. "': parent must be a class table", 2)
  end
  local existing = _defined[name]
  if existing ~= nil then
    if _class_parent[existing] ~= parent then
      error("class '" .. name .. "' is already defined with another parent", 2)
    end
    local stale = {}
    for key in pairs(existing) do
      stale[#stale + 1] = key
    end
    for i = 1, #stale do
      rawset(existing, stale[i], nil)
    end
    _methods[existing] = {}
    _class_name[existing] = name
    _G[name] = existing
    _defined[name] = existing
    return existing
  end
  local cls = new_class_table()
  _is_class[cls] = true
  _class_name[cls] = name
  _class_parent[cls] = parent
  _inst_mt[cls] = {
    __index = cls,
    __tostring = function(o)
      return name .. "@" .. tostring(o.id or "?")
    end,
  }
  _defined[name] = cls
  _G[name] = cls
  return cls
end

-- Calls the parent class method with the same name for the current `self`.
function super(...)
  local top = _ctx[#_ctx]
  if top == nil then
    error("super() called outside of a class method", 2)
  end
  local parent = _class_parent[top.class]
  if parent ~= nil then
    local method = find_method(parent, top.method)
    if method ~= nil then
      return method(top.self, ...)
    end
  end
  error(
    "super(): parent of class '" .. tostring(_class_name[top.class]) ..
      "' has no method '" .. tostring(top.method) .. "'",
    2
  )
end

function isinstance(obj, target)
  if type(obj) ~= "table" then
    return false
  end
  if type(target) == "string" then
    target = _defined[target]
  end
  if target == nil then
    return false
  end
  local cls = _object_class[obj]
  while cls ~= nil do
    if cls == target then
      return true
    end
    cls = _class_parent[cls]
  end
  return false
end

function get_class(obj)
  if type(obj) ~= "table" then
    return nil
  end
  local cls = _object_class[obj]
  if cls == nil then
    return nil
  end
  return _class_name[cls]
end

-- Marks a fresh table as an instance of `cls` (used by the factory).
local function make_instance(cls, fields)
  local obj = setmetatable(fields, _inst_mt[cls])
  _object_class[obj] = cls
  return obj
end

-- Module that owns new objects created by the running chunk / hook.
local function current_module()
  local owner = current_owner()
  if type(owner) == "string" and owner ~= "" then
    return owner
  end
  return nil
end

-- Attributes a live object to the running module so unloading or reloading
-- that module ends its lifecycle (`on_unregister` in reverse order).
local function mark_live(obj)
  _live[obj] = true
  local owner = current_module()
  if owner ~= nil then
    _owner[obj] = owner
    local list = _module_live[owner]
    if list == nil then
      list = {}
      _module_live[owner] = list
    end
    list[#list + 1] = obj
  end
end

-- Removes every object of `objects` from the published generation list.
local function unpublish(objects)
  local published = classes.objects
  if type(published) ~= "table" or type(objects) ~= "table" or #objects == 0 then
    return
  end
  local drop = {}
  for i = 1, #objects do
    drop[objects[i]] = true
  end
  local kept = {}
  for i = 1, #published do
    if not drop[published[i]] then
      kept[#kept + 1] = published[i]
    end
  end
  classes.objects = kept
end

-- Snapshot / restore of the instance fields: an error of `__init` or
-- `on_register` rolls back what those callbacks wrote on the object itself
-- (arbitrary external Lua effects stay the class' `on_unregister` job).
local function snapshot_fields(obj)
  local snap = {}
  for k, v in pairs(obj) do
    snap[k] = v
  end
  return snap
end

local function restore_fields(obj, snap)
  local extra = {}
  for k in pairs(obj) do
    if snap[k] == nil then
      extra[#extra + 1] = k
    end
  end
  for i = 1, #extra do
    rawset(obj, extra[i], nil)
  end
  for k, v in pairs(snap) do
    rawset(obj, k, v)
  end
end

-- Bare instance of a script class (no `__init`, no `on_register`): the X-Ray
-- class constructor `cls(...)` (luabind `class_rep::__call`) builds the object
-- with it and calls `__init` itself with the exact arguments. Internal helper
-- of the X-Ray compatibility shim (`docs/scripting.md`).
function classes._new(cls)
  if type(cls) ~= "table" or not _is_class[cls] then
    return nil
  end
  return make_instance(cls, {})
end


-- 3D vector table as exposed by spawn objects: plain `{x, y, z}` fields plus
-- a `__call` metamethod so the X-Ray method form `obj:position()` returns the
-- same table (the instance `position` field and the `cse_*.position()` method
-- share the name, and a raw field shadows the method on instances).
local _vec_mt = {
  __call = function(vec)
    return vec
  end,
}

local function vector3(x, y, z)
  return setmetatable({ x = x or 0, y = y or 0, z = z or 0 }, _vec_mt)
end

local function instance_fields(o)
  return {
    id = o.id,
    spawn_id = o.spawn_id,
    parent = o.parent,
    _section_name = o.section,
    platform_class = o.class_name,
    class_name = o.class_name,
    class_id = o.class_id,
    clsid = o.clsid,
    version = o.version,
    script_class = o.script_class,
    m_name = o.name,
    position = vector3(o.x, o.y, o.z),
    angle = vector3(o.ax, o.ay, o.az),
    respawn_time = o.respawn_time or 0,
    flags = o.flags or 0,
  }
end

-- __init(section) then on_register() on one instance; errors are returned
-- with the phase that failed (`"init"` | `"register"`) and the cleanup error.
-- The object becomes live right before `on_register` so a failure half-way
-- is undone with `on_unregister` first, then every field written by
-- `__init` / `on_register` is rolled back and the instance is detached (it
-- never becomes reachable through the factory, `get_class` or the module's
-- live list).
local function run_init_and_register(obj, cls, section)
  local snap = snapshot_fields(obj)
  local ok, err = pcall(function()
    local init = cls.__init
    if type(init) == "function" then
      init(obj, section)
    end
  end)
  if not ok then
    restore_fields(obj, snap)
    _object_class[obj] = nil
    return false, tostring(err), "init", nil
  end
  mark_live(obj)
  local registered, register_err = pcall(function()
    local register = cls.on_register
    if type(register) == "function" then
      register(obj)
    end
  end)
  if not registered then
    local cleaned, cleanup_err = classes._unregister(obj)
    restore_fields(obj, snap)
    _object_class[obj] = nil
    _live[obj] = nil
    _owner[obj] = nil
    return false, tostring(register_err), "register", (not cleaned) and tostring(cleanup_err) or nil
  end
  return true
end

-- Section/LTX factory: gwe.classes.create(class_or_clsid, fields).
function classes.create(class_or_class_name, fields)
  if type(class_or_class_name) ~= "string" and type(class_or_class_name) ~= "number" then
    return nil, "gwe.classes.create: expected a class name or clsid"
  end
  if fields ~= nil and type(fields) ~= "table" then
    return nil, "gwe.classes.create: fields must be a table"
  end
  fields = fields or {}
  local key = class_or_class_name
  local class_name = nil
  if type(key) == "string" then
    class_name = key
  end
  local script_name = nil
  if class_name ~= nil then
    script_name = _registered[class_name]
    if script_name == nil then
      local d = _defs_by_name[class_name]
      if d ~= nil and d.script_class ~= nil then
        script_name = d.script_class
      end
    end
    if script_name == nil and _defined[class_name] ~= nil then
      script_name = class_name
    end
  end
  if script_name == nil then
    local ok, res = pcall(classes._resolve, key)
    if ok and type(res) == "string" then
      script_name = res
    end
  end
  local cls = script_name ~= nil and _defined[script_name] or nil
  if cls == nil then
    return nil, "gwe.classes.create: no script class registered for '" .. tostring(key) .. "'"
  end
  local pos = type(fields.position) == "table" and fields.position or {}
  local ang = type(fields.angle) == "table" and fields.angle or {}
  -- The numeric CLSID of the class actually resolved (`class_id`): the explicit
  -- input first, then the registry definition (so `obj:clsid()` never falls
  -- back to the method itself). `fields.clsid` stays the legacy numeric field.
  local def = def_for(key, script_name)
  local class_id = fields.class_id
  if class_id == nil then
    class_id = fields.clsid
  end
  if class_id == nil and def ~= nil then
    class_id = def.clsid
  end
  local platform = fields.class_name
  if platform == nil and def ~= nil then
    platform = def.name
  end
  local o = {
    id = factory_object_id(fields.id),
    spawn_id = fields.spawn_id or 0,
    parent = fields.parent or 65535,
    section = fields.section or fields.section_name or "",
    clsid = fields.clsid,
    version = fields.version,
    name = fields.name or "",
    x = fields.x or pos.x,
    y = fields.y or pos.y,
    z = fields.z or pos.z,
    ax = fields.ax or ang.x,
    ay = fields.ay or ang.y,
    az = fields.az or ang.z,
    respawn_time = fields.respawn_time,
    flags = fields.flags,
    class_name = platform,
    class_id = class_id,
    script_class = script_name,
  }
  local obj = make_instance(cls, instance_fields(o))
  local ok, err, phase, cleanup_err = run_init_and_register(obj, cls, o.section)
  if not ok then
    local message = "gwe.classes.create: " .. tostring(err)
    if cleanup_err ~= nil then
      message = message .. " (cleanup: " .. tostring(cleanup_err) .. ")"
    end
    return nil, message
  end
  return obj
end

-- Builds an instance of a script class directly (no registry dispatch, no
-- `on_register`): `gwe.classes.instantiate(class_or_name[, fields])`.
-- `fields` accepts the spawn-object shape (`id`, `spawn_id`, `parent`,
-- `section`/`section_name`, `name`, `position`/`angle` tables or `x/y/z`/
-- `ax/ay/az`) and runs `__init(section)` on the new object.
function classes.instantiate(class_or_class, fields)
  local cls = class_or_class
  local cls_name = nil
  if type(cls) == "string" then
    cls_name = cls
    cls = _defined[cls]
  end
  if type(cls) ~= "table" or not _is_class[cls] then
    return nil, "gwe.classes.instantiate: unknown class"
  end
  if fields ~= nil and type(fields) ~= "table" then
    return nil, "gwe.classes.instantiate: fields must be a table"
  end
  fields = fields or {}
  local pos = type(fields.position) == "table" and fields.position or {}
  local ang = type(fields.angle) == "table" and fields.angle or {}
  local def = def_for(cls_name, cls_name)
  local class_id = fields.class_id
  if class_id == nil then
    class_id = fields.clsid
  end
  if class_id == nil and def ~= nil then
    class_id = def.clsid
  end
  local platform = fields.class_name
  if platform == nil and def ~= nil then
    platform = def.name
  end
  local o = {
    id = factory_object_id(fields.id),
    spawn_id = fields.spawn_id or 0,
    parent = fields.parent or 65535,
    section = fields.section or fields.section_name or "",
    clsid = fields.clsid,
    version = fields.version,
    name = fields.name or "",
    x = fields.x or pos.x,
    y = fields.y or pos.y,
    z = fields.z or pos.z,
    ax = fields.ax or ang.x,
    ay = fields.ay or ang.y,
    az = fields.az or ang.z,
    respawn_time = fields.respawn_time,
    flags = fields.flags,
    class_name = platform,
    class_id = class_id,
    script_class = fields.script_class,
  }
  local obj = make_instance(cls, instance_fields(o))
  local ok, err = pcall(function()
    local init = cls.__init
    if type(init) == "function" then
      init(obj, o.section)
    end
  end)
  if not ok then
    return nil, "gwe.classes.instantiate: " .. tostring(err)
  end
  return obj
end

-- Resolves the script class name for a registry class name, an 8-character
-- CLSID text (`class = AI_STL_S` from the configs), a numeric CLSID or a
-- script class name. `register` overrides come first, then the registry's
-- default `script_class` (`se_weapon`, ...), then a Lua class of that name.
local function script_for(key)
  local s = _registered[key]
  if s ~= nil then
    return s
  end
  local d = _defs_by_name[key] or _defs_by_text[key]
  if d ~= nil then
    if d.clsid ~= nil then
      s = _registered[tostring(d.clsid)]
      if s ~= nil then
        return s
      end
    end
    if type(d.clsid_texts) == "table" then
      for _, text in ipairs(d.clsid_texts) do
        s = _registered[text]
        if s ~= nil then
          return s
        end
      end
    end
    s = _registered[d.name]
    if s ~= nil then
      return s
    end
    if d.script_class ~= nil and d.script_class ~= "" then
      return d.script_class
    end
  end
  if _defined[key] ~= nil then
    return key
  end
  return nil
end

-- Section -> class lookup: exact section rule first, then the longest
-- matching prefix rule (added with `set_section_prefix`).
local function class_for_section(section)
  local lower = string.lower(section)
  local exact = _section_class[lower]
  if exact ~= nil then
    return exact
  end
  local best_len = 0
  local best = nil
  for prefix, class_name in pairs(_section_prefix) do
    if #prefix > best_len and string.sub(lower, 1, #prefix) == prefix then
      best_len = #prefix
      best = class_name
    end
  end
  return best
end

-- Factory from all.spawn / level.spawn: creates one Lua object per spawn
-- object whose section maps to a registered script class, calls
-- __init(section) and on_register() on it and returns the statistics table
-- { total, spawned, skipped, errors, by_class, skipped_by_class,
--   skipped_by_section, source, source_total, warnings, unregistered,
--   unregister_errors, error_messages, objects }. The call starts a new
-- generation: the objects of the previous published generation end their
-- lifecycle (`on_unregister`) before the new ones are published.
function classes.spawn_all(opts)
  if opts == nil then
    opts = {}
  end
  if type(opts) ~= "table" then
    return nil, "gwe.classes.spawn_all: opts must be a table"
  end
  local ok, got = pcall(classes._spawn_list, opts)
  if not ok then
    return nil, tostring(got)
  end
  if type(got) ~= "table" then
    return nil, "gwe.classes.spawn_all: spawn reader returned no data"
  end
  local stats = {
    source = got.source,
    source_root = got.source_root,
    source_format = got.format,
    source_total = got.count or 0,
    total = got.listed or 0,
    spawned = 0,
    skipped = 0,
    errors = 0,
    by_class = {},
    skipped_by_class = {},
    skipped_by_section = {},
    warnings = got.warnings or {},
    error_messages = {},
    unregister_errors = {},
    unregistered = 0,
    objects = {},
  }
  local objects = stats.objects
  for _, o in ipairs(got.objects or {}) do
    -- Explicit Lua rules (`set_section_class` / `set_section_prefix`) win over
    -- the config `class = ...`; otherwise the class comes from the configs:
    -- the registry class name (`o.class_name`) or the raw CLSID text.
    local mapped = class_for_section(o.section)
    if mapped == nil then
      mapped = o.class_name or o.class_text
    end
    local script_name = nil
    if mapped ~= nil then
      script_name = script_for(mapped)
    end
    local cls = script_name ~= nil and _defined[script_name] or nil
    if cls == nil then
      stats.skipped = stats.skipped + 1
      local key = mapped or o.section
      stats.skipped_by_class[key] = (stats.skipped_by_class[key] or 0) + 1
      stats.skipped_by_section[o.section] = (stats.skipped_by_section[o.section] or 0) + 1
    else
      if o.class_name == nil then
        o.class_name = mapped
      end
      if o.class_id == nil and mapped ~= nil then
        local d = def_for(mapped, script_name)
        if d ~= nil and d.clsid ~= nil then
          o.class_id = d.clsid
        end
      end
      o.script_class = script_name
      local obj = make_instance(cls, instance_fields(o))
      local okobj, err, phase, cleanup_err = run_init_and_register(obj, cls, o.section)
      if okobj then
        stats.spawned = stats.spawned + 1
        stats.by_class[script_name] = (stats.by_class[script_name] or 0) + 1
        objects[#objects + 1] = obj
      else
        if phase == "register" and cleanup_err ~= nil and #stats.error_messages < 8 then
          stats.error_messages[#stats.error_messages + 1] = tostring(cleanup_err)
        end
        stats.errors = stats.errors + 1
        stats.skipped = stats.skipped + 1
        stats.skipped_by_class[script_name] = (stats.skipped_by_class[script_name] or 0) + 1
        stats.skipped_by_section[o.section] = (stats.skipped_by_section[o.section] or 0) + 1
        if #stats.error_messages < 8 then
          stats.error_messages[#stats.error_messages + 1] = tostring(err)
        end
      end
    end
  end
  -- A new generation replaces the published one: release the previous objects
  -- (last registered first) before publishing the new list.
  local released, release_error = classes.destroy_all()
  stats.unregistered = released
  if release_error ~= nil then
    stats.unregister_errors[#stats.unregister_errors + 1] = tostring(release_error)
  end
  classes.objects = objects
  classes.last_stats = stats
  return stats
end

local function normalize_key(key)
  if type(key) == "number" then
    if key ~= key or key == math.huge or key == -math.huge or key % 1 ~= 0 then
      return nil
    end
    return tostring(key)
  end
  if type(key) == "string" and key ~= "" then
    return key
  end
  return nil
end

-- gwe.classes.register(class_name_or_clsid, script_class_name) -> true | nil, err
function classes.register(key, script_class)
  if normalize_key(key) == nil then
    return nil, "gwe.classes.register: expected a class name or integer clsid"
  end
  if type(script_class) ~= "string" or script_class == "" then
    return nil, "gwe.classes.register: expected a script class name"
  end
  local ok, res = pcall(classes._register, key, script_class)
  if not ok then
    return nil, tostring(res)
  end
  if type(res) ~= "table" then
    return nil, "gwe.classes.register: native registration failed"
  end
  _registered[res.key] = script_class
  if type(res.class_name) == "string" then
    _registered[res.class_name] = script_class
  end
  if res.clsid ~= nil then
    _registered[tostring(res.clsid)] = script_class
  end
  -- 8-character CLSID texts (`AI_STL_S`, `O_ACTOR`, ...) and the raw key.
  local norm = normalize_key(key)
  if norm ~= nil then
    _registered[norm] = script_class
  end
  if type(res.clsid_texts) == "table" then
    for _, text in ipairs(res.clsid_texts) do
      if type(text) == "string" then
        _registered[text] = script_class
      end
    end
  end
  return true
end

-- gwe.classes.set_section_class(section, class_name) -> true | nil, err
-- `class_name = false` removes a mapping.
function classes.set_section_class(section, class_name)
  if type(section) ~= "string" or section == "" then
    return nil, "gwe.classes.set_section_class: expected a non-empty section name"
  end
  if class_name ~= false and (type(class_name) ~= "string" or class_name == "") then
    return nil, "gwe.classes.set_section_class: expected a class name (or false to clear)"
  end
  local ok, res = pcall(classes._set_section_class, section, class_name)
  if not ok then
    return nil, tostring(res)
  end
  local key = string.lower(section)
  if class_name == false then
    _section_class[key] = nil
  else
    _section_class[key] = class_name
  end
  return true
end

-- gwe.classes.set_section_prefix(prefix, class_name) -> true | nil, err
-- Maps every section starting with `prefix` (ASCII case-insensitive) whose
-- exact section has no rule; the longest matching prefix wins.
function classes.set_section_prefix(prefix, class_name)
  if type(prefix) ~= "string" or prefix == "" then
    return nil, "gwe.classes.set_section_prefix: expected a non-empty prefix"
  end
  if class_name ~= false and (type(class_name) ~= "string" or class_name == "") then
    return nil, "gwe.classes.set_section_prefix: expected a class name (or false to clear)"
  end
  local key = string.lower(prefix)
  local ok, res = pcall(classes._set_section_class, key .. "*", class_name)
  if not ok then
    return nil, tostring(res)
  end
  if class_name == false then
    _section_prefix[key] = nil
  else
    _section_prefix[key] = class_name
  end
  return true
end

-- gwe.classes.resolve(class_name_or_clsid) -> script class name | nil

-- gwe.classes.resolve(class_name_or_clsid) -> script class name | nil
function classes.resolve(key)
  if normalize_key(key) == nil then
    return nil
  end
  local ok, res = pcall(classes._resolve, key)
  if ok and type(res) == "string" then
    return res
  end
  return nil
end

-- gwe.classes.registered() -> { { key = ..., script_class = ... }, ... }
function classes.registered()
  local ok, res = pcall(classes._registered)
  if ok and type(res) == "table" then
    return res
  end
  return {}
end

-- gwe.classes.count() -> number of registered class -> script class mappings
function classes.count()
  local ok, res = pcall(classes._registered_count)
  if ok and type(res) == "number" then
    return res
  end
  return 0
end

-- gwe.classes.is_a(class_name, base_name) -> bool | nil, err
function classes.is_a(name, base)
  if type(name) ~= "string" or type(base) ~= "string" then
    return nil, "gwe.classes.is_a: expected two class names"
  end
  local ok, res = pcall(classes._is_a, name, base)
  if not ok then
    return nil, tostring(res)
  end
  return res
end

local _registry_defs = {}

-- gwe.classes.registry() -> copy of the registry ClassDef list
function classes.registry()
  local copy = {}
  for i, d in ipairs(_registry_defs) do
    copy[i] = d
  end
  return copy
end

-- gwe.classes.registry_count() -> number of classes in the registry
function classes.registry_count()
  return #_registry_defs
end

-- Builds the cse_* prototype globals from the gwe-classes registry.
local function bootstrap_registry()
  local defs = classes._registry()
  if type(defs) ~= "table" then
    return
  end
  _registry_defs = defs
  for _, d in ipairs(defs) do
    if type(d.name) == "string" then
      _defs_by_name[d.name] = d
      if d.clsid ~= nil then
        -- Shared CLSIDs (`O_ACTOR` of the actor base and the MP subclass)
        -- keep the first class in registry order, like `by_clsid`.
        if _defs_by_clsid[d.clsid] == nil then
          _defs_by_clsid[d.clsid] = d
        end
      end
      if type(d.script_class) == "string" and d.script_class ~= "" then
        if _defs_by_script[d.script_class] == nil then
          _defs_by_script[d.script_class] = d
        end
      end
      if type(d.clsid_texts) == "table" then
        for _, text in ipairs(d.clsid_texts) do
          if type(text) == "string" and _defs_by_text[text] == nil then
            _defs_by_text[text] = d
          end
        end
      end
    end
  end
  local cse = {}
  for _, d in ipairs(defs) do
    local name = d.name
    if type(name) == "string" and string.sub(name, 1, 4) == "cse_" then
      local t = new_class_table()
      _is_class[t] = true
      _class_name[t] = name
      _inst_mt[t] = {
        __index = t,
        __tostring = function(o)
          return name .. "@" .. tostring(o.id or "?")
        end,
      }
      cse[name] = t
      _class_parent[t] = nil
    end
  end
  for name, t in pairs(cse) do
    local d = _defs_by_name[name]
    local pname = d ~= nil and d.parent or nil
    if type(pname) == "string" and cse[pname] ~= nil then
      _class_parent[t] = cse[pname]
    end
  end
  local defaults = {
    __init = function(self, section)
      if section ~= nil then
        self._section_name = section
      end
      self._initialized = true
    end,
    section_name = function(self)
      return self._section_name
    end,
    on_register = function(self)
      self._registered = true
    end,
    on_unregister = function(self)
      self._registered = false
    end,
    update = function(self) end,
    name = function(self)
      return self.m_name
    end,
    -- Numeric CLSID of the instance: `class_id` (the resolved class, the
    -- canonical member), or a legacy numeric `clsid` field when one was passed
    -- to the factory. Never returns the method itself.
    clsid = function(self)
      local value = rawget(self, "class_id")
      if value ~= nil then
        return value
      end
      value = rawget(self, "clsid")
      if type(value) == "number" then
        return value
      end
      return nil
    end,
    position = function(self)
      return self.position
    end,
    spawn_ini = function(self)
      return nil
    end,
  }
  for name, t in pairs(cse) do
    if _class_parent[t] == nil then
      for k, fn in pairs(defaults) do
        if rawget(t, k) == nil then
          rawset(t, k, fn)
        end
      end
    end
  end
  for name, t in pairs(cse) do
    _G[name] = t
  end
  classes.cse = cse
end


-- Snapshot method tables and class registrations. Redeclaration clears a
-- class in place, so restoring just the name would still expose new methods.
function classes._checkpoint()
  local function copy(t)
    local result = {}
    for k, v in pairs(t) do result[k] = v end
    return result
  end
  local defined, fields, methods = copy(_defined), {}, {}
  local types, names = copy(_is_class), copy(_class_name)
  local parents, instances = copy(_class_parent), copy(_inst_mt)
  for _, cls in pairs(defined) do
    fields[cls] = copy(cls)
    if _methods[cls] then methods[cls] = copy(_methods[cls]) end
  end
  local sections, prefixes, registrations = copy(_section_class), copy(_section_prefix), copy(_registered)
  return function()
    for name, cls in pairs(_defined) do
      if not defined[name] then
        if rawget(_G, name) == cls then rawset(_G, name, nil) end
      end
    end
    for name, cls in pairs(defined) do
      for key in pairs(cls) do rawset(cls, key, nil) end
      for key, value in pairs(fields[cls]) do rawset(cls, key, value) end
      rawset(_G, name, cls)
    end
    -- The old generation may run on_unload and then be restored again on
    -- failure. Never hand it the checkpoint tables themselves.
    _defined, _methods = copy(defined), {}
    for cls, entries in pairs(methods) do _methods[cls] = copy(entries) end
    _is_class, _class_name = copy(types), copy(names)
    _class_parent, _inst_mt = copy(parents), copy(instances)
    _section_class, _section_prefix, _registered = copy(sections), copy(prefixes), copy(registrations)
  end
end

-- Drops every live object of `module` in reverse creation order
-- (`on_unregister`) and removes them from the published generation. Called on
-- module unload through the `gwe.events._drop_module` wrapper below and on a
-- failed module chunk load.
function classes._drop_module(module)
  if type(module) ~= "string" or module == "" then
    return 0
  end
  if _reload_old[module] ~= nil then
    -- Hot reload in progress: the old and new generations are retired by
    -- `_finish_module_reload` after the VM swap.
    return 0
  end
  local list = _module_live[module]
  _module_live[module] = nil
  if type(list) ~= "table" or #list == 0 then
    return 0
  end
  local dropped = 0
  for i = #list, 1, -1 do
    local obj = list[i]
    _owner[obj] = nil
    classes._unregister(obj)
    dropped = dropped + 1
  end
  unpublish(list)
  return dropped
end

-- Starts a hot-reload cycle: the module's current generation is stashed and
-- objects created by the new version go into a fresh list. `_finish_module_reload`
-- commits (retires the old generation) or rolls back (retires the new one).
function classes._begin_module_reload(module)
  if type(module) ~= "string" or module == "" then
    return false
  end
  _reload_old[module] = _module_live[module] or {}
  _module_live[module] = {}
  return true
end

function classes._finish_module_reload(module, commit)
  if type(module) ~= "string" or module == "" then
    return 0, nil
  end
  local old = _reload_old[module]
  if old == nil then
    return 0, nil
  end
  _reload_old[module] = nil
  local new = _module_live[module] or {}
  local retire = commit and old or new
  if commit then
    _module_live[module] = new
  else
    _module_live[module] = old
  end
  local dropped = 0
  local first_error = nil
  for i = #retire, 1, -1 do
    local ok, err = classes._unregister(retire[i])
    if not ok and first_error == nil then
      first_error = err
    end
    dropped = dropped + 1
  end
  unpublish(retire)
  return dropped, first_error
end

-- Hook into the VM's module cleanup (`gwe.events._drop_module` runs on module
-- unload and hot reload): objects of the module end their lifecycle with
-- `on_unregister` in reverse registration order.
if type(gwe.events) == "table" and type(gwe.events._drop_module) == "function" then
  local previous_drop = gwe.events._drop_module
  gwe.events._drop_module = function(module)
    local dropped = previous_drop(module)
    classes._drop_module(module)
    return dropped
  end
end
bootstrap_registry()
"##;
