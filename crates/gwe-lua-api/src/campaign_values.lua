-- X-Ray values needed by the campaign script loader and local serializers.
local clock_us = assert(__gwe_xray_time_us, "profile_timer requires a monotonic clock")
local timer = {}
timer.__index = timer

function profile_timer(other)
  assert(other == nil or getmetatable(other) == timer, "expected a profile_timer")
  return setmetatable({
    elapsed = other and other.elapsed or 0,
    depth = other and other.depth or 0,
    started = other and other.started,
  }, timer)
end

function timer:start()
  if self.depth == 0 then self.started = clock_us() end
  self.depth = self.depth + 1
end

function timer:stop()
  if self.depth == 0 then return end
  self.depth = self.depth - 1
  if self.depth == 0 then
    self.elapsed = self.elapsed + math.max(0, clock_us() - self.started)
    self.started = nil
  end
end

function timer:time() return self.elapsed end
function timer.__tostring(self) return tostring(self:time()) end
function timer.__lt(a, b) return a.elapsed < b.elapsed end
function timer.__add(a, b)
  local result = profile_timer()
  result.elapsed = a.elapsed + b.elapsed
  return result
end

local packet = {}
packet.__index = packet
local packet_limit = 74 * 1024
-- LuaJIT numbers represent every integer of magnitude below this exactly.
local integer_limit = 2 ^ 53

function net_packet()
  return setmetatable({ bytes = "", cursor = 0 }, packet)
end

local function append(self, bytes)
  assert(#self.bytes + #bytes < packet_limit, "net_packet capacity exceeded")
  self.bytes = self.bytes .. bytes
end

local function encode_int(value, size)
  assert(type(value) == "number" and value % 1 == 0 and math.abs(value) < integer_limit,
    "net_packet requires an exactly representable integer")
  local bytes = {}
  for i = 1, size do
    bytes[i] = string.char(value % 256)
    value = math.floor(value / 256)
  end
  return table.concat(bytes)
end

local function decode_int(bytes, signed)
  local value = 0
  if signed and bytes:byte(#bytes) >= 128 then value = -1 end
  for i = #bytes, 1, -1 do
    value = value * 256 + bytes:byte(i)
  end
  assert(math.abs(value) < integer_limit, "net_packet integer is outside Lua's exact range")
  return value
end

local function peek(self, size)
  assert(self.cursor + size <= #self.bytes, "net_packet read past end")
  return self.bytes:sub(self.cursor + 1, self.cursor + size)
end

for name, size in pairs({ u8 = 1, s8 = 1, u16 = 2, s16 = 2, u32 = 4, s32 = 4, u64 = 8, s64 = 8 }) do
  local signed = name:sub(1, 1) == "s"
  packet["w_" .. name] = function(self, value)
    assert(size ~= 8 or signed or value >= 0, "net_packet u64 requires an unsigned integer")
    append(self, encode_int(value, size))
  end
  packet["r_" .. name] = function(self)
    local value = decode_int(peek(self, size), signed)
    self.cursor = self.cursor + size
    return value
  end
end

function packet:w_begin(kind)
  self.bytes = encode_int(kind, 2)
  self.cursor = 0
end

function packet:r_begin()
  assert(#self.bytes >= 2, "net_packet has no message header")
  local kind = decode_int(self.bytes:sub(1, 2), false)
  self.cursor = 2
  -- A locally constructed packet has no receive timestamp.
  return 0, kind
end

function packet:w_tell() return #self.bytes end
function packet:r_tell() return self.cursor end
function packet:r_elapsed() return #self.bytes - self.cursor end
function packet:r_eof() return self.cursor == #self.bytes end
function packet:r_seek(position)
  assert(position % 1 == 0 and position >= 0 and position <= #self.bytes,
    "net_packet read position is outside the packet")
  self.cursor = position
end
function packet:r_advance(size)
  assert(size >= 0, "net_packet advance must be nonnegative")
  self:r_seek(self.cursor + size)
end

function packet:w_bool(value)
  assert(type(value) == "boolean", "net_packet requires a boolean")
  self:w_u8(value and 1 or 0)
end
function packet:r_bool() return self:r_u8() ~= 0 end

function packet:w_stringZ(value)
  local ending = value:find("\0", 1, true)
  if ending then value = value:sub(1, ending - 1) end
  append(self, value .. "\0")
end

function packet:r_stringZ()
  local ending = self.bytes:find("\0", self.cursor + 1, true)
  assert(ending, "net_packet string has no terminator")
  local value = self.bytes:sub(self.cursor + 1, ending - 1)
  self.cursor = ending
  return value
end

-- LuaJIT lacks string.pack. Encode the packet's IEEE-754 binary32 fields.
local fraction_scale = 2 ^ 23
local function round_to_even(value)
  local integer = math.floor(value)
  local fraction = value - integer
  if fraction > 0.5 or (fraction == 0.5 and integer % 2 == 1) then
    return integer + 1
  end
  return integer
end

local function float_to_bits(value)
  if value ~= value then return 255 * fraction_scale + fraction_scale / 2 end
  local sign = 0
  if value < 0 or (value == 0 and 1 / value < 0) then
    sign = 2 ^ 31
    value = -value
  end
  if value == math.huge then return sign + 255 * fraction_scale end
  local fraction, exponent = math.frexp(value)
  if exponent > 128 then return sign + 255 * fraction_scale end
  if exponent < -125 or value == 0 then
    return sign + round_to_even(math.ldexp(value, 149))
  end
  return sign + (exponent + 125) * fraction_scale + round_to_even(fraction * 2 * fraction_scale)
end

local function bits_to_float(bits)
  local sign = bits >= 2 ^ 31 and -1 or 1
  local exponent = math.floor(bits / fraction_scale) % 256
  local fraction = bits % fraction_scale
  if exponent == 0 then return sign * math.ldexp(fraction, -149) end
  if exponent == 255 then return fraction == 0 and sign * math.huge or 0 / 0 end
  return sign * math.ldexp(fraction + fraction_scale, exponent - 150)
end

local function float32(value)
  return bits_to_float(float_to_bits(value))
end

local function quantize(value, minimum, maximum, levels)
  value, minimum, maximum = float32(value), float32(minimum), float32(maximum)
  assert(minimum > -math.huge and maximum < math.huge and minimum < maximum
    and value >= minimum and value <= maximum, "net_packet quantization range is invalid")
  local span = float32(maximum - minimum)
  assert(span < math.huge, "net_packet quantization span is too large")
  local fraction = float32(float32(value - minimum) / span)
  return math.floor(float32(float32(fraction * levels) + 0.5))
end

function packet:w_float_q8(value, minimum, maximum)
  self:w_u8(quantize(value, minimum, maximum, 255))
end

function packet:w_float_q16(value, minimum, maximum)
  self:w_u16(quantize(value, minimum, maximum, 65535))
end

local function quantization_range(minimum, maximum)
  minimum, maximum = float32(minimum), float32(maximum)
  local span = float32(maximum - minimum)
  assert(minimum <= maximum and span < math.huge, "net_packet quantization range is invalid")
  return minimum, span
end

function packet:r_float_q8(minimum, maximum)
  local base, span = quantization_range(minimum, maximum)
  -- X-Ray uses 255.0001f to keep the result within the bounds.
  local fraction = float32(self:r_u8() / float32(255.0001))
  return float32(float32(fraction * span) + base)
end

function packet:r_float_q16(minimum, maximum)
  local base, span = quantization_range(minimum, maximum)
  local offset = float32(float32(self:r_u16() * span) / 65535)
  return float32(offset + base)
end

local full_turn = float32(2 * math.pi)

local function normalize_angle(value)
  value = float32(value)
  assert(math.abs(value) < math.huge, "net_packet angle must be finite")
  if value >= 0 and value <= full_turn then return value end
  local turns = float32(value / full_turn)
  local whole_turns = turns > 0 and math.floor(turns) or math.ceil(turns)
  local fraction = float32(turns - whole_turns)
  if fraction < 0 then fraction = float32(fraction + 1) end
  return float32(fraction * full_turn)
end

function packet:w_angle8(value) self:w_float_q8(normalize_angle(value), 0, full_turn) end
function packet:w_angle16(value) self:w_float_q16(normalize_angle(value), 0, full_turn) end
function packet:r_angle8() return self:r_float_q8(0, full_turn) end
function packet:r_angle16() return self:r_float_q16(0, full_turn) end

function packet:w_float(value) self:w_u32(float_to_bits(value)) end
function packet:r_float() return bits_to_float(self:r_u32()) end

-- X-Ray direction encoding: three sign bits and a folded octant triangle.
local function single(n) return bits_to_float(float_to_bits(n)) end
local function write_direction(self, v, scaled)
  local x, y, z = single(v.x), single(v.y), single(v.z)
  local magnitude = 1
  if scaled then
    magnitude = single(math.sqrt(single(single(single(x*x) + single(y*y)) + single(z*z))))
    assert(magnitude < math.huge, "invalid scaled direction")
    if magnitude <= 1e-7 then
      x, y, z, magnitude = 0, 0, 1, 0
    else
      local inverse = single(1 / magnitude)
      x, y, z = single(x*inverse), single(y*inverse), single(z*inverse)
    end
  end
  local code = 0
  local ax, ay, az = math.abs(x), math.abs(y), math.abs(z)
  local sum = single(single(ax + ay) + az)
  assert(sum < math.huge, "invalid packet direction")
  if math.max(ax, ay, az) >= 1e-7 then
    local scale = single(126 / sum)
    local u, v = math.floor(single(ax*scale)), math.floor(single(ay*scale))
    if u >= 64 then u, v = 127-u, 127-v end
    code = u*128 + v + (x < 0 and 32768 or 0) + (y < 0 and 16384 or 0) + (z < 0 and 8192 or 0)
  end
  local suffix = scaled and encode_int(float_to_bits(magnitude), 4) or ""
  append(self, encode_int(code, 2) .. suffix)
end

local function read_direction(self, out, scaled)
  local bytes = peek(self, scaled and 6 or 2)
  local code = decode_int(bytes:sub(1,2), false)
  local u, v = math.floor(code / 128) % 64, code % 128
  if u + v >= 127 then u, v = 127-u, 127-v end
  local w = 126-u-v
  local size = scaled and bits_to_float(decode_int(bytes:sub(3), false)) or 1
  local scale = size / math.sqrt(u*u + v*v + w*w)
  out = out or gwe.vector(0,0,0)
  out.x = (code >= 32768 and -u or u)*scale
  out.y = (code % 32768 >= 16384 and -v or v)*scale
  out.z = (code % 16384 >= 8192 and -w or w)*scale
  self.cursor = self.cursor + #bytes
  return out
end
function packet:w_dir(v) write_direction(self, v, false) end
function packet:w_sdir(v) write_direction(self, v, true) end
function packet:r_dir(v) return read_direction(self, v, false) end
function packet:r_sdir(v) return read_direction(self, v, true) end

local function encode_vec3(value)
  return encode_int(float_to_bits(value.x), 4)
    .. encode_int(float_to_bits(value.y), 4)
    .. encode_int(float_to_bits(value.z), 4)
end

function packet:w_vec3(value)
  append(self, encode_vec3(value))
end

function packet:r_vec3(target)
  local bytes = peek(self, 12)
  local x = bits_to_float(decode_int(bytes:sub(1, 4), false))
  local y = bits_to_float(decode_int(bytes:sub(5, 8), false))
  local z = bits_to_float(decode_int(bytes:sub(9, 12), false))
  if target then
    target.x, target.y, target.z = x, y, z
  else
    target = gwe.vector(x, y, z)
  end
  self.cursor = self.cursor + 12
  return target
end

local client_id = {}
client_id.__index = client_id

function ClientID()
  return setmetatable({ id = 0 }, client_id)
end

function client_id:value() return self.id end
function client_id:set(value) self.id = decode_int(encode_int(value, 4), false) end
function client_id.__eq(a, b) return a.id == b.id end

function packet:w_clientID(value)
  assert(getmetatable(value) == client_id, "net_packet expects a ClientID")
  self:w_u32(value:value())
end

function packet:r_clientID()
  local value = ClientID()
  value:set(self:r_u32())
  return value
end

-- Packet matrices store three basis vectors and a translation.
function matrix()
  return {
    i = gwe.vector(1, 0, 0), j = gwe.vector(0, 1, 0),
    k = gwe.vector(0, 0, 1), c = gwe.vector(0, 0, 0),
    _14_ = 0, _24_ = 0, _34_ = 0, _44_ = 1,
  }
end

function packet:w_matrix(value)
  append(self, encode_vec3(value.i) .. encode_vec3(value.j)
    .. encode_vec3(value.k) .. encode_vec3(value.c))
end

function packet:r_matrix(target)
  assert(self:r_elapsed() >= 48, "net_packet read past end")
  target.i = self:r_vec3(target.i)
  target.j = self:r_vec3(target.j)
  target.k = self:r_vec3(target.k)
  target.c = self:r_vec3(target.c)
  target._14_, target._24_, target._34_, target._44_ = 0, 0, 0, 1
end

for _, size in ipairs({ 1, 2 }) do
  local suffix = tostring(size * 8)
  packet["w_chunk_open" .. suffix] = function(self)
    local offset = #self.bytes
    append(self, string.rep("\0", size))
    return offset
  end
  packet["w_chunk_close" .. suffix] = function(self, offset)
    local length = #self.bytes - offset - size
    assert(offset % 1 == 0 and offset >= 0 and length >= 0 and length < 256 ^ size,
      "net_packet chunk size or offset is invalid")
    self.bytes = self.bytes:sub(1, offset) .. encode_int(length, size)
      .. self.bytes:sub(offset + size + 1)
  end
end

-- Some scripts construct particle descriptors at module load time. Retain the
-- name until the window attaches a bounded one-shot effect sink.
local particles = {}
particles.__index = particles
local particle_warning = {}
local report_particle_error = assert(error_log, "particles_object requires the compatibility logger")

function particles_object(name)
  assert(type(name) == "string" and name ~= "", "particles_object requires an effect name")
  return setmetatable({ name = name }, particles)
end

function particles:playing() return false end

for _, method in ipairs({
  "play", "play_at_pos", "move_to", "looped", "load_path", "start_path",
  "pause_path", "stop_path", "stop", "stop_deffered",
}) do
  particles[method] = function(self, pos)
    if method == "play_at_pos" and pos and __gwe_campaign_fx then
      if __gwe_campaign_fx(self.name, pos.x, pos.y, pos.z) then return true end
    end
    if not particle_warning[method] then
      particle_warning[method] = true
      report_particle_error("particles_object:" .. method .. " unavailable without a particle renderer: " .. self.name)
    end
    return nil, "particle renderer unavailable"
  end
end
