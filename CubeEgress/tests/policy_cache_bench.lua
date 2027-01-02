-- Benchmark for CubeEgress access_phase.decide() policy lookup and rule matching.
-- Runs 50,000 decide() calls against a 10-rule policy with 2048-byte inline secrets
-- (matching the nginx.conf policy_store sizing profile) and reports elapsed time,
-- average latency, throughput, and cjson.decode invocation count.
--
-- Usage (from CubeEgress/):
--   luajit tests/policy_cache_bench.lua

package.path = "lua/?.lua;" .. package.path

-- Minimal pure-Lua JSON encoder/decoder for standalone LuaJIT runs.
local function json_escape(s)
    return (s:gsub('[\\"%z\1-\31]', function(c)
        if c == "\\" then return "\\\\"
        elseif c == '"' then return '\\"'
        elseif c == "\n" then return "\\n"
        elseif c == "\r" then return "\\r"
        elseif c == "\t" then return "\\t"
        else return string.format("\\u%04x", string.byte(c)) end
    end))
end

local function is_array(t)
    local n = 0
    for k in pairs(t) do
        if type(k) ~= "number" or k < 1 or math.floor(k) ~= k then
            return false
        end
        if k > n then n = k end
    end
    for i = 1, n do
        if t[i] == nil then return false end
    end
    return n > 0
end

local function json_encode(v)
    local tv = type(v)
    if tv == "nil" then return "null"
    elseif tv == "boolean" then return v and "true" or "false"
    elseif tv == "number" then return tostring(v)
    elseif tv == "string" then return '"' .. json_escape(v) .. '"'
    elseif tv == "table" then
        local out = {}
        if is_array(v) then
            for i = 1, #v do
                out[i] = json_encode(v[i])
            end
            return "[" .. table.concat(out, ",") .. "]"
        else
            for k, val in pairs(v) do
                out[#out + 1] = '"' .. json_escape(tostring(k)) .. '":' .. json_encode(val)
            end
            return "{" .. table.concat(out, ",") .. "}"
        end
    end
    return nil, "unsupported type: " .. tv
end

local function json_decode(str)
    if type(str) ~= "string" then return nil, "expected string" end
    local pos = 1
    local len = #str

    local function skip_ws()
        while pos <= len do
            local b = string.byte(str, pos)
            if b == 32 or b == 9 or b == 10 or b == 13 then
                pos = pos + 1
            else
                break
            end
        end
    end

    local parse_value

    local function parse_string()
        pos = pos + 1 -- skip opening quote
        local chunks = {}
        local start = pos
        while pos <= len do
            local b = string.byte(str, pos)
            if b == 34 then -- '"'
                chunks[#chunks + 1] = string.sub(str, start, pos - 1)
                pos = pos + 1
                return table.concat(chunks)
            elseif b == 92 then -- '\'
                chunks[#chunks + 1] = string.sub(str, start, pos - 1)
                pos = pos + 1
                local esc = string.sub(str, pos, pos)
                if esc == '"' or esc == "\\" or esc == "/" then
                    chunks[#chunks + 1] = esc
                elseif esc == "n" then chunks[#chunks + 1] = "\n"
                elseif esc == "r" then chunks[#chunks + 1] = "\r"
                elseif esc == "t" then chunks[#chunks + 1] = "\t"
                elseif esc == "b" then chunks[#chunks + 1] = "\b"
                elseif esc == "f" then chunks[#chunks + 1] = "\f"
                elseif esc == "u" then
                    local hex = string.sub(str, pos + 1, pos + 4)
                    chunks[#chunks + 1] = string.char(tonumber(hex, 16) % 256)
                    pos = pos + 4
                else
                    return nil, "invalid escape"
                end
                pos = pos + 1
                start = pos
            else
                pos = pos + 1
            end
        end
        return nil, "unterminated string"
    end

    local function parse_array()
        pos = pos + 1
        local arr = {}
        skip_ws()
        if string.byte(str, pos) == 93 then -- ']'
            pos = pos + 1
            return arr
        end
        while true do
            skip_ws()
            local v, err = parse_value()
            if err then return nil, err end
            arr[#arr + 1] = v
            skip_ws()
            local b = string.byte(str, pos)
            if b == 93 then
                pos = pos + 1
                return arr
            elseif b == 44 then
                pos = pos + 1
            else
                return nil, "expected ',' or ']'"
            end
        end
    end

    local function parse_object()
        pos = pos + 1
        local obj = {}
        skip_ws()
        if string.byte(str, pos) == 125 then -- '}'
            pos = pos + 1
            return obj
        end
        while true do
            skip_ws()
            if string.byte(str, pos) ~= 34 then
                return nil, "expected string key"
            end
            local k, kerr = parse_string()
            if kerr then return nil, kerr end
            skip_ws()
            if string.byte(str, pos) ~= 58 then
                return nil, "expected ':'"
            end
            pos = pos + 1
            skip_ws()
            local v, verr = parse_value()
            if verr then return nil, verr end
            obj[k] = v
            skip_ws()
            local b = string.byte(str, pos)
            if b == 125 then
                pos = pos + 1
                return obj
            elseif b == 44 then
                pos = pos + 1
            else
                return nil, "expected ',' or '}'"
            end
        end
    end

    parse_value = function()
        skip_ws()
        local b = string.byte(str, pos)
        if not b then return nil, "unexpected EOF" end
        if b == 34 then return parse_string()
        elseif b == 123 then return parse_object()
        elseif b == 91 then return parse_array()
        elseif string.sub(str, pos, pos + 3) == "true" then
            pos = pos + 4
            return true
        elseif string.sub(str, pos, pos + 4) == "false" then
            pos = pos + 5
            return false
        elseif string.sub(str, pos, pos + 3) == "null" then
            pos = pos + 4
            return nil
        else
            local num_str = string.match(str, "^-?%d+%.?%d*[eE]?[+-]?%d*", pos)
            if not num_str or num_str == "" then
                return nil, "unexpected token at " .. pos
            end
            pos = pos + #num_str
            return tonumber(num_str)
        end
    end

    return parse_value()
end

local decode_calls = 0
package.preload["cjson.safe"] = function()
    return {
        encode = json_encode,
        decode = function(s)
            decode_calls = decode_calls + 1
            return json_decode(s)
        end,
    }
end

package.preload["resty.openssl.digest"] = function()
    return {
        new = function()
            local buf = ""
            return {
                update = function(_, v) buf = buf .. tostring(v); return true end,
                final = function() return string.sub(buf .. "0000", 1, 4) end,
            }
        end,
    }
end

local FakeDict = {}
FakeDict.__index = FakeDict
function FakeDict:new() return setmetatable({ data = {} }, self) end
function FakeDict:get(k) return self.data[k] end
function FakeDict:set(k, v) self.data[k] = v; return true end
function FakeDict:add(k, v)
    if self.data[k] ~= nil then return false, "exists" end
    self.data[k] = v
    return true
end
function FakeDict:delete(k) self.data[k] = nil end
function FakeDict:incr(k, v, init)
    self.data[k] = (self.data[k] or init or 0) + v
    return self.data[k]
end

local policy_store = FakeDict:new()
local meta_store = FakeDict:new()
local egress_metrics = FakeDict:new()
meta_store:set("bootstrap_status", "ready")

local headers = {}
_G.ngx = {
    ERR = 4,
    WARN = 5,
    NOTICE = 6,
    shared = {
        policy_store = policy_store,
        meta_store = meta_store,
        egress_metrics = egress_metrics,
    },
    var = {
        remote_addr = "169.254.68.6",
        ssl_server_name = "api-10.example.com",
        http_host = "api-10.example.com",
        request_method = "POST",
        uri = "/v1/chat/completions",
        server_addr = "93.184.216.34",
        server_port = "443",
        scheme = "https",
    },
    ctx = {},
    req = {
        clear_header = function(k) headers[k] = nil end,
        set_header = function(k, v) headers[k] = v end,
    },
    worker = { id = function() return 0 end },
    log = function() end,
    exit = function(code) return code end,
}

local policy = require "policy"
local access = require "access_phase"

-- Build a 10-rule policy with 2048-byte inline secrets (matching nginx.conf sizing).
local secret_2048 = string.rep("S", 2048)
local rules = {}
for i = 1, 9 do
    rules[i] = {
        id = "rule-" .. i,
        match = {
            sni = "*.svc-" .. i .. ".Example.COM",
            host = "*.svc-" .. i .. ".Example.COM",
            method = { "get", "post", "put" },
            path = "/v1/service-" .. i .. "/*",
            scheme = "https",
        },
        action = {
            allow = true,
            audit = "metadata",
            inject = {
                {
                    header = "Authorization",
                    secret = secret_2048,
                    format = "Bearer ${SECRET}",
                },
            },
        },
    }
end
-- 10th rule matches our benchmark request (worst-case linear scan of all 10 rules).
rules[10] = {
    id = "rule-10",
    match = {
        sni = "API-10.Example.COM",
        host = "API-10.Example.COM",
        method = { "get", "post" },
        path = "/v1/chat/*",
        scheme = "https",
    },
    action = {
        allow = true,
        audit = "metadata",
        inject = {
            {
                header = "Authorization",
                secret = secret_2048,
                format = "Bearer ${SECRET}",
            },
        },
    },
}

local ok, err = policy.put("169.254.68.6", {
    policy_id = "bench-sandbox-1",
    rules = rules,
})
assert(ok, "policy.put failed: " .. tostring(err))

-- Warm up 1 request (and verify decision).
access.decide()
assert(ngx.ctx.cube_decision and ngx.ctx.cube_decision.allow == true, "expected allow")
assert(ngx.ctx.cube_decision.rule_id == "rule-10", "expected rule-10")
assert(headers["Authorization"] == "Bearer " .. secret_2048, "expected injected secret")

local ITERATIONS = 50000
decode_calls = 0

local t0 = os.clock()
for _ = 1, ITERATIONS do
    ngx.ctx = {}
    access.decide()
end
local elapsed = os.clock() - t0

local avg_us = (elapsed / ITERATIONS) * 1e6
local rps = ITERATIONS / elapsed

print(string.format(
    "policy_cache_bench: iterations=%d elapsed=%.4fs avg=%.2fus/req throughput=%.0f req/s cjson_decodes=%d",
    ITERATIONS, elapsed, avg_us, rps, decode_calls
))
