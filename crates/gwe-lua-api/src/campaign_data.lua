-- VM-local campaign data. Do not retain userdata across world replacement.
local values, persistent = {}, {}
local function scalar(v)
  return type(v) == "boolean" or type(v) == "string" or
    (type(v) == "number" and v == v and math.abs(v) < math.huge)
end

local function copy(v)
  if scalar(v) then return v end
  if type(v) ~= "table" or getmetatable(v) then return nil end
  local result, count = {}, 0
  for i, item in next, v do
    if type(i) ~= "number" or i < 1 or i > 65536 or i % 1 ~= 0 or not scalar(item) then return nil end
    result[i], count = item, count + 1
  end
  for i = 1, count do if result[i] == nil then return nil end end
  return result
end

data_bus = {}
function data_bus.has(key) return values[key] ~= nil end
function data_bus.erase(key)
  if not data_bus.has(key) then return false end
  values[key], persistent[key] = nil, nil
  return true
end
function data_bus.get(key, default)
  if not data_bus.has(key) then return default end
  return copy(values[key])
end
function data_bus.set(key, value, save)
  if type(key) ~= "string" or key == "" then return false end
  if value == nil then return data_bus.erase(key) end
  local item = copy(value)
  if item == nil then return false end
  values[key] = item
  if save == true then persistent[key] = true end
  return true
end
function data_bus.keys(prefix)
  local result = {}
  for key in pairs(values) do
    if not prefix or key:sub(1, #prefix) == prefix then result[#result+1] = key end
  end
  table.sort(result)
  return result
end
function data_bus._snapshot()
  local out = {}
  for k in pairs(persistent) do out[k] = copy(values[k]) end
  return out
end
function data_bus._restore(saved)
  local restored, flags = {}, {}
  for k, v in pairs(saved or {}) do
    local item = copy(v)
    assert(type(k) == "string" and k ~= "" and item ~= nil, "invalid saved data_bus entry")
    restored[k], flags[k] = item, true
  end
  values, persistent = restored, flags
end
