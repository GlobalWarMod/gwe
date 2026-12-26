//! Lua source of the `ini_file` class, `system_ini()` / `game_ini()` /
//! `openxray_ini()` / `create_ini_file`, the `reload_*` entry points and the
//! `gwe.configs.*` facade (evaluated right after `SHIM_PRELUDE`).

pub(crate) const INI_PRELUDE: &str = r##"
-- X-Ray ini_file / system_ini compatibility layer (plan 50 §4, W1).
local ini_native = __gwe_ini_call

local function ini_log(message)
  if gwe and gwe.log then gwe.log(message) end
end

local function ini_handle(self)
  local handle = rawget(self, "__gwe_ini")
  if handle == nil then
    error("ini_file: the handle is not open", 3)
  end
  return handle
end

-- The class table: `_g.script` adds `r_string_ex`/`r_bool_ex`/`r_float_ex`/
-- `r_line_ex` to it (`function ini_file.r_string_ex(ini, s, k, def)`), the
-- instances find them through `__index`.
ini_file = {}

local function ini_read(self, op, ...)
  return ini_native(ini_handle(self), op, ...)
end

local function ini_write(self, op, ...)
  return ini_native(ini_handle(self), op, ...)
end

function ini_file:section_exist(section) return ini_read(self, "section_exist", section) end
function ini_file:line_exist(section, key) return ini_read(self, "line_exist", section, key) end
function ini_file:line_count(section) return ini_read(self, "line_count", section) end
function ini_file:section_count() return ini_read(self, "section_count") end
function ini_file:fname() return ini_read(self, "fname") end

function ini_file:r_string(section, key) return ini_read(self, "r_string", section, key) end
function ini_file:r_float(section, key) return ini_read(self, "r_float", section, key) end
function ini_file:r_s32(section, key) return ini_read(self, "r_int", section, key) end
function ini_file:r_u32(section, key) return ini_read(self, "r_int", section, key) end
function ini_file:r_bool(section, key) return ini_read(self, "r_bool", section, key) == true end
function ini_file:r_clsid() return nil end
function ini_file:r_token() return nil end
function ini_file:r_string_wb(section, key) return ini_read(self, "r_string", section, key) end
function ini_file:r_string_wq(section, key)
  local value = ini_read(self, "r_string", section, key)
  if type(value) ~= "string" then return value end
  local stripped = string.match(value, '^"(.*)"$')
  return stripped or value
end
function ini_file:r_vector(section, key)
  local v = ini_read(self, "r_vector", section, key)
  if v == nil then return nil end
  return vector(v[1], v[2], v[3])
end
function ini_file:r_color(section, key)
  local value = ini_read(self, "r_string", section, key)
  if value == nil then return nil end
  local n = tonumber(value) or tonumber(string.match(value, "%d+"))
  return n
end
-- `local res, name, value = ini:r_line(section, index, "", "")` (index from 0)
function ini_file:r_line(section, index)
  local line = ini_read(self, "r_line", section, tonumber(index) or -1)
  if line == nil then return false, "", "" end
  return true, line[1], line[2]
end
function ini_file:section_for_each(fn)
  local names = ini_read(self, "sections")
  for i = 1, #names do
    fn(names[i])
  end
end

-- Writes (`set_readonly(false)` first, as `ini_file_ex(fname, true)` does).
function ini_file:w_string(section, key, value)
  return ini_write(self, "w_string", section, key, value == nil and "" or tostring(value))
end
function ini_file:w_bool(section, key, value)
  return self:w_string(section, key, value and "on" or "off")
end
function ini_file:w_float(section, key, value)
  return self:w_string(section, key, string.format("%.6f", tonumber(value) or 0))
end
function ini_file:w_s32(section, key, value)
  return self:w_string(section, key, string.format("%d", math.floor(tonumber(value) or 0)))
end
function ini_file:w_u32(section, key, value) return self:w_s32(section, key, value) end
function ini_file:w_s16(section, key, value) return self:w_s32(section, key, value) end
function ini_file:w_u16(section, key, value) return self:w_s32(section, key, value) end
function ini_file:w_s8(section, key, value) return self:w_s32(section, key, value) end
function ini_file:w_u8(section, key, value) return self:w_s32(section, key, value) end
function ini_file:w_s64(section, key, value) return self:w_s32(section, key, value) end
function ini_file:w_u64(section, key, value) return self:w_s32(section, key, value) end
function ini_file:w_vector(section, key, value)
  local x = tonumber(value.x or value[1]) or 0
  local y = tonumber(value.y or value[2]) or 0
  local z = tonumber(value.z or value[3]) or 0
  return self:w_string(section, key, string.format("%f,%f,%f", x, y, z))
end
function ini_file:w_fvector3(section, key, value) return self:w_vector(section, key, value) end
function ini_file:w_fvector2(section, key, value)
  local x = tonumber(value.x or value[1]) or 0
  local y = tonumber(value.y or value[2]) or 0
  return self:w_string(section, key, string.format("%f,%f", x, y))
end
function ini_file:w_fvector4(section, key, value)
  local x = tonumber(value.x or value[1]) or 0
  local y = tonumber(value.y or value[2]) or 0
  local z = tonumber(value.z or value[3]) or 0
  local w = tonumber(value.w or value[4]) or 0
  return self:w_string(section, key, string.format("%f,%f,%f,%f", x, y, z, w))
end
function ini_file:w_color(section, key, value)
  local n = tonumber(value) or 0
  local r = math.floor(n / 0x1000000) % 256
  local g = math.floor(n / 0x10000) % 256
  local b = math.floor(n / 0x100) % 256
  local a = n % 256
  return self:w_string(section, key, string.format("%d,%d,%d,%d", r, g, b, a))
end
function ini_file:remove_line(section, key) return ini_write(self, "remove_line", section, key) end
function ini_file:truncate() return ini_write(self, "truncate") end
function ini_file:truncate_section(section) return ini_write(self, "truncate_section", section) end
function ini_file:add_section(section) return ini_write(self, "add_section", section) end
function ini_file:set_readonly(readonly) return ini_write(self, "set_readonly", readonly and true or false) end
function ini_file:is_readonly() return ini_read(self, "is_readonly") end
function ini_file:save_at_end(value) return ini_write(self, "save_at_end", value and true or false) end
function ini_file:set_override_names(value)
  return ini_write(self, "set_override_names", value and true or false)
end

local function ini_report(result, what)
  if type(result) == "table" and result[1] == true then
    return true
  end
  local message = type(result) == "table" and tostring(result[2]) or "unknown error"
  ini_log("WARNING: ini_file:" .. what .. " failed: " .. message)
  return nil, message
end

function ini_file:save() return ini_report(ini_write(self, "save"), "save") end
function ini_file:save_as(path) return ini_report(ini_write(self, "save_as", tostring(path)), "save_as") end
function ini_file:save_as_direct(path)
  return ini_report(ini_write(self, "save_as_direct", tostring(path)), "save_as_direct")
end
function ini_file:reload() return ini_report(ini_write(self, "reload"), "reload") end

local ini_mt = { __index = ini_file }

local function ini_new(handle, fname)
  return setmetatable({ __gwe_ini = handle, __gwe_fname = fname }, ini_mt)
end

setmetatable(ini_file, {
  __call = function(_, a, b)
    local path
    if b ~= nil then
      path = __gwe_fs_update_path(tostring(a or ""), tostring(b))
    else
      path = tostring(a or "")
    end
    return ini_new(__gwe_ini_open(path), path)
  end,
})

function create_ini_file(text)
  return ini_new(__gwe_ini_from_string(tostring(text)), "")
end

local system_ini_object = nil
local game_ini_object = nil
local openxray_ini_object = nil

function system_ini()
  if system_ini_object == nil then
    system_ini_object = ini_file("system.ltx")
  end
  return system_ini_object
end

function game_ini()
  if game_ini_object == nil then
    game_ini_object = ini_file("game.ltx")
  end
  return game_ini_object
end

function openxray_ini()
  if openxray_ini_object == nil then
    openxray_ini_object = ini_file("openxray.ltx")
  end
  return openxray_ini_object
end

function reload_system_ini()
  local object = system_ini()
  ini_write(object, "reload")
  return object
end

function reload_faction_editor_config()
  __gwe_ini_invalidate("configs/faction_editor_config.ltx")
  return ini_file("faction_editor_config.ltx")
end

-- `gwe.configs.*`: LTX access over the same cache (docs/lua_api.md) ---------
gwe.configs = gwe.configs or {}
function gwe.configs.system() return system_ini() end
function gwe.configs.open(path) return ini_file(path) end
function gwe.configs.from_string(text) return create_ini_file(text) end
function gwe.configs.read(path, section, key)
  local ini = ini_file(path)
  if not (ini:section_exist(section) and ini:line_exist(section, key)) then
    return nil
  end
  return ini:r_string(section, key)
end
function gwe.configs.section(path, section)
  local ini = ini_file(path)
  if not ini:section_exist(section) then
    return nil
  end
  local values = {}
  for i = 0, ini:line_count(section) - 1 do
    local _, key, value = ini:r_line(section, i, "", "")
    values[key] = value
  end
  return values
end
function gwe.configs.sections(path)
  local ini = ini_file(path)
  local names = {}
  ini:section_for_each(function(name) names[#names + 1] = name end)
  return names
end
function gwe.configs.invalidate(path)
  if path == nil then
    return __gwe_ini_invalidate(nil)
  end
  return __gwe_ini_invalidate(tostring(path))
end

local config_handles = {}
local function config_writable(path)
  local ini = config_handles[path]
  if ini == nil then
    ini = ini_file(path)
    ini:set_readonly(false)
    config_handles[path] = ini
  end
  return ini
end
function gwe.configs.write(path, section, key, value)
  return config_writable(path):w_string(section, key, value)
end
function gwe.configs.save(path)
  return config_writable(path):save()
end
"##;
