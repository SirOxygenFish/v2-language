--[[
lua.lua: V2's built-in Lua engine (INTERNALS 14.6), a VEP/1 adapter for Lua 5.4 and 5.5, standard
library only. V2 embeds it and runs it as `lua <run>/adapters/lua.lua`; the conformance kit runs it
the same way (17.6).

Caps: "modules", "handles" and "reverse" (no "kwargs": Lua functions take positional arguments).

How V2 values look in Lua (DOCS 9.1, INTERNALS 10.9):
- null is nil where a value stands alone (block args, call arguments, results, a block's value).
  Inside lists and dicts it is the sentinel V2.null, so a list keeps its length and a dict its keys.
  nil and V2.null both go out as null. (V2.null is truthy in Lua: compare with V2.null. Its type() is
  "userdata".)
- int <-> Lua integer, float <-> Lua float (math.type keeps the kind: 1.0 stays a float; -0.0,
  nan and inf survive). Ints beyond 2^53 use the int tag both ways.
- str <-> Lua string. A Lua string that is not valid UTF-8 is a ConvertError when sent as a value
  (Lua strings are bytes; guessing "bytes" from the content would change a value's type by its
  data): wrap binary data in V2.bytes(s). In text (output, error messages, traces) bad bytes
  become U+FFFD instead.
- bytes <-> a V2.bytes object: b.data is the raw string, #b its length, tostring(b) the raw bytes.
- list <-> a table marked V2.list; dict <-> a table marked V2.dict (its key order is kept for the
  trip back). An unmarked table goes out as a list when its keys are exactly 1..n, as a dict when
  all keys are strings, and an empty unmarked table {} as an empty LIST. For an empty dict use
  V2.dict() (V2.dict(t) / V2.list(t) mark an existing table).
- Everything else goes out as a handle (INTERNALS 11): functions, coroutines, userdata, tables
  with a metatable of their own (objects), string-keyed tables holding a function (objects and
  modules), other key mixes, a table met again inside itself, and the 257th level.
- A dict with a "$v2" key travels in the dict tag, both ways.
- V2 functions (and other languages' functions) arrive as real Lua functions; calling one calls
  back into V2. A V2 error value arrives as a V2Error object (V2.iserror(e)); raised, it goes back
  unchanged.

Handles (INTERNALS 11.3-11.5, Lua's column): h.x and h[k] are Lua's indexing; len(h) is #h;
str(h) is tostring(h); h(...) calls. h.m(...) passes h as self when m is a Lua function whose first
parameter is self (written with ':') or h is userdata, and h.m read as a value is that bound
method. for x in h: a table with __pairs is a mapping that goes through it; else a table with keys
1..n gives its items and another table is a mapping (pairs); a function is called until it returns
nil, a coroutine is resumed until it ends. to_data(h) copies a table by the rule above, its metatable
ignored; anything else in it is a ConvertError. A metatable that __metatable hides still counts.

Blocks:
- Each unit runs in its own environment table whose __index is the real globals (fresh for an
  action run, kept for a definition). @export names must be globals of the block, not locals.
- A block's value: `return (<source>)` is tried first, like Lua's REPL, else the chunk runs and
  its first return value is the value (`local x = 2  return x * 2`). Statement blocks use the
  same rule, so `@lua { f() }` and `@lua { 1 + 2 }` both run.
- Block args and import aliases must be Lua names (not keywords); V2 and _ENV are reserved.
- import { f } from lua.mod is require("mod"), with the .v2 file's folder and the project root
  first on package.path; import lua.mod as m gives the module's table as a handle.

Errors (err frames, INTERNALS 9.6):
- error("text") -> ForeignError, foreign_type "error", message without the "file:line:" prefix.
- error({type = "ParseError", message = "bad input", line = 3}) -> foreign_type "ParseError"
  (else the metatable's __name, else "error"), message from .message (else tostring), and the
  table's other simple fields in e.data. Other values: tostring, or "(error object is a X value)".
- A syntax error -> ForeignError, foreign_type "SyntaxError", at the .v2 line.
- Trace frames: the .v2 path is the chunk name and line - 1 newlines go in front of the source
  (Lua has no line offset), so Lua's own line numbers are .v2 lines; col is always null. A trace
  looks at the innermost 200 levels only. An error too large to send is a ConvertError.

Stdio (INTERNALS 9.9): V2 starts Lua with the protocol on two pipes of its own, named in
V2_VEP_FDS, fd 0 on V2's stdin and fd 1 on V2's stderr; the adapter opens the pipes as
/dev/fd/N. Lua has no dup2, so the language level is wrapped too: print, io.write, io.stdout and
io.stderr send out frames; io.read, io.lines() and io.stdin ask V2 for what comes next; os.exit raises
(e.data.exit_code); os.execute and io.popen children get stdout on
stderr and descriptors 3 to 9 closed (the protocol's, at 3 and 4, and this file's copies of them).
Without V2_VEP_FDS (the conformance kit) the protocol is on stdin and stdout, children get stdin from
the null device, and C modules writing fd 1 corrupt it. A coroutine can't yield while a call into V2
it made is still running.
Releases: V2 function stubs are collected by Lua's GC; their release goes out before the next
frame, and the adapter runs a full collection after a request once 64 stubs were made. A handle's
object is the adapter's to keep until V2 releases it. At bye, Lua closes its state, so finalizers
run like exit handlers, and what they write goes out.
]]

local REAL = {
  stderr = io.stderr,
  exit = os.exit, execute = os.execute, popen = io.popen, lines = io.lines, iotype = io.type,
  open = io.open,
}
local G = _G
local LIMIT = 64 * 1024 * 1024
local MAXSAFE = 9007199254740991

-- The protocol (9.9): on the two pipes V2_VEP_FDS names, else on stdin and stdout.
local PROTO_IN, PROTO_OUT, FD_CLOSE, CHILD_IN = io.stdin, io.stdout, "", " 0</dev/null"
do
  local a, b = (os.getenv("V2_VEP_FDS") or ""):match("^(%d+),(%d+)$")
  if a and tonumber(a) > 2 and tonumber(b) > 2 then
    local i, ierr = io.open("/dev/fd/" .. a, "rb")
    local o, oerr = io.open("/dev/fd/" .. b, "wb")
    if not i or not o then
      io.stderr:write("lua adapter: cannot open V2's protocol pipes: " .. tostring(ierr or oerr) .. "\n")
      os.exit(2, false)
    end
    PROTO_IN, PROTO_OUT, CHILD_IN = i, o, ""
    -- Children of os.execute and io.popen get none of them, nor the variable naming them. V2 puts
    -- the pipes at 3 and 4, and the copies io.open just made (5 and 6, unless LUA_INIT opened
    -- files first) stay open in children too, as Lua can't open a file that closes at exec: so
    -- 3 to 9 are closed, single digits, which is all dash reads (POSIX promises only 0-9).
    FD_CLOSE = " 3<&- 4<&- 5<&- 6<&- 7<&- 8<&- 9<&-\nunset V2_VEP_FDS"
  end
end
local ADAPTER_SOURCE = debug.getinfo(1, "S").source
local HINT_BIG = "write it to a file and pass the file's path, or send it in parts"
-- 9.1's message, the size rounded up as py.py and js.js round it.
local function too_big(n, about)
  return string.format("value too large to send to V2 (%s%d MiB, limit 64 MiB)", about and "about " or "", (n + 1048575) // 1048576)
end

local STACK = {}        -- "request" / "waiting" entries (INTERNALS 14.2)
local OPEN = setmetatable({}, {__mode = "k"})   -- coroutine -> its calls into V2 still running
-- V2's operators on a Lua object (INTERNALS 11.7). (A parameter's name would stand in Lua's error.)
local OPERATORS = {
  ["+"] = function(...) return (...) + select(2, ...) end,
  ["-"] = function(...) return (...) - select(2, ...) end,
  ["*"] = function(...) return (...) * select(2, ...) end,
  ["/"] = function(...) return (...) / select(2, ...) end,
  ["%"] = function(...) return (...) % select(2, ...) end,
  ["**"] = function(...) return (...) ^ select(2, ...) end,
  ["unary -"] = function(...) return -(...) end,
  ["=="] = function(...) return (...) == select(2, ...) end,
  ["!="] = function(...) return (...) ~= select(2, ...) end,
  ["<"] = function(...) return (...) < select(2, ...) end,
  ["<="] = function(...) return (...) <= select(2, ...) end,
  [">"] = function(...) return (...) > select(2, ...) end,
  [">="] = function(...) return (...) >= select(2, ...) end,
}
local UNITS = {operators = {mod = OPERATORS}}   -- wire unit id -> {env, kinds} (definitions) or {mod, name, kinds} (modules)
local PENDING = {}      -- unit -> weak env -> {alias -> {stub, name}}: same-session stubs to replace
local KNOWN_SRC = {}    -- short_src of a block chunk -> .v2 path
local CHUNKS = setmetatable({}, {__mode = "k"})   -- chunk of a block -> its {line}, and code if it is one expression
local RELQ = {}         -- callable ids whose stubs died
local OUT_SEGS, OUT_N, OUT_SIZE = {}, 0, 0
local OUT_ID = 0
local TAG = "lua"
local PROJECT_ROOT = nil
local BYE = false
local STUBS_MADE = 0
local HANDLES = {}      -- hid -> {obj = object, count = references V2 holds} (11.1)
local BY_OBJ = {}       -- object -> hid, while V2 holds it: one object is one handle
local NEXT_HID = 0
local COUNTED = {}      -- hids counted since the last frame was written: undone if it isn't (10.1)
local BOUND = setmetatable({}, {__mode = "k"})   -- object -> (method -> bound function)

------------------------------------------------------------------------------------------------
-- Sentinels, markers, V2Error

-- A userdata, no table: a function that copies or merges tables within tables takes it as a value. It is
-- true in Lua, so what `d.user and d.user.name` or `ipairs(d.items or {})` reads in it is as in an empty table.
local NULL = io.open("/dev/null")
NULL:close()
debug.setmetatable(NULL, {
  __name = "v2.null", __tostring = function() return "null" end, __metatable = "v2.null",
  __index = function() end, __len = function() return 0 end, __pairs = function() return next, {} end,
  __newindex = function() error("V2.null can't be changed", 2) end,
})
local LIST_MT = {__v2 = "list", __name = "v2.list"}
local BYTES_MT = {__name = "v2.bytes"}
BYTES_MT.__tostring = function(b) return rawget(b, "data") end
BYTES_MT.__len = function(b) return #rawget(b, "data") end
BYTES_MT.__eq = function(a, b)
  return getmetatable(a) == BYTES_MT and getmetatable(b) == BYTES_MT and rawget(a, "data") == rawget(b, "data")
end
local V2ERR_MT = {__name = "V2Error"}
V2ERR_MT.__tostring = function(e)
  local t = rawget(e, "type")
  local m = tostring(rawget(e, "message"))
  if t == nil or t == "Error" then return m end
  return t .. ": " .. m
end
local SYNTAX_MT = {}
local RAWOBJ, RAWARR, RAW_NULL = {}, {}, {}

local function v2err(kind, message, hint)
  return setmetatable({type = kind, message = message, hint = hint}, V2ERR_MT)
end
-- An `err` frame's kind as V2 names it, and back: VEP/1 keeps MarshalError for ConvertError (9.6).
local function v2_type(kind) if kind == "MarshalError" then return "ConvertError" end return kind end
local function wire_type(kind) if kind == "ConvertError" then return "MarshalError" end return kind end
local function pfail(msg) error(v2err("ProtocolError", msg), 0) end

local STUB_INFO = setmetatable({}, {__mode = "k"})   -- stub function -> {kind, cell|route, name}
local STUBS_BY_ID = setmetatable({}, {__mode = "v"}) -- callable id -> stub function
local ANCHOR_MT = {__gc = function(a)
  local c = a.cell
  for _ = 1, c.n do RELQ[#RELQ + 1] = c.id end
end}

------------------------------------------------------------------------------------------------
-- Text helpers

local function bad_length(s, p)
  -- bytes one U+FFFD replaces at p: a lead byte and the continuation bytes of its cut sequence
  local b = s:byte(p)
  local need, lo, hi = 0, 0x80, 0xBF
  if b >= 0xC2 and b <= 0xDF then need = 1
  elseif b >= 0xE0 and b <= 0xEF then need = 2
    if b == 0xE0 then lo = 0xA0 elseif b == 0xED then hi = 0x9F end
  elseif b >= 0xF0 and b <= 0xF4 then need = 3
    if b == 0xF0 then lo = 0x90 elseif b == 0xF4 then hi = 0x8F end
  end
  local k = 0
  while k < need do
    local c = s:byte(p + 1 + k)
    if not c or c < lo or c > hi then break end
    lo, hi = 0x80, 0xBF
    k = k + 1
  end
  return k < need and k + 1 or 1
end

local function well_formed(s)
  if utf8.len(s) then return s end
  local parts, i, len = {}, 1, #s
  while i <= len do
    local ok, bad = utf8.len(s, i)
    if ok then parts[#parts + 1] = s:sub(i); break end
    parts[#parts + 1] = s:sub(i, bad - 1)
    parts[#parts + 1] = "\239\191\189"
    i = bad + bad_length(s, bad)
  end
  return table.concat(parts)
end

local ESC_OUT = {['"'] = '\\"', ['\\'] = '\\\\', ['\n'] = '\\n', ['\r'] = '\\r', ['\t'] = '\\t',
                 ['\b'] = '\\b', ['\f'] = '\\f'}
for i = 0, 31 do
  local c = string.char(i)
  if not ESC_OUT[c] then ESC_OUT[c] = string.format("\\u%04x", i) end
end
local function quote(s)
  return '"' .. s:gsub('[%c"\\]', ESC_OUT) .. '"'
end
local function qtext(s) return quote(well_formed(tostring(s))) end

local function fmt_float(x)
  if x ~= x then return '{"$v2":"float","v":"nan"}' end
  if x == math.huge then return '{"$v2":"float","v":"inf"}' end
  if x == -math.huge then return '{"$v2":"float","v":"-inf"}' end
  local s
  for p = 1, 17 do
    s = string.format("%." .. p .. "g", x):gsub(",", ".")
    if tonumber(s) == x then break end
  end
  if not s:find("[%.eEn]") then s = s .. ".0" end
  return s
end

local B64 = "ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/"
local B64E, B64D = {}, {}
for i = 1, 64 do B64E[i - 1] = B64:sub(i, i); B64D[B64:byte(i)] = i - 1 end
local function b64enc(s)
  local out, n, len = {}, 0, #s
  for i = 1, len - 2, 3 do
    local a, b, c = s:byte(i, i + 2)
    local v = (a << 16) | (b << 8) | c
    n = n + 1
    out[n] = B64E[v >> 18] .. B64E[(v >> 12) & 63] .. B64E[(v >> 6) & 63] .. B64E[v & 63]
  end
  local rem = len % 3
  if rem == 1 then
    local v = s:byte(len) << 16
    out[n + 1] = B64E[v >> 18] .. B64E[(v >> 12) & 63] .. "=="
  elseif rem == 2 then
    local a, b = s:byte(len - 1, len)
    local v = (a << 16) | (b << 8)
    out[n + 1] = B64E[v >> 18] .. B64E[(v >> 12) & 63] .. B64E[(v >> 6) & 63] .. "="
  end
  return table.concat(out)
end
local function b64dec(t)
  local len = #t
  if len % 4 ~= 0 then return nil end
  local out, n = {}, 0
  for i = 1, len, 4 do
    local c1, c2, c3, c4 = t:byte(i, i + 3)
    local a, b = B64D[c1], B64D[c2]
    if not a or not b then return nil end
    if c4 == 61 then
      if i + 3 ~= len then return nil end
      if c3 == 61 then
        if b & 15 ~= 0 then return nil end
        out[n + 1] = string.char((a << 2) | (b >> 4))
      else
        local c = B64D[c3]
        if not c or c & 3 ~= 0 then return nil end
        out[n + 1] = string.char((a << 2) | (b >> 4), ((b & 15) << 4) | (c >> 2))
      end
      n = n + 1
    else
      local c, d = B64D[c3], B64D[c4]
      if not c or not d then return nil end
      local v = (a << 18) | (b << 12) | (c << 6) | d
      n = n + 1
      out[n] = string.char(v >> 16, (v >> 8) & 255, v & 255)
    end
  end
  return table.concat(out)
end

------------------------------------------------------------------------------------------------
-- JSON parsing into raw trees (objects keep their key order; decoded top-down later, 10.1)

local ESC_IN = {[34] = '"', [92] = '\\', [47] = '/', [98] = '\b', [102] = '\f', [110] = '\n',
                [114] = '\r', [116] = '\t'}

local json_parse
do
  local s_byte, s_find, s_sub, s_match = string.byte, string.find, string.sub, string.match
  local error = error
  -- The text being parsed and where in it, for the functions below: made once, not at every frame.
  local J_S, J_POS, J_LEN = nil, 1, 0
  local WS = {[32] = true, [9] = true, [10] = true, [13] = true}
  local function perr(msg) error("invalid JSON: " .. msg .. " at byte " .. J_POS, 0) end
  -- Called where the byte at J_POS is whitespace: V2 sends none, so mostly it isn't called.
  local function skip_ws() J_POS = s_find(J_S, "[^ \t\r\n]", J_POS) or J_LEN + 1 end
  local function parse_string()
    local i, parts, np = J_POS + 1, nil, 0
    while true do
      local j = s_find(J_S, '["\\\0-\31]', i)
      if not j then perr("unterminated string") end
      local c = s_byte(J_S, j)
      if c == 34 then
        J_POS = j + 1
        if not parts then return s_sub(J_S, i, j - 1) end
        np = np + 1; parts[np] = s_sub(J_S, i, j - 1)
        return table.concat(parts)
      elseif c == 92 then
        parts = parts or {}
        np = np + 1; parts[np] = s_sub(J_S, i, j - 1)
        local e = s_byte(J_S, j + 1)
        if e == 117 then
          local hex = s_match(J_S, "^%x%x%x%x", j + 2)
          if not hex then J_POS = j; perr("bad \\u escape") end
          local cp, nexti = tonumber(hex, 16), j + 6
          if cp >= 0xD800 and cp <= 0xDBFF then
            local lo = s_match(J_S, "^\\u(%x%x%x%x)", nexti)
            lo = lo and tonumber(lo, 16)
            if lo and lo >= 0xDC00 and lo <= 0xDFFF then
              cp = 0x10000 + ((cp - 0xD800) << 10) + (lo - 0xDC00)
              nexti = nexti + 6
            else
              cp = 0xFFFD
            end
          elseif cp >= 0xDC00 and cp <= 0xDFFF then
            cp = 0xFFFD
          end
          np = np + 1; parts[np] = utf8.char(cp)
          i = nexti
        else
          local m = ESC_IN[e]
          if not m then J_POS = j; perr("bad escape") end
          np = np + 1; parts[np] = m
          i = j + 2
        end
      else
        J_POS = j; perr("control character in a string")
      end
    end
  end
  local parse_value
  local function parse_number()
    local st = J_POS
    local _, e = s_find(J_S, "^-?%d+", J_POS)
    if not e then perr("unexpected character") end
    local d = s_byte(J_S, st) == 45 and st + 1 or st   -- the first digit
    if e > d and s_byte(J_S, d) == 48 then perr("leading zero") end
    -- A fraction or an exponent only when a '.', 'e' or 'E' follows (most numbers are plain).
    local nb = s_byte(J_S, e + 1)
    if nb == 46 or nb == 101 or nb == 69 then
      local _, e2 = s_find(J_S, "^%.%d+", e + 1)
      if e2 then e = e2 end
      local _, e3 = s_find(J_S, "^[eE][-+]?%d+", e + 1)
      if e3 then e = e3 end
    end
    local text = s_sub(J_S, st, e)
    J_POS = e + 1
    if text == "-0" then return -0.0 end
    return tonumber(text)   -- a float with . or e; an integer when it fits i64, else the nearest float (10.2)
  end
  parse_value = function(depth)
    if depth > 1100 then perr("nesting too deep") end
    if WS[s_byte(J_S, J_POS)] then skip_ws() end
    local c = s_byte(J_S, J_POS)
    if c == 123 then
      J_POS = J_POS + 1
      local keys, map = {}, {}
      local obj = setmetatable({keys = keys, map = map}, RAWOBJ)
      if WS[s_byte(J_S, J_POS)] then skip_ws() end
      if s_byte(J_S, J_POS) == 125 then J_POS = J_POS + 1; return obj end
      while true do
        if WS[s_byte(J_S, J_POS)] then skip_ws() end
        if s_byte(J_S, J_POS) ~= 34 then perr("expected a key") end
        local k = parse_string()
        if WS[s_byte(J_S, J_POS)] then skip_ws() end
        if s_byte(J_S, J_POS) ~= 58 then perr("expected ':'") end
        J_POS = J_POS + 1
        local v = parse_value(depth + 1)
        if map[k] == nil then keys[#keys + 1] = k end
        map[k] = v
        if WS[s_byte(J_S, J_POS)] then skip_ws() end
        local d = s_byte(J_S, J_POS)
        J_POS = J_POS + 1
        if d == 125 then return obj end
        if d ~= 44 then J_POS = J_POS - 1; perr("expected ',' or '}'") end
      end
    elseif c == 91 then
      J_POS = J_POS + 1
      local arr = setmetatable({n = 0}, RAWARR)
      if WS[s_byte(J_S, J_POS)] then skip_ws() end
      if s_byte(J_S, J_POS) == 93 then J_POS = J_POS + 1; return arr end
      while true do
        local v = parse_value(depth + 1)
        arr.n = arr.n + 1
        arr[arr.n] = v
        if WS[s_byte(J_S, J_POS)] then skip_ws() end
        local d = s_byte(J_S, J_POS)
        J_POS = J_POS + 1
        if d == 93 then return arr end
        if d ~= 44 then J_POS = J_POS - 1; perr("expected ',' or ']'") end
      end
    elseif c == 34 then
      return parse_string()
    elseif c == 116 then
      if s_sub(J_S, J_POS, J_POS + 3) ~= "true" then perr("unexpected word") end
      J_POS = J_POS + 4; return true
    elseif c == 102 then
      if s_sub(J_S, J_POS, J_POS + 4) ~= "false" then perr("unexpected word") end
      J_POS = J_POS + 5; return false
    elseif c == 110 then
      if s_sub(J_S, J_POS, J_POS + 3) ~= "null" then perr("unexpected word") end
      J_POS = J_POS + 4; return RAW_NULL
    elseif c == nil then
      perr("unexpected end")
    end
    return parse_number()
  end

  json_parse = function(s)
    -- Saved around a nested parse: a finalizer that calls V2 mid-parse reads its reply here too.
    -- No pcall of its own (each is a C level, 200 at most): an error ends the worker (bad_input).
    local saved_s, saved_pos, saved_len = J_S, J_POS, J_LEN
    J_S, J_POS, J_LEN = s, 1, #s
    local v = parse_value(0)
    if WS[s_byte(J_S, J_POS)] then skip_ws() end
    if J_POS <= J_LEN then perr("trailing text") end
    J_S, J_POS, J_LEN = saved_s, saved_pos, saved_len
    return v
  end
end

local raw_ser
raw_ser = function(r, out)
  if r == RAW_NULL then out[#out + 1] = "null"
  elseif type(r) == "boolean" then out[#out + 1] = r and "true" or "false"
  elseif type(r) == "number" then
    out[#out + 1] = math.type(r) == "integer" and string.format("%d", r) or fmt_float(r)
  elseif type(r) == "string" then out[#out + 1] = quote(r)
  elseif getmetatable(r) == RAWARR then
    out[#out + 1] = "["
    for i = 1, r.n do
      if i > 1 then out[#out + 1] = "," end
      raw_ser(r[i], out)
    end
    out[#out + 1] = "]"
  else
    out[#out + 1] = "{"
    for i, k in ipairs(r.keys) do
      if i > 1 then out[#out + 1] = "," end
      out[#out + 1] = quote(k) .. ":"
      raw_ser(r.map[k], out)
    end
    out[#out + 1] = "}"
  end
  return out
end
local function raw_json(r) return table.concat(raw_ser(r, {})) end
local function rstr(x) if type(x) == "string" then return x end return nil end

------------------------------------------------------------------------------------------------
-- Encoding Lua values (10.2-10.5)

local function mfail(msg, path, hint)
  if path ~= "" then msg = msg .. " (at " .. path .. ")" end
  error(v2err("ConvertError", msg, hint), 0)
end
local function put(B, s)
  local n = B.n + 1
  B[n] = s; B.n = n
  B.size = B.size + #s
  if B.size > LIMIT then
    error(v2err("ConvertError", too_big(B.size, true), HINT_BIG), 0)
  end
end
local function key_text(k)
  if type(k) == "string" then return quote(k) end
  local kind = math.type(k) or type(k)
  return tostring(k) .. ((kind == "integer") and " (an " or " (a ") .. kind .. ")"
end
local function ordered_keys(v, mt)
  local keys, have = {}, {}
  local rec = mt and rawget(mt, "__keys")
  if rec then
    for _, k in ipairs(rec) do
      if rawget(v, k) ~= nil and not have[k] then keys[#keys + 1] = k; have[k] = true end
    end
  end
  local extra = {}
  for k in next, v do if not have[k] then extra[#extra + 1] = k end end
  table.sort(extra)
  for _, k in ipairs(extra) do keys[#keys + 1] = k end
  return keys
end

------------------------------------------------------------------------------------------------
-- Handles (INTERNALS 11, 14.6)

local real_mt = debug.getmetatable

-- A handle's `type`: the metatable's __name (Lua's own convention, as for FILE*), else type().
local function type_name(obj)
  local mt = real_mt(obj)
  local n = mt and rawget(mt, "__name")
  if type(n) == "string" and n ~= "" and utf8.len(n) then return n end
  return type(obj)
end

local function obj_callable(obj)
  if type(obj) == "function" then return true end
  local mt = real_mt(obj)
  return mt ~= nil and rawget(mt, "__call") ~= nil
end

-- Counts the references V2 gets back, undone with the frame if it isn't written (10.1).
local function handle_put(B, obj)
  local hid = BY_OBJ[obj]
  local e = hid and HANDLES[hid]
  if not e then
    NEXT_HID = NEXT_HID + 1
    hid = NEXT_HID
    e = {obj = obj, count = 0}
    HANDLES[hid] = e
    BY_OBJ[obj] = hid
  end
  e.count = e.count + 1
  COUNTED[#COUNTED + 1] = hid
  put(B, '{"$v2":"h","id":' .. string.format("%d", hid) .. ',"type":' .. qtext(type_name(obj))
    .. (obj_callable(obj) and ',"callable":true}' or '}'))
end

local function handle_entry(hid)
  local e = math.type(hid) == "integer" and HANDLES[hid]
  if not e then pfail("unknown handle id " .. tostring(hid)) end
  return e
end

local function drop_ref(hid)
  local e = HANDLES[hid]
  if e then
    e.count = e.count - 1
    if e.count <= 0 then HANDLES[hid] = nil; BY_OBJ[e.obj] = nil end
  end
end

local function rollback_to(mark)
  for i = #COUNTED, mark + 1, -1 do
    local hid = COUNTED[i]
    COUNTED[i] = nil
    drop_ref(hid)
  end
end

-- to_data (11.5): what isn't data is an error there, not a handle.
local function plain_fail(B, v, depth, path)
  local name = type_name(v)
  if depth == 1 then
    mfail("to_data(): can't convert a Lua " .. name .. " to V2 data: make plain data of it in a block first,"
      .. " as in @lua(h) { tostring(h) }", "")
  end
  mfail("to_data(): an item inside h has the type " .. name .. ", which isn't V2 data: make plain data of h in a"
    .. " block first", path)
end

local enc, enc_error
local function enc_table(B, v, mt, depth, path, seen)
  local kind = mt and rawget(mt, "__v2")
  if seen[v] then
    if B.plain then mfail("to_data(): can't convert a table that contains itself", path) end
    handle_put(B, v); return
  end
  if depth > 256 then
    if B.plain then mfail("value nested deeper than 256 levels", path) end
    handle_put(B, v); return
  end
  -- An object: its own metatable. to_data copies its fields.
  if mt and not kind and not B.plain then handle_put(B, v); return end
  if not kind then mt = nil end
  -- a key of each kind: 1..n's (an integer from 1), a string, and one that is neither
  local count, maxk, intkey, strkey, badkey, hasfn = 0, 0, nil, nil, nil, false
  for k, x in next, v do
    count = count + 1
    if type(x) == "function" then hasfn = true end
    if math.type(k) == "integer" and k >= 1 then
      if k > maxk then maxk = k end
      if intkey == nil then intkey = k end
    elseif type(k) == "string" then
      if strkey == nil then strkey = k end
    elseif badkey == nil then
      badkey = k
    end
  end
  if kind == nil then
    if count == 0 or (strkey == nil and badkey == nil and maxk == count) then kind = "list"
    -- string keys: a dict, unless a function is among its values (an object or a module)
    elseif intkey == nil and badkey == nil and (B.plain or not hasfn) then kind = "dict"
    elseif not B.plain then handle_put(B, v); return
    else
      local what
      if badkey ~= nil then
        what = "the key " .. key_text(badkey)
      elseif strkey == nil then
        -- integers only, with a hole: the first one (no further than count + 1)
        local hole = 1
        while rawget(v, hole) ~= nil do hole = hole + 1 end
        what = "integer keys but no key " .. hole
      else
        what = "the key " .. key_text(intkey) .. " and the key " .. key_text(strkey)
      end
      mfail("to_data(): a table with " .. what .. " is neither a list (keys 1..n) nor a dict (string keys)", path)
    end
  end
  seen[v] = true
  if kind == "list" then
    local other = strkey or badkey
    if other ~= nil then mfail("a V2.list table has the key " .. key_text(other), path) end
    put(B, "[")
    for i = 1, maxk do
      if i > 1 then put(B, ",") end
      enc(B, rawget(v, i), depth + 1, path .. "[" .. (i - 1) .. "]", seen)
    end
    put(B, "]")
  else
    local other = intkey or badkey
    if other ~= nil then mfail("dict keys must be strings, got " .. key_text(other), path) end
    local wrap = rawget(v, "$v2") ~= nil
    put(B, wrap and '{"$v2":"dict","v":{' or "{")
    for i, k in ipairs(ordered_keys(v, mt)) do
      if not utf8.len(k) then mfail("a dict key is not valid UTF-8", path) end
      if i > 1 then put(B, ",") end
      put(B, quote(k) .. ":")
      enc(B, rawget(v, k), depth + 1, path .. "[" .. quote(k) .. "]", seen)
    end
    put(B, wrap and "}}" or "}")
  end
  seen[v] = nil
end

enc = function(B, v, depth, path, seen)
  if v == nil or v == NULL then put(B, "null"); return end
  local tv = type(v)
  if tv == "boolean" then put(B, v and "true" or "false")
  elseif tv == "number" then
    if math.type(v) == "integer" then
      if v >= -MAXSAFE and v <= MAXSAFE then put(B, string.format("%d", v))
      else put(B, '{"$v2":"int","v":"' .. string.format("%d", v) .. '"}') end
    else
      put(B, fmt_float(v))
    end
  elseif tv == "string" then
    local ok, at = utf8.len(v)
    if not ok then
      mfail(string.format("string is not valid UTF-8 (byte 0x%02x at offset %d)", v:byte(at), at - 1), path,
        "send binary data as bytes, V2.bytes(s), or make it text in the block")
    end
    put(B, quote(v))
  elseif tv == "table" then
    -- past __metatable (10.9): a protected metatable still makes an object
    local mt = real_mt(v)
    if mt == BYTES_MT then
      put(B, '{"$v2":"bytes","b64":"' .. b64enc(rawget(v, "data")) .. '"}')
    elseif mt == V2ERR_MT then
      enc_error(B, v, depth, path, seen)
    else
      enc_table(B, v, mt, depth, path, seen)
    end
  else   -- a function, a coroutine or userdata
    local info = STUB_INFO[v]
    if info and info.kind == "fn" then put(B, '{"$v2":"fn","id":' .. info.cell.id .. '}')
    elseif info and info.route then put(B, '{"$v2":"fn","route":' .. info.route .. '}')
    elseif B.plain then plain_fail(B, v, depth, path)
    else handle_put(B, v) end
  end
end

-- A V2Error as an error tag (10.3). One that came from V2 keeps its members (location, trace, the
-- host's ref), but its data and cause are encoded again, so their handles and stubs are counted
-- for this frame (11.1, 11.8). An error is a nesting level, like a list (10.5).
enc_error = function(B, e, depth, path, seen)
  if seen[e] or depth > 256 then
    if B.plain then mfail("value nested deeper than 256 levels", path) end
    handle_put(B, e); return
  end
  local raw = rawget(e, "_raw")
  if not raw then
    put(B, '{"$v2":"error","type":' .. qtext(e.type or "Error") .. ',"message":' .. qtext(e.message or "")
      .. ',"data":null,"lang":' .. quote(TAG) .. ',"foreign_type":null,"file":null,"line":null,"col":null,"trace":[],"cause":null}')
    return
  end
  seen[e] = true
  put(B, "{")
  local first = true
  for _, k in ipairs(raw.keys) do
    if k ~= "data" and k ~= "cause" then
      put(B, (first and "" or ",") .. quote(k) .. ":" .. raw_json(raw.map[k]))
      first = false
    end
  end
  put(B, ',"data":')
  enc(B, rawget(e, "data"), depth + 1, path .. ".data", seen)
  put(B, ',"cause":')
  local cause = rawget(e, "cause")
  if getmetatable(cause) == V2ERR_MT then enc_error(B, cause, depth + 1, path .. ".cause", seen) else put(B, "null") end
  put(B, "}")
  seen[e] = nil
end

-- One value's JSON; on failure the handles it counted are let go of again (10.1).
local function encode(v, root)
  local B = {n = 0, size = 0}
  local mark = #COUNTED
  local ok, err = pcall(enc, B, v, 1, root or "", {})
  if not ok then rollback_to(mark); error(err, 0) end
  return table.concat(B, "", 1, B.n)
end

-- to_data(h) (11.5): the object as plain data.
local function plain_value(v)
  local B = {n = 0, size = 0, plain = true}
  enc(B, v, 1, "", {})
  return table.concat(B, "", 1, B.n)
end

------------------------------------------------------------------------------------------------
-- Decoding raw trees into Lua values

local host_call   -- forward
local function to_lua(v) if v == NULL then return nil end return v end

local function make_fn_stub(id, name)
  local f = STUBS_BY_ID[id]
  if f then
    local cell = STUB_INFO[f].cell
    cell.n = cell.n + 1
    return f
  end
  local cell = {id = id, n = 1}
  local anchor = setmetatable({cell = cell}, ANCHOR_MT)
  f = function(...) return host_call('{"fn":' .. anchor.cell.id .. '}', name, false, ...) end
  STUB_INFO[f] = {kind = "fn", cell = cell, name = name}
  STUBS_BY_ID[id] = f
  STUBS_MADE = STUBS_MADE + 1
  return f
end

local dec
local function dec_plain_obj(r, depth)
  local t, keys = {}, {}
  for i, k in ipairs(r.keys) do
    keys[i] = k
    t[k] = dec(r.map[k], depth + 1)
  end
  return setmetatable(t, {__v2 = "dict", __name = "v2.dict", __keys = keys})
end
local unit_target  -- forward

dec = function(r, depth)
  if r == RAW_NULL then return NULL end
  if type(r) ~= "table" then return r end
  if depth > 300 then pfail("value nested too deeply") end
  if getmetatable(r) == RAWARR then
    local t = {}
    for i = 1, r.n do t[i] = dec(r[i], depth + 1) end
    return setmetatable(t, LIST_MT)
  end
  local m = r.map
  local tag = m["$v2"]
  if tag == nil then return dec_plain_obj(r, depth) end
  if tag == "int" then
    local n = type(m.v) == "string" and m.v:find("^-?%d+$") and math.tointeger(tonumber(m.v))
    if not n then pfail("bad int tag") end
    return n
  elseif tag == "float" then
    if m.v == "nan" then return 0.0 / 0.0 elseif m.v == "inf" then return math.huge
    elseif m.v == "-inf" then return -math.huge end
    pfail("bad float tag")
  elseif tag == "bytes" then
    local s = type(m.b64) == "string" and b64dec(m.b64)
    if not s then pfail("bad bytes tag") end
    return setmetatable({data = s}, BYTES_MT)
  elseif tag == "dict" then
    if getmetatable(m.v) ~= RAWOBJ then pfail("bad dict tag") end
    return dec_plain_obj(m.v, depth)
  elseif tag == "fn" then
    if math.type(m.id) == "integer" then return make_fn_stub(m.id, rstr(m.name) or "function") end
    if type(m.unit) == "string" and type(m.name) == "string" then return unit_target(m.unit, m.name) end
    pfail("bad fn tag")
  elseif tag == "error" then
    if type(m.type) ~= "string" or type(m.message) ~= "string" then pfail("bad error tag") end
    local cause = m.cause
    return setmetatable({
      type = m.type, message = m.message, data = to_lua(dec(m.data or RAW_NULL, depth + 1)),
      lang = rstr(m.lang), foreign_type = rstr(m.foreign_type), file = rstr(m.file),
      line = math.type(m.line) == "integer" and m.line or nil, col = math.type(m.col) == "integer" and m.col or nil,
      trace = getmetatable(m.trace) == RAWARR and dec(m.trace, depth + 1) or nil,
      cause = (cause ~= nil and cause ~= RAW_NULL) and dec(cause, depth + 1) or nil,
      hint = rstr(m.hint), _raw = r,
    }, V2ERR_MT)
  elseif tag == "h" then
    return handle_entry(m.id).obj
  end
  pfail("unknown $v2 tag " .. tostring(tag))
end

local function dec_args(raw)
  local args, n = {}, 0
  if getmetatable(raw) == RAWARR then
    n = raw.n
    for i = 1, n do args[i] = to_lua(dec(raw[i], 0)) end
  end
  return args, n
end

------------------------------------------------------------------------------------------------
-- Output (9.9) and frames

local function raw_write(s)
  if not (PROTO_OUT:write(s, "\n") and PROTO_OUT:flush()) then REAL.exit(0, false) end   -- the host is gone (9.1)
end

local CHUNK = 1024 * 1024
local function incomplete_tail(text)
  -- length of a UTF-8 sequence cut at the end of text (0 when it ends on a whole character)
  local len = #text
  for back = 1, math.min(3, len) do
    local b = text:byte(len - back + 1)
    if b & 0xC0 ~= 0x80 then
      local need = (b >= 0xF0 and 4) or (b >= 0xE0 and 3) or (b >= 0xC0 and 2) or 1
      if need > back then return back end
      return 0
    end
  end
  return 0
end

local function out_flush(forced)
  if OUT_N == 0 then return end
  local segs = OUT_SEGS
  OUT_SEGS, OUT_N, OUT_SIZE = {}, 0, 0
  for i = 1, #segs do
    local seg = segs[i]
    local text = table.concat(seg.parts)
    if not forced and i == #segs then
      local cut = incomplete_tail(text)
      if cut > 0 then
        OUT_SEGS[1] = {stream = seg.stream, parts = {text:sub(-cut)}}
        OUT_N, OUT_SIZE = 1, cut
        text = text:sub(1, -cut - 1)
      end
    end
    text = well_formed(text)
    local pos, len = 1, #text
    while pos <= len do
      local stop = pos + CHUNK - 1
      if stop < len then
        while stop > pos and (text:byte(stop + 1) & 0xC0) == 0x80 do stop = stop - 1 end
      else
        stop = len
      end
      raw_write('{"t":"out","stream":"' .. seg.stream .. '","text":' .. quote(text:sub(pos, stop)) .. '}')
      pos = stop + 1
    end
  end
end

local function out_write(stream, s)
  if s == "" then return end
  local last = OUT_SEGS[#OUT_SEGS]
  if not last or last.stream ~= stream then
    last = {stream = stream, parts = {}}
    OUT_SEGS[#OUT_SEGS + 1] = last
  end
  last.parts[#last.parts + 1] = s
  OUT_N = OUT_N + 1
  OUT_SIZE = OUT_SIZE + #s
  if (s:byte(-1) == 10 or OUT_SIZE >= 65536) and (BYE or STACK[#STACK] == "request") then
    out_flush(false)
  end
end

local function send(f)
  out_flush(true)
  if #RELQ > 0 then
    local q = RELQ
    RELQ = {}
    raw_write('{"t":"release","fn":[' .. table.concat(q, ",") .. ']}')
  end
  raw_write(f)
  COUNTED = {}   -- written: V2 holds these references now
end

local function bad_input(what, line)
  local shown = line:sub(1, 80):gsub("[%c\128-\255]", function(c) return string.format("\\x%02x", c:byte()) end)
  REAL.stderr:write("lua adapter: " .. what .. " (got: " .. shown .. ")\n")
  REAL.stderr:flush()
  REAL.exit(2, false)
end

------------------------------------------------------------------------------------------------
-- Errors -> err.error (9.6)

local HANDLER_FUNCS = {}

local CALL_NAMES = {}   -- request depth -> the export a host call named (Lua names a function by its caller)

-- How many levels a trace looks at, the innermost: each debug.getinfo walks the stack from its
-- top, so walking all of a deep recursion's would take time quadratic in its depth (minutes for
-- a stack overflow's 500,000 levels). The host folds a recursion's repeated frames (2.4).
local TRACE_LEVELS = 200

-- The line of a body's last line with code, its first being `line`: one that isn't blank or a comment
-- (a long one, --[[, may be what never ends). Lua puts an error at the end of the input on the line
-- below, which can be the next block's (12.6).
local function code_end(source, line)
  local last = line
  for text in (source .. "\n"):gmatch("(.-)\n") do
    local after = text:match("^%s*%-%-(.?)")
    if text:find("%S") and (not after or after == "[") then last = line end
    line = line + 1
  end
  return last
end

local function collect_frames(level)
  -- between: only the adapter's own frames lie between the last frame kept and this one
  local frames, srcs, last, between = {}, {}, nil, true
  local stop = level + TRACE_LEVELS
  while level < stop do
    local info = debug.getinfo(level, "Slnf")
    if not info then break end
    if info.what ~= "C" and info.currentline and info.currentline > 0 then
      srcs[info.short_src .. ":" .. info.currentline] = true
    end
    if HANDLER_FUNCS[info.func] then
      -- the function the request called directly, or through the adapter's own helpers: Lua
      -- names it by the caller's expression, so it gets the name the request used (or none);
      -- below it lie the adapter's frames and outer requests'
      local named = CALL_NAMES[#STACK]
      if last and between and frames[#frames].func and named ~= nil then
        frames[#frames].func = named or nil
      end
      break
    elseif last and info.source ~= ADAPTER_SOURCE then
      between = false
    end
    local file = info.source ~= ADAPTER_SOURCE and info.source:match("^[@=](.*)")
    if file and info.what ~= "C" and info.currentline and info.currentline > 0 then
      local line, chunk = info.currentline, CHUNKS[info.func]
      if chunk then
        -- Lua up to 5.4.4 gives a division by zero the line of an earlier step: the chunk's first
        -- is on line 1. Every Lua gives an expression's last step that of the `)` below it (compile).
        line = math.max(line, chunk.line)
        if chunk.code then line = math.min(line, code_end(chunk.code, chunk.line)) end
      end
      frames[#frames + 1] = {file = file, line = line,
                             func = info.what ~= "main" and (info.name or "?") or nil}
      last, between = level, true
    end
    level = level + 1
  end
  return frames, srcs
end

local function on_error(e)
  local frames, srcs = collect_frames(2)
  return {report = true, e = e, frames = frames, srcs = srcs}
end

-- The file of the block or loaded module that Lua's messages call `src`, or nil.
local function chunk_file(src)
  if KNOWN_SRC[src] or not src:find("%.lua$") then return KNOWN_SRC[src] end
  for name in next, package.loaded do
    local path = type(name) == "string" and package.searchpath(name, package.path)
    if path and debug.getinfo(load("", "@" .. path), "S").short_src == src then return path end
  end
end

-- `e` without the places Lua put before its text. An error that leaves a coroutine.wrap gets the
-- caller's before its own, whose stack is gone: that one starts the trace. Past the first, only a
-- place in a file of ours is Lua's: the text may start with one (`config.lua:12: no name`).
local function strip_where(e, srcs, frames)
  local first = true
  while true do
    local src, line, rest = e:match("^(.-):(%d+): (.*)$")
    if not src then return e end
    local on_stack, file = srcs[src .. ":" .. line], chunk_file(src)
    if not (file or first and (on_stack or src:find("%.lua$") or src:find("%.v2$"))) then return e end
    if file and not on_stack then table.insert(frames, 1, {file = file, line = tonumber(line)}) end
    e, first = rest, false
  end
end

local function simple_fields(t)
  local names = {}
  for k, v in next, t do
    local tv = type(v)
    if type(k) == "string" and k ~= "type" and k ~= "message" and k ~= "$v2" and utf8.len(k)
      and (tv == "boolean" or (tv == "number" and (math.type(v) == "float" or (v >= -MAXSAFE and v <= MAXSAFE)))
           or (tv == "string" and utf8.len(v))) then
      names[#names + 1] = k
    end
  end
  if #names == 0 then return nil end
  table.sort(names)
  local parts = {}
  for i = 1, math.min(32, #names) do
    local k = names[i]
    parts[i] = quote(k) .. ":" .. encode(rawget(t, k))
  end
  return "{" .. table.concat(parts, ",") .. "}"
end

local function frames_json(frames)
  local parts = {}
  for i, f in ipairs(frames) do
    parts[i] = '{"file":' .. qtext(f.file) .. ',"line":' .. string.format("%d", f.line)
      .. ',"col":null,"func":' .. (f.func and qtext(f.func) or "null") .. '}'
  end
  return "[" .. table.concat(parts, ",") .. "]"
end

local function error_json(rep)
  local e, frames = rep.e, rep.frames or {}
  local etype, msg, ftype, data, hint, v2 = "ForeignError", nil, "error", nil, nil, nil
  local te = type(e)
  local mt = te == "table" and real_mt(e) or nil
  if mt == SYNTAX_MT then
    ftype, msg = "SyntaxError", e.message
    frames = {{file = e.file, line = e.line or 1}}
  elseif mt == V2ERR_MT then
    msg = tostring(rawget(e, "message"))
    if rawget(e, "_raw") then
      etype, ftype, v2 = wire_type(tostring(e.type)), rstr(e.foreign_type), encode(e)
    else
      etype, ftype, hint = wire_type(tostring(e.type)), nil, rstr(e.hint)
    end
  elseif te == "string" then
    msg = strip_where(e, rep.srcs or {}, frames)
  elseif te == "number" then
    msg = tostring(e)
  elseif te == "table" then
    local ty = rawget(e, "type")
    if type(ty) == "string" then ftype = ty
    elseif mt and type(rawget(mt, "__name")) == "string" then ftype = mt.__name end
    local m = rawget(e, "message")
    if m ~= nil then msg = tostring(m)
    elseif mt and rawget(mt, "__tostring") then
      local ok, s = pcall(tostring, e)
      msg = ok and tostring(s) or "(error object is a table value)"
    else
      msg = "(error object is a table value)"
    end
    local ok, d = pcall(simple_fields, e)
    if ok then data = d end
  else
    msg = "(error object is a " .. te .. " value)"
  end
  local parts = {'"type":' .. qtext(etype), '"message":' .. qtext(msg),
                 '"foreign_type":' .. (ftype and qtext(ftype) or "null"), '"trace":' .. frames_json(frames)}
  if data then parts[#parts + 1] = '"data":' .. data end
  if hint then parts[#parts + 1] = '"hint":' .. qtext(hint) end
  if v2 then parts[#parts + 1] = '"v2":' .. v2 end
  return "{" .. table.concat(parts, ",") .. "}"
end

local function simple_err(kind, msg)
  return '{"type":' .. quote(kind) .. ',"message":' .. qtext(msg) .. ',"foreign_type":null,"trace":[]}'
end

------------------------------------------------------------------------------------------------
-- Reverse calls (11.8, 13.6, 14.2)

local serve  -- forward
local give_back  -- forward

local function error_from_err(r)
  local m = getmetatable(r) == RAWOBJ and r.map or {}
  local tag = m.v2
  if getmetatable(tag) == RAWOBJ then
    local ok, e = pcall(dec, tag, 0)
    if ok and getmetatable(e) == V2ERR_MT then return e end
  end
  return v2err(v2_type(rstr(m.type) or "Error"), rstr(m.message) or "", rstr(m.hint))
end

host_call = function(target, name, is_route, ...)
  if STACK[#STACK] ~= "request" then
    local who = is_route and ("'" .. name .. "'") or ("V2 function '" .. name .. "'")
    error(v2err("Error", who .. " called outside an active V2 call: Lua called it while V2 wasn't waiting"
      .. " on Lua (a finalizer, or a function kept after its call returned); call V2 from the code V2 called,"
      .. " and return to V2 when done"), 0)
  end
  give_back()
  local a = table.pack(...)
  local parts = {}
  local mark = #COUNTED
  for i = 1, a.n do
    local ok, j = pcall(encode, a[i], "args[" .. (i - 1) .. "]")
    if not ok then rollback_to(mark); error(j, 0) end
    parts[i] = j
  end
  local id = OUT_ID + 1
  local f = '{"t":"call","id":' .. id .. ',"target":' .. target .. ',"args":[' .. table.concat(parts, ",")
    .. '],"kwargs":{}}'
  if #f > LIMIT then
    rollback_to(mark)
    error(v2err("ConvertError", too_big(#f), HINT_BIG), 0)
  end
  OUT_ID = id
  send(f)
  if a.n < 0 then error("unreachable") end   -- keeps the arguments alive until the frame is written
  STACK[#STACK + 1] = "waiting"
  -- A coroutine waiting here can't yield (coroutine.yield below): what V2 asks meanwhile runs on
  -- its stack, and a yield would leave those requests open while the outer one answers (9.7).
  local co, main = coroutine.running()
  if not main then OPEN[co] = (OPEN[co] or 0) + 1 end
  local t, m = serve(id)
  if not main then OPEN[co] = OPEN[co] - 1 end
  STACK[#STACK] = nil
  if t == "ret" then return to_lua(dec(m.map.value, 0)) end
  error(error_from_err(m.map.error), 0)
end

local function make_route_stub(route, name)
  local target = '{"route":' .. string.format("%d", route) .. '}'
  local f = function(...) return host_call(target, name, true, ...) end
  STUB_INFO[f] = {kind = "route", route = route, name = name}
  return f
end

local function mod_get(mod, name)
  if name == "default" then return mod end
  if type(mod) == "table" then return mod[name] end
  return nil
end

-- What unit `u` has by `name`: a module's; else what the table that the block returned has (`homes`), or its global.
local function unit_get(u, name)
  if u.mod then return mod_get(u.mod, name) end
  local home = u.homes[name]
  if home then return home[name] end
  return rawget(u.env, name)
end

local function make_same_stub(unit, name, route)
  local f = function(...)
    local u = UNITS[unit]
    if u then
      if u.kinds[name] == "value" then
        error(v2err("ImportError", "'" .. name .. "' is a constant — pass it in as a block arg"), 0)
      end
      local target = unit_get(u, name)
      if target == nil then error(v2err("NameError", "'" .. name .. "' is not defined in its block"), 0) end
      return target(...)
    end
    if route then return host_call('{"route":' .. string.format("%d", route) .. '}', name, true, ...) end
    error(v2err("ImportError", "'" .. name .. "' can't be called before its block loads"), 0)
  end
  STUB_INFO[f] = {kind = "same", route = route, name = name}
  return f
end

unit_target = function(unit, name)
  local u = UNITS[unit]
  if u then
    local v = unit_get(u, name)
    if v ~= nil then return v end
  end
  return make_same_stub(unit, name, nil)
end

------------------------------------------------------------------------------------------------
-- Standard input (9.9): V2's input() and every block take what comes next of it. The bytes come from V2,
-- through the function that `init` names, and what no code has read goes back before each reply and each
-- call into V2.

local STDIN = nil        -- that function, as a call's target
local HELD, AT = "", 1   -- what V2 gave, and where in it what no code has read starts

-- More of it, behind what is held: false at the end.
local function more()
  if not STDIN then return false end
  local held, at = HELD, AT
  HELD, AT = "", 1   -- not to be given back by this call
  local came = host_call(STDIN, "io.read", true, "some").data
  if came == "" then
    HELD, AT = held, at
    return false
  end
  HELD = held:sub(at) .. came
  return true
end

give_back = function()
  if AT > #HELD then return end
  local rest = HELD:sub(AT)
  HELD, AT = "", 1
  host_call(STDIN, "io.read", true, setmetatable({data = rest}, BYTES_MT))
end

local function read_line(keep)
  local from = AT
  while true do
    local at = HELD:find("\n", from, true)
    if at then
      local line = HELD:sub(AT, keep and at or at - 1)
      AT = at + 1
      return line
    end
    from = #HELD - AT + 2
    if not more() then
      local line = HELD:sub(AT)
      AT = #HELD + 1
      return line ~= "" and line or nil
    end
  end
end

-- `n` bytes, or up to the end.
local function read_bytes(n)
  local parts = {}
  repeat
    local part = HELD:sub(AT, AT + n - 1)
    parts[#parts + 1], AT, n = part, AT + #part, n - #part
  until n == 0 or not more()
  return table.concat(parts)
end

-- A numeral, read as far as it can be one, as Lua itself does.
local function read_number()
  while true do
    local from = HELD:find("%S", AT)
    local to = #HELD
    if from then
      local digits = "^[+-]?0[xX]%x*%.?%x*"
      local exponent = "^[pP][+-]?%d*"
      if not HELD:find(digits, from) then digits, exponent = "^[+-]?%d*%.?%d*", "^[eE][+-]?%d*" end
      to = select(2, HELD:find(digits, from))
      if HELD:sub(from, to):gsub("0[xX]", ""):find("%x") then to = select(2, HELD:find(exponent, to + 1)) or to end
    end
    if to < #HELD or not more() then
      AT = to + 1
      return from and tonumber(HELD:sub(from, to))
    end
  end
end

-- file:read(...) of io.stdin: a value for each format, up to the first that finds none.
local function read_formats(...)
  local n = select("#", ...)
  if n == 0 then return read_line(false) end
  local got = {}
  for i = 1, n do
    local format = select(i, ...)
    local count = math.tointeger(format)
    if type(format) == "string" then count, format = nil, format:match("^%*?(.?)") end
    if count then
      got[i] = read_bytes(count)
      if got[i] == "" and (count > 0 or AT > #HELD and not more()) then got[i] = nil end
    elseif format == "l" or format == "L" then
      got[i] = read_line(format == "L")
    elseif format == "a" then
      got[i] = read_bytes(math.maxinteger // 2)
    elseif format == "n" then
      got[i] = read_number()
    else
      error("bad argument #" .. i .. " to 'read' (invalid format)", 2)
    end
    if got[i] == nil then return table.unpack(got, 1, i) end
  end
  return table.unpack(got, 1, n)
end

------------------------------------------------------------------------------------------------
-- Request handlers

local function dir_of(p) return type(p) == "string" and p:match("^(.*)/[^/]*$") or nil end

local function set_paths(file)
  local first = {}
  local function add(d)
    if d then
      first[#first + 1] = d .. "/?.lua"
      first[#first + 1] = d .. "/?/init.lua"
    end
  end
  local d = dir_of(file)
  add(d)
  if PROJECT_ROOT and PROJECT_ROOT ~= d then add(PROJECT_ROOT) end
  if #first == 0 then return end
  local skipped, rest = {}, {}
  for _, e in ipairs(first) do skipped[e] = true end
  for e in (package.path .. ";"):gmatch("([^;]*);") do
    if e ~= "" and not skipped[e] then rest[#rest + 1] = e end
  end
  package.path = table.concat(first, ";") .. (#rest > 0 and (";" .. table.concat(rest, ";")) or "")
end

local function check_name(n, what, lang)
  local valid = type(n) == "string" and n:find("^[%a_][%w_]*$") and load("local " .. n) ~= nil
  local reserved = n == "V2" or n == "_ENV"
  if valid and not reserved then return end
  local shown = type(n) == "string" and n or tostring(n)
  local better = (type(n) == "string" and n:find("^[%a_][%w_]*$")) and (n .. "_") or "name"
  local problem = reserved and ("is reserved in @" .. lang .. " blocks") or "is not a valid Lua name"
  if what == "arg" then
    error(v2err("ValueError", "block arg '" .. shown .. "' " .. problem .. ": pass it under another name, as in @"
      .. lang .. "(" .. better .. ": …)"), 0)
  end
  error(v2err("ValueError", "@import name '" .. shown .. "' " .. problem
    .. ": import it under another name, as in @import … as " .. better .. " from …"), 0)
end

local function unit_shown(unit) return (tostring(unit):gsub(":", ".", 1)) end

local function bind_import(e, env, as)
  local unit, name, route = e.unit, e.name, e.route
  if math.type(route) ~= "integer" then route = nil end
  if type(unit) ~= "string" then
    if not route then pfail("an imports entry has neither a unit nor a route") end
    return make_route_stub(route, as)
  end
  if type(name) ~= "string" then pfail("an imports entry has a unit but no name") end
  local u = UNITS[unit]
  if u then
    if u.mod then
      local v = mod_get(u.mod, name)
      if v == nil then error(v2err("ImportError", "'" .. name .. "' is not exported by '" .. unit_shown(unit) .. "'"), 0) end
      if not obj_callable(v) then
        error(v2err("ImportError", "'" .. name .. "' is a constant — pass it in as a block arg",
          "a block imports only functions; in the block, import the module the language's own way: local "
          .. name .. " = require(\"" .. tostring(u.name) .. "\")." .. name), 0)
      end
      return v
    end
    if u.kinds[name] == "value" then
      error(v2err("ImportError", "'" .. name .. "' is a constant — pass it in as a block arg"), 0)
    end
    local v = unit_get(u, name)
    if obj_callable(v) then return v end
  end
  local stub = make_same_stub(unit, name, route)
  local pend = PENDING[unit]
  if not pend then pend = setmetatable({}, {__mode = "k"}); PENDING[unit] = pend end
  local binds = pend[env]
  if not binds then binds = {}; pend[env] = binds end
  binds[as] = {stub = stub, name = name}
  return stub
end

local function rebind(unit)
  local pend = PENDING[unit]
  local u = UNITS[unit]
  if not pend or not u then return end
  PENDING[unit] = nil
  for env, binds in next, pend do
    for as, b in next, binds do
      if rawget(env, as) == b.stub and u.kinds[b.name] == "func" then
        local v = unit_get(u, b.name)
        if obj_callable(v) then rawset(env, as, v) end
      end
    end
  end
end

-- How many characters Lua reads of `code` before it finds an error in it, and that error.
local function read_until(code, chunkname)
  local n = 0
  local _, err = load(function() n = n + 1; return code:sub(n, n) end, chunkname, "t")
  return n, err
end

-- `value`: the block's value is asked for.
local function compile(source, file, line, env, value)
  local prefix = string.rep("\n", math.max(0, line - 1))
  local chunkname = "@" .. file
  local fn, in_parens = load(prefix .. "return (" .. source .. "\n)", chunkname, "t", env)
  if not fn then
    local err
    fn, err = load(prefix .. source, chunkname, "t", env)
    if not fn then
      -- The value on the last line, as in the other languages: all it lacks is `return`.
      local before, last = source:match("^(.*[\n;]%s*)([^%s;][^\n;]-)%s*;?%s*$")
      if value then
        -- As statements, `a + * b` is wrong at its `+` already: the error is that of the reading
        -- that gets the furthest, this one, the block as an expression or its last line as one.
        local at = read_until(prefix .. source, chunkname)
        for _, code in ipairs({{"", source}, last and {before, last .. "\n"}}) do
          local n, e = read_until(prefix .. code[1] .. "return " .. code[2], chunkname)
          if not e then   -- several values, or a `;` after one
            err = in_parens:gsub("^(.-:%d+: ).*near ", "%1unexpected symbol near ")
            break
          elseif n - #"return " > at then
            at, err = n - #"return ", e
          end
        end
      end
      local l, msg = tostring(err):match("^.-:(%d+): (.*)$")
      l = tonumber(l)
      if l and msg:find("near <eof>$") then l = math.min(l, code_end(source, line)) end
      if last and load(before .. "return " .. last, "=", "t") then
        if not load("return (" .. last .. "\n)", "=", "t") then   -- several values: V2 takes one
          while not load("return {" .. last .. "}", "=", "t") do last = (last:match("^(.*)%-%-") or ""):gsub("%s+$", "") end
          last = "{" .. last .. "}"
        end
        l, msg = line + select(2, before:gsub("\n", "")), "a Lua block of several statements gives its value with return"
        if #last <= 80 then msg = msg .. ": return " .. last end
      end
      error(setmetatable({message = msg or tostring(err), file = file, line = l or line}, SYNTAX_MT), 0)
    end
  end
  KNOWN_SRC[debug.getinfo(fn, "S").short_src] = file
  CHUNKS[fn] = {line = line, code = not in_parens and source}
  return fn
end

-- An export's entry, its kind noted in `kinds`: a block's, or that of the module named `module`.
local function export_json(kinds, name, v, module)
  if obj_callable(v) then
    kinds[name] = "func"
    return '{"name":' .. quote(name) .. ',"kind":"func"}'
  end
  local ok, j = pcall(encode, v)
  if not ok then
    if getmetatable(j) == V2ERR_MT then
      j.message = (module and "'" .. name .. "' of module " .. module or "@export '" .. name .. "'") .. ": " .. j.message
    end
    error(j, 0)
  end
  kinds[name] = "value"
  return '{"name":' .. quote(name) .. ',"kind":"value","value":' .. j .. '}'
end

local HANDLERS = {}

local function id_json(id)
  if math.type(id) == "integer" then return string.format("%d", id) end
  if id == nil then return "null" end
  return raw_json(id)
end

HANDLERS.init = function(m)
  local root = m.map.project_root
  if type(root) == "string" then PROJECT_ROOT = root end
  if getmetatable(m.map.stdin) == RAWOBJ then STDIN = '{"fn":' .. id_json(m.map.stdin.map.id) .. '}' end
  local argv = m.map.argv
  if getmetatable(argv) == RAWARR then   -- as in a script that Lua runs: arg[0] is its path
    G.arg = table.move(argv, 1, argv.n, 0, {})
  end
  return ',"value":null'
end

HANDLERS.load = function(m)
  local p = m.map
  local unit, kind, lang, file, line, source = p.unit, p.kind, p.lang, p.file, p.line, p.source
  if type(lang) == "string" then TAG = lang end
  if type(source) ~= "string" or type(file) ~= "string" or math.type(line) ~= "integer" then
    pfail("a load frame without source, file or line")
  end
  set_paths(file)
  local env, nils, hasnil, argnames, imported = {}, {}, false, {}, {}
  if getmetatable(p.args) == RAWOBJ then
    for _, k in ipairs(p.args.keys) do
      check_name(k, "arg", TAG)
      argnames[k] = true
      local v = to_lua(dec(p.args.map[k], 0))
      if v == nil then nils[k] = true; hasnil = true else env[k] = v end
    end
  end
  if getmetatable(p.imports) == RAWARR then
    for i = 1, p.imports.n do
      local e = getmetatable(p.imports[i]) == RAWOBJ and p.imports[i].map or pfail("a bad imports entry")
      check_name(e.as, "import", TAG)
      local v = bind_import(e, env, e.as)
      env[e.as] = v
      imported[e.as] = v
      nils[e.as] = nil
    end
  end
  if hasnil then
    setmetatable(env, {__index = function(_, k) if nils[k] then return nil end return G[k] end})
  else
    setmetatable(env, {__index = G})
  end
  local fn = compile(source, file, line, env, p.want_value == true)
  local value = (fn())
  local vjson = "null"
  if p.want_value == true then vjson = encode(to_lua(value)) end
  local ex, missing, kinds, homes, listed, star = {}, {}, {}, {}, {}, false
  if getmetatable(p.exports) == RAWARR then
    for i = 1, p.exports.n do
      local name = p.exports[i]
      if name == "*" then star = true
      elseif type(name) == "string" and not listed[name] then
        listed[name] = true
        local v = rawget(env, name)
        if v == nil and type(value) == "table" then   -- `return M`, as a module's file ends: M's function
          v = value[name]
          homes[name] = value
        end
        if v == nil then
          missing[#missing + 1] = quote(name)
        else
          ex[#ex + 1] = export_json(kinds, name, v)
        end
      end
    end
  end
  if star then
    local names = {}
    for k, v in next, env do
      if type(k) == "string" and not listed[k] and k:sub(1, 1) ~= "_" and type(v) == "function"
        and not argnames[k] and imported[k] ~= v then
        names[#names + 1] = k
      end
    end
    table.sort(names)
    for _, k in ipairs(names) do ex[#ex + 1] = export_json(kinds, k, env[k]) end
  end
  local after
  if kind == "definition" and #missing == 0 then
    UNITS[unit] = {env = env, kinds = kinds, homes = homes}
    after = function() rebind(unit) end
  end
  return ',"value":' .. vjson .. ',"exports":[' .. table.concat(ex, ",") .. '],"missing":['
    .. table.concat(missing, ",") .. ']', after, {value, env}
end

local function load_module(name)
  if type(name) ~= "string" or name == "" then error(v2err("ImportError", "a Lua module needs a name"), 0) end
  if package.loaded[name] ~= nil then return package.loaded[name] end
  for _, searcher in ipairs(package.searchers) do
    local ok, loader = pcall(searcher, name)
    if not ok then
      local msg = tostring(loader)
      local path, l, text = msg:match("from file '(.-)':%s*.-:(%d+): (.*)$")
      if path then error(setmetatable({message = text, file = path, line = tonumber(l)}, SYNTAX_MT), 0) end
      error(msg, 0)
    end
    if type(loader) == "function" then return (require(name)) end
  end
  error(v2err("ImportError", "module '" .. name .. "' not found",
    "Lua's require found no " .. name:gsub("%.", "/") .. ".lua (or C module) on package.path and package.cpath:"
    .. " put it next to the .v2 file or in the project folder"), 0)
end

HANDLERS.module = function(m)
  local p = m.map
  local unit, name, names = p.unit, p.name, p.names
  if type(unit) == "string" then TAG = unit:match("^(.-):") or TAG end
  set_paths(p.from)
  local u = UNITS[unit]
  if not u then
    u = {mod = load_module(name), name = name, kinds = {}}
    UNITS[unit] = u
  end
  if getmetatable(names) ~= RAWARR then
    -- import lua.mod as m: the module itself, as a handle (13.5)
    local mod, t = u.mod, type(u.mod)
    if t ~= "table" and t ~= "userdata" and t ~= "function" then
      error(v2err("ImportError", "module '" .. tostring(name) .. "' gave require a " .. t .. ", not a table of its functions",
        "a module imported whole returns a table: end it with return M (M holding its functions), or import its"
        .. " functions by name: import f from " .. TAG .. "." .. tostring(name)), 0)
    end
    local B = {n = 0, size = 0}
    handle_put(B, mod)
    return ',"value":' .. table.concat(B, "", 1, B.n) .. ',"exports":[],"missing":[]', nil, mod
  end
  local ex, missing = {}, {}
  for i = 1, names.n do
    local n = names[i]
    local v = type(n) == "string" and mod_get(u.mod, n) or nil
    if v == nil then
      missing[#missing + 1] = quote(tostring(n))
    else
      ex[#ex + 1] = export_json(u.kinds, n, v, name)
    end
  end
  local extra = ""
  if #missing > 0 and type(u.mod) == "table" then
    local all = {}
    for k in next, u.mod do if type(k) == "string" and utf8.len(k) then all[#all + 1] = k end end
    table.sort(all)
    for i, k in ipairs(all) do all[i] = quote(k) end
    extra = ',"names":[' .. table.concat(all, ",") .. ']'
  end
  return ',"value":null,"exports":[' .. table.concat(ex, ",") .. '],"missing":[' .. table.concat(missing, ",")
    .. ']' .. extra, nil, u.mod
end

local function type_error(msg) error({type = "TypeError", message = msg}, 0) end

-- Lua's indexing, its metamethods included, of what can be indexed.
local function index_of(obj, k)
  local t = type(obj)
  if t == "table" or (t == "userdata" and real_mt(obj) and rawget(real_mt(obj), "__index") ~= nil) then
    return obj[k]
  end
  type_error("a Lua " .. type_name(obj) .. " has no fields")
end

local function set_index(obj, k, v)
  local t = type(obj)
  if t == "table" or (t == "userdata" and real_mt(obj) and rawget(real_mt(obj), "__newindex") ~= nil) then
    obj[k] = v
    return
  end
  type_error("a Lua " .. type_name(obj) .. " has no fields to set")
end

-- A method call passes the object as self: to a Lua function whose first parameter is self
-- (written with ':'), and to any function of userdata (14.6).
local function wants_self(obj, f)
  return type(f) == "function" and (type(obj) == "userdata" or debug.getlocal(f, 1) == "self")
end

-- h.m read as a value: the method bound to h, one function per object and method.
local function bound(obj, f)
  local per = BOUND[obj]
  if not per then per = setmetatable({}, {__mode = "k"}); BOUND[obj] = per end
  local b = per[f]
  if not b then
    b = function(...) return f(obj, ...) end
    per[f] = b
  end
  return b
end

local function call_handle(target, args, n)
  local obj = handle_entry(target.h).obj
  local f, method = obj, target.method
  if method ~= nil then
    if type(method) ~= "string" then pfail("a handle call with a bad method name") end
    f = index_of(obj, method)
    if f == nil then type_error("the Lua " .. type_name(obj) .. " has no method '" .. method .. "'") end
    CALL_NAMES[#STACK] = method
    if wants_self(obj, f) then return (f(obj, table.unpack(args, 1, n))) end
  else
    CALL_NAMES[#STACK] = false
  end
  if not obj_callable(f) then
    type_error((method and ("'" .. method .. "' of the Lua " .. type_name(obj) .. " is a ") or "a Lua ")
      .. type_name(f) .. (method and ", not a function" or " can't be called"))
  end
  return (f(table.unpack(args, 1, n)))
end

-- Iterators (11.4): a step function giving (true, item) or false at the end.
local ITER_MT = {__name = "iterator"}
local function is_sequence(t)
  local count, maxk = 0, 0
  for k in next, t do
    if math.type(k) ~= "integer" or k < 1 then return false end
    count = count + 1
    if k > maxk then maxk = k end
  end
  return maxk == count
end
local function pack_values(r)
  -- a call's values: the one value, or a list of them
  if r.n <= 2 then return r[2] == nil and NULL or r[2] end
  local l = {}
  for i = 2, r.n do l[i - 1] = r[i] == nil and NULL or r[i] end
  return setmetatable(l, LIST_MT)
end
local function make_iter(obj)
  local t, mt = type(obj), real_mt(obj)
  local pairs_mm = mt and rawget(mt, "__pairs")
  if t == "table" and not pairs_mm and is_sequence(obj) then
    -- its own items, read raw: no __index runs, so the batch has no side effects
    local i = 0
    return setmetatable({step = function()
      i = i + 1
      local v = rawget(obj, i)
      if v == nil then return false end
      return true, v
    end, batch = true, pending = {n = 0}}, ITER_MT), false
  elseif t == "table" or (t == "userdata" and pairs_mm) then
    local f, st, key = pairs(obj)
    return setmetatable({step = function()
      local k, v = f(st, key)
      if k == nil then return false end
      key = k
      return true, setmetatable({k, v == nil and NULL or v}, LIST_MT)
    end, batch = not pairs_mm, pending = {n = 0}}, ITER_MT), true
  elseif t == "function" then
    return setmetatable({step = function()
      local r = table.pack(true, obj())
      if r[2] == nil then return false end
      return true, pack_values(r)
    end, pending = {n = 0}}, ITER_MT), false
  elseif t == "thread" then
    return setmetatable({step = function()
      if coroutine.status(obj) == "dead" then return false end
      local r = table.pack(coroutine.resume(obj))
      if not r[1] then error(r[2], 0) end
      -- what it returns at its end is no item: only what it yields
      if coroutine.status(obj) == "dead" then return false end
      return true, pack_values(r)
    end, pending = {n = 0}}, ITER_MT), false
  end
  type_error("a Lua " .. type_name(obj) .. " can't be iterated")
end

-- `next` (11.4): up to n items of a batched iterator, else one; an item that doesn't encode stays
-- for the next call, which raises its error, and so does what would pass half the frame limit.
local function next_items(it, n)
  local want = it.batch and math.max(1, math.min(math.tointeger(n) or 1, 1024)) or 1
  local items = it.pending
  it.pending = {n = 0}
  while items.n < want and not it.done do
    local more, v = it.step()
    if not more then it.done = true else items.n = items.n + 1; items[items.n] = v end
  end
  local B = {n = 0, size = 0}
  put(B, '{"items":[')
  for i = 1, items.n do
    local mark, at, size = #COUNTED, B.n, B.size
    if i > 1 then put(B, ",") end
    -- at their depth inside the reply (11.4): a pair one level more, as a list
    local ok, err = pcall(enc, B, items[i], 3, "", {})
    if not ok or (i > 1 and B.size > LIMIT // 2) then
      rollback_to(mark)
      for j = at + 1, B.n do B[j] = nil end
      B.n, B.size = at, size
      if i == 1 then error(err, 0) end
      for k = i, items.n do it.pending.n = it.pending.n + 1; it.pending[it.pending.n] = items[k] end
      break
    end
  end
  put(B, '],"done":' .. ((it.done and it.pending.n == 0) and "true" or "false") .. '}')
  return table.concat(B, "", 1, B.n), items
end

HANDLERS.op = function(m)
  local p = m.map
  local op, e = p.op, handle_entry(p.h)
  local obj = e.obj
  local v
  if op == "getattr" then
    if type(p.name) ~= "string" then pfail("a getattr without a name") end
    v = index_of(obj, p.name)
    if wants_self(obj, v) then v = bound(obj, v) end
  elseif op == "setattr" then
    if type(p.name) ~= "string" then pfail("a setattr without a name") end
    set_index(obj, p.name, to_lua(dec(p.value, 0)))
    return ',"value":null'
  elseif op == "getitem" then
    v = index_of(obj, to_lua(dec(p.key, 0)))
  elseif op == "setitem" then
    set_index(obj, to_lua(dec(p.key, 0)), to_lua(dec(p.value, 0)))
    return ',"value":null'
  elseif op == "len" then
    local t, mt = type(obj), real_mt(obj)
    if t ~= "table" and not (t == "userdata" and mt and rawget(mt, "__len") ~= nil) then
      type_error("a Lua " .. type_name(obj) .. " has no length")
    end
    v = #obj
    if math.type(v) ~= "integer" then type_error("the length of the Lua " .. type_name(obj) .. " is a " .. type(v) .. ", not an integer") end
  elseif op == "str" then
    return ',"value":' .. qtext(tostring(obj))
  elseif op == "value" then
    return ',"value":' .. plain_value(obj)
  elseif op == "iter" then
    local it, mapping = make_iter(obj)
    local B = {n = 0, size = 0}
    put(B, '{"it":')
    handle_put(B, it)
    put(B, ',"mapping":' .. (mapping and "true" or "false") .. '}')
    return ',"value":' .. table.concat(B, "", 1, B.n), nil, it
  elseif op == "next" then
    if getmetatable(obj) ~= ITER_MT then type_error("a Lua " .. type_name(obj) .. " is not an iterator") end
    local body, keep = next_items(obj, p.n)
    return ',"value":' .. body, nil, keep
  else
    pfail("unknown op " .. tostring(op))
  end
  return ',"value":' .. encode(v), nil, {v}
end

HANDLERS.call = function(m)
  local p = m.map
  local target = getmetatable(p.target) == RAWOBJ and p.target.map or pfail("a call without a target")
  if target.route ~= nil or target.fn ~= nil then pfail("V2 sent a call to a route or fn target") end
  if getmetatable(p.kwargs) == RAWOBJ and #p.kwargs.keys > 0 then
    pfail("V2 sent named arguments, but this adapter has no 'kwargs' capability")
  end
  if target.h ~= nil then
    local args, n = dec_args(p.args)
    local v = call_handle(target, args, n)
    return ',"value":' .. encode(v), nil, {v, args}
  end
  local unit, name = target.unit, target.name
  CALL_NAMES[#STACK] = type(name) == "string" and name or nil
  local u = UNITS[unit]
  if not u then error(v2err("NameError", "unit " .. tostring(unit) .. " is not loaded in the Lua worker"), 0) end
  local f = unit_get(u, name)
  if f == nil then error(v2err("NameError", "'" .. tostring(name) .. "' is not defined in its block anymore"), 0) end
  local args, n = dec_args(p.args)
  local v = (f(table.unpack(args, 1, n)))
  return ',"value":' .. encode(v), nil, {v, args}
end

for _, f in pairs(HANDLERS) do HANDLER_FUNCS[f] = true end

local function dispatch(t, m)
  local idj = id_json(m.map.id)
  STACK[#STACK + 1] = "request"
  local ok, body, after, keep = xpcall(HANDLERS[t], on_error, m)
  local frame
  if ok then
    frame = '{"t":"ret","id":' .. idj .. body .. '}'
  else
    -- what the handler encoded before it failed isn't sent
    rollback_to(0)
    local rep = type(body) == "table" and body.report and body or {e = body, frames = {}, srcs = {}}
    local ok2, ej = pcall(error_json, rep)
    if not ok2 then ej = simple_err("Error", "the Lua adapter could not report an error: " .. tostring(ej)) end
    frame = '{"t":"err","id":' .. idj .. ',"error":' .. ej .. '}'
  end
  -- an error is a reply too: never past the limit (9.1), its text cut to the message
  if #frame > LIMIT then
    rollback_to(0)
    frame = '{"t":"err","id":' .. idj .. ',"error":' .. simple_err("MarshalError", too_big(#frame)) .. '}'
    after = nil
  end
  give_back()
  send(frame)
  CALL_NAMES[#STACK] = nil
  STACK[#STACK] = nil
  if keep == STACK then error("unreachable") end   -- keeps sent values alive until written (11.8)
  if after then after() end
end

local function do_bye()
  BYE = true
  out_flush(true)
  REAL.exit(0, true)   -- closes the state, so __gc finalizers run like exit handlers
end

serve = function(wait_id)
  while true do
    local line = PROTO_IN:read("L")
    if line == nil or line:sub(-1) ~= "\n" then REAL.exit(0, false) end   -- EOF: the host is gone
    local ok, m = pcall(json_parse, line)
    if not ok or getmetatable(m) ~= RAWOBJ or type(m.map.t) ~= "string" then
      bad_input("cannot parse a line from V2" .. (ok and "" or (": " .. tostring(m))), line)
    end
    local t, id = m.map.t, m.map.id
    if t == "ret" or t == "err" then
      if wait_id ~= nil and id == wait_id then return t, m end
      bad_input("got a reply to request " .. tostring(id) .. ", which is not the one waiting", line)
    elseif t == "release" then
      -- the references V2 dropped (11.1): unknown ids are ignored
      local list = m.map.h
      if getmetatable(list) == RAWARR then
        for i = 1, list.n do if math.type(list[i]) == "integer" then drop_ref(list[i]) end end
      end
    elseif t == "bye" then
      do_bye()
    elseif HANDLERS[t] then
      dispatch(t, m)
      if #STACK == 0 and STUBS_MADE >= 64 then
        STUBS_MADE = 0
        collectgarbage()
      end
    elseif id ~= nil and id ~= RAW_NULL then
      local what = "unknown frame type '" .. t .. "'"
      send('{"t":"err","id":' .. id_json(id) .. ',"error":' .. simple_err("ProtocolError", what) .. '}')
    else
      REAL.stderr:write("lua adapter: ignoring a frame of unknown type '" .. well_formed(t) .. "' without an id\n")
    end
  end
end

------------------------------------------------------------------------------------------------
-- Keeping user code off the protocol stream (9.9)

local FAKE_METHODS = {}
local FAKE_MT = {__name = "FILE*", __index = FAKE_METHODS}
FAKE_MT.__tostring = function(f) return "file (V2 " .. (f.stream or "stdin") .. ")" end
FAKE_MT.__close = function() end   -- `local f <close> = io.stdin`: Lua leaves it open too
local FAKE_OUT = setmetatable({stream = "stdout"}, FAKE_MT)
local FAKE_ERR = setmetatable({stream = "stderr"}, FAKE_MT)
local FAKE_IN = setmetatable({stream = nil}, FAKE_MT)
local CUR_OUT, CUR_IN = FAKE_OUT, FAKE_IN

function FAKE_METHODS.write(self, ...)
  if not self.stream then return nil, "Bad file descriptor", 9 end
  for i = 1, select("#", ...) do
    local v = select(i, ...)
    local tv = type(v)
    local s
    if tv == "string" then s = v
    elseif tv == "number" then s = math.type(v) == "integer" and string.format("%d", v) or string.format("%.14g", v)
    else error(string.format("bad argument #%d to 'write' (string expected, got %s)", i, tv), 2) end
    out_write(self.stream, s)
  end
  return self
end
function FAKE_METHODS.read(self, ...)
  if self.stream then return nil, "Bad file descriptor", 9 end
  return read_formats(...)
end
function FAKE_METHODS.lines(self, ...)
  if self.stream then error("file is not readable", 2) end
  local formats = table.pack(...)
  return function() return read_formats(table.unpack(formats, 1, formats.n)) end
end
function FAKE_METHODS.flush(self)
  if BYE or STACK[#STACK] == "request" then out_flush(false) end
  return self
end
function FAKE_METHODS.close() return nil, "cannot close standard file" end
function FAKE_METHODS.setvbuf() return true end
function FAKE_METHODS.seek() return nil, "Illegal seek", 29 end

G.print = function(...)
  local n = select("#", ...)
  local parts = {}
  for i = 1, n do parts[i] = tostring((select(i, ...))) end
  out_write("stdout", table.concat(parts, "\t", 1, n) .. "\n")
end
io.stdout, io.stderr, io.stdin = FAKE_OUT, FAKE_ERR, FAKE_IN
io.write = function(...) return CUR_OUT:write(...) end
io.read = function(...) return CUR_IN:read(...) end
io.lines = function(name, ...)
  if name == nil then return CUR_IN:lines(...) end
  return REAL.lines(name, ...)
end
-- What io.output and io.input take: a file, or the name of one to open.
local function opened(f, mode)
  if type(f) ~= "string" then return f end
  local h, err = REAL.open(f, mode)
  if not h then error(err, 3) end   -- at the caller of io.output or io.input
  return h
end
io.output = function(f)
  if f ~= nil then CUR_OUT = opened(f, "w") end
  return CUR_OUT
end
io.input = function(f)
  if f ~= nil then CUR_IN = opened(f, "r") end
  return CUR_IN
end
io.close = function(f)
  f = f or CUR_OUT
  return f:close()
end
io.type = function(f)
  if getmetatable(f) == FAKE_MT then return "file" end
  return REAL.iotype(f)
end
io.popen = function(cmd, mode)
  mode = mode or "r"
  if type(cmd) == "string" then
    cmd = "exec" .. (mode:sub(1, 1) == "w" and " 1>&2" or CHILD_IN) .. FD_CLOSE .. "\n" .. cmd
  end
  return REAL.popen(cmd, mode)
end
os.execute = function(cmd)
  if type(cmd) ~= "string" then return REAL.execute(cmd) end
  return REAL.execute("exec 1>&2" .. CHILD_IN .. FD_CLOSE .. "\n" .. cmd)
end
debug.debug = function()   -- C's own: it would read past V2, and take more than its lines
  error("debug.debug() can't ask in a block: read a line with io.read(), and run it with load()", 2)
end
os.exit = function(...)
  local code = ...
  local shown = select("#", ...) == 0 and "" or tostring(code)
  local n = (code == nil or code == true) and 0 or (code == false and 1) or math.tointeger(code) or 1
  n = (n + 0x80000000) % 0x100000000 - 0x80000000 -- the 32 bits that Lua itself takes of it
  error({message = "os.exit(" .. shown .. ") can't end V2's Lua worker; raise an error instead, or end the program"
    .. " with V2's exit(" .. n .. ")", exit_code = n}, 2)
end
local real_yield = coroutine.yield
coroutine.yield = function(...)
  if (OPEN[coroutine.running()] or 0) > 0 then
    error("attempt to yield across a call into V2 (the coroutine is still in a V2 function it called)", 2)
  end
  return real_yield(...)
end

G.V2 = {
  null = NULL,
  list = function(t) return setmetatable(t or {}, LIST_MT) end,
  dict = function(t) return setmetatable(t or {}, {__v2 = "dict", __name = "v2.dict"}) end,
  bytes = function(s)
    if type(s) ~= "string" then error("V2.bytes takes a string", 2) end
    return setmetatable({data = s}, BYTES_MT)
  end,
  isbytes = function(x) return type(x) == "table" and getmetatable(x) == BYTES_MT end,
  iserror = function(x) return type(x) == "table" and getmetatable(x) == V2ERR_MT end,
}

------------------------------------------------------------------------------------------------
-- Start: hello (9.3), then serve

local function own_pid()
  local f = REAL.open("/proc/self/stat", "r")
  if f then
    local n = f:read("n")
    f:close()
    if math.type(n) == "integer" then return n end
  end
  return 0
end

PROTO_OUT:setvbuf("full")
-- At the end, Lua runs finalizers newest first, so this one runs after every finalizer of the
-- user's: what they wrote, a last line without its line break too, goes out then (9.10).
local LAST_FLUSH = setmetatable({}, {__gc = function()
  if BYE then out_flush(true) end
end})
raw_write('{"t":"hello","vep":1,"version":' .. quote(_VERSION:match("%d+%.%d+") or _VERSION) .. ',"pid":'
  .. own_pid() .. ',"caps":["modules","handles","reverse"]}')
serve(nil)
if LAST_FLUSH then error("unreachable") end   -- keeps it alive until the end
