//! Lua sources of the X-Ray-compatible loader surface installed when a
//! [`crate::ScriptFs`] is attached to the VM.
//!
//! * [`PACKAGE_PRELUDE`] — `Standard` sandbox: VFS-only `package`, `require`,
//!   `dofile`, `loadfile` (no real file system, no process spawning).
//! * [`PACKAGE_TRUSTED_PRELUDE`] — `Trusted` sandbox: the stdlib `package` /
//!   `require` / `io` stay untouched, a VFS searcher is inserted into
//!   `package.loaders` at position 2 (the same place the X-Ray engine puts its
//!   `gw_vfs_require_loader`, `script_engine.cpp:1095-1120`).
//! * [`IO_PRELUDE`] — `Standard` sandbox: VFS-backed `io` library
//!   (`io.open` / `read` / `write` / `lines` / `seek` / `close` / `flush` /
//!   `type`, `io.lines`, `io.input` / `io.output`, `io.stdout` / `io.stderr` /
//!   `io.stdin`).

/// `package` / `require` / `dofile` / `loadfile` over the VFS (`Standard` sandbox).
pub(crate) const PACKAGE_PRELUDE: &str = r##"
-- VFS-backed package/require/dofile/loadfile (plan 49, W0).
local fs_read = __gwe_script_fs_read

package = {}
package.loaded = {}
package.preload = {}
package.path = "scripts/?/main.lua;scripts/?.lua;scripts/?.script;?/main.lua;?.lua;?.script"
package.config = "/\n;\n?\n!\n-\n"
package.loaders = {}
package.searchers = package.loaders

local optional = __gwe_optional_module
local require_marked = __gwe_script_require_namespace
local loading = {}

local function substitute(template, name)
  local relative = string.gsub(name, "%.", "/")
  local out = {}
  local index = 1
  while true do
    local start_pos, end_pos = string.find(template, "?", index, true)
    if not start_pos then
      out[#out + 1] = string.sub(template, index)
      break
    end
    out[#out + 1] = string.sub(template, index, start_pos - 1)
    out[#out + 1] = relative
    index = end_pos + 1
  end
  return table.concat(out)
end

local function load_module_chunk(name)
  local tried = {}
  for template in string.gmatch(package.path, "[^;]+") do
    local path = substitute(template, name)
    local source = fs_read(path)
    if source ~= nil then
      local chunk, cerr = loadstring(source, "@" .. path)
      if chunk == nil then
        error(
          "error loading module '" .. name .. "' from '" .. path .. "':\n\t" .. tostring(cerr),
          0
        )
      end
      return chunk, path
    end
    tried[#tried + 1] = "\n\tno file '" .. path .. "'"
  end
  return nil, table.concat(tried)
end

local function require_module(name)
  if type(name) ~= "string" then
    error("bad argument #1 to 'require' (string expected, got " .. type(name) .. ")", 2)
  end
  local loaded = package.loaded[name]
  if loaded ~= nil and loaded ~= false then
    return loaded
  end
  if loading[name] then
    error("require: circular dependency while loading module '" .. name .. "'", 2)
  end
  loading[name] = true
  local ok, value, skipped = pcall(function()
    local preload = package.preload[name]
    if preload ~= nil then
      local result = preload(name)
      if result == optional then
        return nil, true
      end
      if result ~= nil then
        return result, false
      end
    end
    -- A root script the layout manifest classifies (migrated GW layout,
    -- `scripts/gwe_layout.txt`): loaded with X-Ray namespace/global semantics.
    -- `nil` here means "not classified" — the ordinary module search below.
    if require_marked ~= nil then
      local marked = require_marked(name)
      if marked ~= nil then
        return marked, false
      end
    end
    local chunk, where = load_module_chunk(name)
    if chunk == nil then
      error("module '" .. name .. "' not found:" .. tostring(where), 0)
    end
    return chunk(name), false
  end)
  loading[name] = nil
  if not ok then
    error(value, 0)
  end
  if skipped then
    return nil
  end
  if value == nil then
    value = true
  end
  package.loaded[name] = value
  return value
end

require = require_module

function dofile(path)
  if type(path) ~= "string" then
    error("bad argument #1 to 'dofile' (string expected, got " .. type(path) .. ")", 2)
  end
  local source, err = fs_read(path)
  if source == nil then
    error("cannot open " .. path .. ": " .. tostring(err), 2)
  end
  local chunk, cerr = loadstring(source, "@" .. path)
  if chunk == nil then
    error(cerr, 2)
  end
  return chunk()
end

function loadfile(path, mode, env)
  if path == nil then
    return nil, "loadfile: reading standard input is not available in GWE"
  end
  if type(path) ~= "string" then
    return nil, "bad argument #1 to 'loadfile' (string expected, got " .. type(path) .. ")"
  end
  local source, err = fs_read(path)
  if source == nil then
    return nil, "cannot open " .. path .. ": " .. tostring(err)
  end
  local chunk, cerr = loadstring(source, "@" .. path)
  if chunk == nil then
    return nil, cerr
  end
  if env ~= nil then
    setfenv(chunk, env)
  end
  return chunk
end
"##;

/// VFS searcher for the stdlib `package` of the `Trusted` sandbox.
pub(crate) const PACKAGE_TRUSTED_PRELUDE: &str = r##"
-- Trusted sandbox: keep the stdlib package/require/io, add the VFS searcher.
if type(package) == "table" and type(package.loaders) == "table" then
  local fs_read = __gwe_script_fs_read
  local require_marked = __gwe_script_require_namespace
  local function vfs_searcher(name)
    if type(name) ~= "string" or string.find(name, "[/\\:]") then
      return "\n\tno game file for module '" .. tostring(name) .. "'"
    end
    -- A root script classified by the layout manifest (`scripts/gwe_layout.txt`)
    -- loads with X-Ray namespace/global semantics; the searcher returns its loader.
    if require_marked ~= nil then
      local marked = require_marked(name)
      if marked ~= nil then
        return function() return marked end
      end
    end
    local relative = string.gsub(name, "%.", "/")
    local candidates = {
      "scripts/" .. relative .. ".script",
      "scripts/" .. relative .. ".lua",
      "scripts/" .. relative .. "/main.lua",
      relative .. ".script",
      relative .. ".lua",
      relative .. "/main.lua",
    }
    local tried = {}
    for i = 1, #candidates do
      local path = candidates[i]
      local source = fs_read(path)
      if source ~= nil then
        local chunk, cerr = loadstring(source, "@" .. path)
        if chunk == nil then
          error(
            "error loading module '" .. name .. "' from '" .. path .. "':\n\t" .. tostring(cerr),
            0
          )
        end
        return chunk
      end
      tried[#tried + 1] = "\n\tno file '" .. path .. "'"
    end
    return table.concat(tried)
  end
  table.insert(package.loaders, 2, vfs_searcher)
end
"##;
/// VFS-backed `io` library (`Standard` sandbox).
pub(crate) const IO_PRELUDE: &str = r##"
-- VFS-backed io library (plan 49, W0). Writes are restricted to the writable
-- area of the attached ScriptFs (`appdata/...`), sizes are limited there too.
local fs_read = __gwe_script_fs_read
local fs_write = __gwe_script_fs_write
local fs_exists = __gwe_script_fs_exists
local fs_writable = __gwe_script_fs_writable
local log_write = __gwe_script_log_write

local file_methods = {}
local file_mt = {
  __index = file_methods,
  __tostring = function(self)
    if self._closed then
      return "file (closed)"
    end
    return "file (" .. tostring(self._path or self._stream or "?") .. ")"
  end,
}

io = {}

local function closed_error()
  error("attempt to use a closed file", 2)
end

local function check_open(self)
  if type(self) ~= "table" or getmetatable(self) ~= file_mt then
    error("bad argument #1 (FILE* expected, got " .. type(self) .. ")", 3)
  end
  if self._closed then
    closed_error()
  end
end

local function new_file(fields)
  local self = fields
  self._closed = false
  self._pos = self._pos or 1
  self._data = self._data or ""
  return setmetatable(self, file_mt)
end

local function open(path, mode)
  if type(path) ~= "string" then
    return nil, "bad argument #1 to 'open' (string expected, got " .. type(path) .. ")"
  end
  mode = mode or "r"
  if type(mode) ~= "string" then
    return nil, "bad argument #2 to 'open' (string expected, got " .. type(mode) .. ")"
  end
  local base = string.gsub(mode, "b", "")
  local readable = base == "r" or base == "r+" or base == "w+" or base == "a+"
  local writable = base == "w" or base == "w+" or base == "a" or base == "a+" or base == "r+"
  local truncate = base == "w" or base == "w+"
  local append = base == "a" or base == "a+"
  if not readable and not writable then
    return nil, "bad argument #2 to 'open' (invalid mode '" .. mode .. "')"
  end
  if writable and fs_writable(path) ~= true then
    return nil, tostring(path) .. ": writes are not allowed here (only the appdata area is writable)"
  end
  local content = ""
  if not truncate then
    local data, err = fs_read(path)
    if data ~= nil then
      content = data
    elseif base == "r" or base == "r+" then
      return nil, tostring(path) .. ": " .. tostring(err)
    end
  end
  local pos = append and (#content + 1) or 1
  return new_file({
    _path = path,
    _mode = mode,
    _readable = readable,
    _writable = writable,
    _data = content,
    _pos = pos,
    _dirty = truncate or append,
  })
end

function file_methods:read(...)
  check_open(self)
  if not self._readable then
    return nil, "file is not open for reading"
  end
  local formats = { ... }
  if #formats == 0 then
    formats = { "*l" }
  end
  local out = {}
  for i = 1, #formats do
    local format = formats[i]
    local value = nil
    if format == "*a" or format == "a" then
      value = string.sub(self._data, self._pos)
      self._pos = #self._data + 1
    elseif format == "*l" or format == "l" or format == "*L" or format == "L" then
      if self._pos <= #self._data then
        local nl = string.find(self._data, "\n", self._pos, true)
        local stop = nl and (nl - 1) or #self._data
        value = string.sub(self._data, self._pos, stop)
        if (format == "*L" or format == "L") and nl then
          value = value .. "\n"
        end
        self._pos = nl and (nl + 1) or (#self._data + 1)
      end
    elseif format == "*n" or format == "n" then
      local rest = string.sub(self._data, self._pos)
      local matched = string.match(rest, "^%s*[-+]?%d*%.?%d+")
      if matched ~= nil and tonumber(matched) ~= nil then
        value = tonumber(matched)
        self._pos = self._pos + #matched
      end
    elseif type(format) == "number" then
      if format == 0 then
        if self._pos <= #self._data then
          value = ""
        end
      else
        local chunk = string.sub(self._data, self._pos, self._pos + format - 1)
        if #chunk > 0 then
          value = chunk
          self._pos = self._pos + #chunk
        end
      end
    else
      error("bad argument #" .. tostring(i + 1) .. " to 'read' (invalid format)", 2)
    end
    if value == nil then
      if #out == 0 then
        return nil
      end
      return unpack(out)
    end
    out[#out + 1] = value
  end
  return unpack(out)
end

local function write_stream(self, text)
  if self._stream == "stdout" then
    log_write("stdout", text)
  elseif self._stream == "stderr" then
    log_write("stderr", text)
  end
end

function file_methods:write(...)
  check_open(self)
  if not self._writable then
    return nil, "file is not open for writing"
  end
  for i = 1, select("#", ...) do
    local value = select(i, ...)
    local text
    if type(value) == "number" then
      text = tostring(value)
    elseif type(value) == "string" then
      text = value
    else
      return nil, "bad argument #" .. tostring(i + 1) .. " to 'write' (string expected)"
    end
    if self._stream ~= nil then
      write_stream(self, text)
    else
      local head = string.sub(self._data, 1, self._pos - 1)
      local tail = string.sub(self._data, self._pos + #text)
      self._data = head .. text .. tail
      self._pos = self._pos + #text
      self._dirty = true
    end
  end
  return self
end

function file_methods:flush()
  check_open(self)
  if self._stream ~= nil or not self._dirty then
    return true
  end
  local ok, err = fs_write(self._path, self._data, false)
  if not ok then
    return nil, tostring(err)
  end
  self._dirty = false
  return true
end

function file_methods:close()
  check_open(self)
  if self._stream ~= nil then
    self._closed = true
    return true
  end
  local ok, err = self:flush()
  self._closed = true
  if not ok then
    return nil, err
  end
  return true
end

function file_methods:seek(whence, offset)
  check_open(self)
  whence = whence or "cur"
  offset = offset or 0
  local base
  if whence == "set" then
    base = 1
  elseif whence == "cur" then
    base = self._pos
  elseif whence == "end" then
    base = #self._data + 1
  else
    error("bad argument #1 to 'seek' (invalid option '" .. tostring(whence) .. "')", 2)
  end
  local pos = base + offset
  if pos < 1 then
    return nil, "seek: invalid offset"
  end
  self._pos = pos
  return pos - 1
end

function file_methods:lines(...)
  check_open(self)
  local formats = { ... }
  return function()
    if #formats == 0 then
      return self:read("*l")
    end
    return self:read(unpack(formats))
  end
end

function file_methods:setvbuf()
  return true
end

io.stdout = new_file({ _stream = "stdout", _path = "<stdout>", _writable = true })
io.stderr = new_file({ _stream = "stderr", _path = "<stderr>", _writable = true })
io.stdin = new_file({ _path = "<stdin>", _readable = true, _data = "" })

local default_input = io.stdin
local default_output = io.stdout

function io.open(path, mode)
  return open(path, mode)
end

function io.type(object)
  if type(object) ~= "table" or getmetatable(object) ~= file_mt then
    return nil
  end
  if object._closed then
    return "closed file"
  end
  return "file"
end

function io.input(file)
  if file == nil then
    return default_input
  end
  if type(file) == "string" then
    local handle, err = open(file, "r")
    if handle == nil then
      error(err, 2)
    end
    default_input = handle
  elseif type(file) == "table" and getmetatable(file) == file_mt then
    default_input = file
  else
    error("bad argument #1 to 'input' (string or FILE* expected)", 2)
  end
  return default_input
end

function io.output(file)
  if file == nil then
    return default_output
  end
  if type(file) == "string" then
    local handle, err = open(file, "w")
    if handle == nil then
      error(err, 2)
    end
    default_output = handle
  elseif type(file) == "table" and getmetatable(file) == file_mt then
    default_output = file
  else
    error("bad argument #1 to 'output' (string or FILE* expected)", 2)
  end
  return default_output
end

function io.read(...)
  return default_input:read(...)
end

function io.write(...)
  return default_output:write(...)
end

function io.flush()
  return default_output:flush()
end

function io.close(file)
  if file == nil then
    file = default_output
  end
  if type(file) ~= "table" or getmetatable(file) ~= file_mt then
    error("bad argument #1 to 'close' (FILE* expected)", 2)
  end
  return file:close()
end

function io.lines(path, ...)
  if path == nil then
    return default_input:lines(...)
  end
  local handle, err = open(path, "r")
  if handle == nil then
    error(err, 2)
  end
  local formats = { ... }
  local function iterator()
    if handle._closed then
      return nil
    end
    local values
    if #formats == 0 then
      values = { handle:read("*l") }
    else
      values = { handle:read(unpack(formats)) }
    end
    if values[1] == nil then
      handle:close()
      return nil
    end
    return unpack(values)
  end
  return iterator
end

function io.popen()
  return nil, "io.popen is not available in GWE (scripts cannot spawn processes)"
end

function io.tmpfile()
  return nil, "io.tmpfile is not available in GWE (no temporary file area)"
end

io.exists = function(path)
  if type(path) ~= "string" then
    return false
  end
  return fs_exists(path) == true
end
"##;