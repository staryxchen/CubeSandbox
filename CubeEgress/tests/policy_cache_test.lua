-- Unit tests for CubeEgress worker-local policy caching, multi-worker
-- version invalidation, compiled rule matchers, and admin redaction parity.
--
-- Run from CubeEgress/:
--   luajit tests/policy_cache_test.lua

package.path = "lua/?.lua;" .. package.path

-- ---------- minimal pure-Lua JSON codec ----------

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
        pos = pos + 1
        local chunks = {}
        local start = pos
        while pos <= len do
            local b = string.byte(str, pos)
            if b == 34 then
                chunks[#chunks + 1] = string.sub(str, start, pos - 1)
                pos = pos + 1
                return table.concat(chunks)
            elseif b == 92 then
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
        if string.byte(str, pos) == 93 then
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
        if string.byte(str, pos) == 125 then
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

-- ---------- test harness / mocks ----------

local decode_calls = 0
local policy_store_gets = 0
local err_logs = {}
local req_headers = {}
local response_body = nil
local response_status = nil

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
                final = function() return string.sub(buf .. "abcd", 1, 4) end,
            }
        end,
    }
end

local FakeDict = {}
FakeDict.__index = FakeDict
function FakeDict:new(opts)
    return setmetatable({
        data = {},
        fail_incr = false,
        on_get = opts and opts.on_get or nil,
    }, self)
end
function FakeDict:get(k)
    if self.on_get then self.on_get(k) end
    return self.data[k]
end
function FakeDict:set(k, v)
    self.data[k] = v
    return true
end
function FakeDict:add(k, v)
    if self.data[k] ~= nil then return false, "exists" end
    self.data[k] = v
    return true
end
function FakeDict:delete(k)
    self.data[k] = nil
end
function FakeDict:incr(k, v, init)
    if self.fail_incr then
        return nil, "no memory"
    end
    self.data[k] = (self.data[k] or init or 0) + v
    return self.data[k]
end

local policy_store = FakeDict:new({
    on_get = function() policy_store_gets = policy_store_gets + 1 end,
})
local meta_store = FakeDict:new()
local egress_metrics = FakeDict:new()
meta_store:set("bootstrap_status", "ready")

local function reset_ngx_request(overrides)
    req_headers = {}
    response_body = nil
    response_status = nil
    ngx.ctx = {}
    ngx.header = {}
    ngx.status = 200
    ngx.var = {
        remote_addr = "169.254.68.10",
        ssl_server_name = "api.example.com",
        http_host = "api.example.com",
        request_method = "GET",
        uri = "/v1/items",
        server_addr = "93.184.216.34",
        server_port = "443",
        scheme = "https",
    }
    if overrides then
        for k, v in pairs(overrides) do
            ngx.var[k] = v
        end
    end
end

_G.ngx = {
    ERR = 4,
    WARN = 5,
    NOTICE = 6,
    shared = {
        policy_store = policy_store,
        meta_store = meta_store,
        egress_metrics = egress_metrics,
    },
    var = {},
    ctx = {},
    header = {},
    status = 200,
    req = {
        get_method = function() return ngx.var.request_method end,
        clear_header = function(k) req_headers[k] = nil end,
        set_header = function(k, v) req_headers[k] = v end,
    },
    worker = { id = function() return 0 end },
    log = function(level, ...)
        if level == ngx.ERR then
            local parts = {}
            for i = 1, select("#", ...) do
                parts[i] = tostring(select(i, ...))
            end
            err_logs[#err_logs + 1] = table.concat(parts)
        end
    end,
    say = function(s) response_body = s end,
    exit = function(code) response_status = code; return code end,
}

-- Load a fresh independent worker instance (separate worker-local cache,
-- same shared ngx.shared dicts).
local function spawn_worker()
    package.loaded["policy"] = nil
    package.loaded["access_phase"] = nil
    package.loaded["admin"] = nil
    local p = require "policy"
    local a = require "access_phase"
    local adm = require "admin"
    return { policy = p, access = a, admin = adm }
end

local function assert_eq(actual, expected, msg)
    if actual ~= expected then
        error(string.format("%s: expected %s, got %s",
            msg or "assertion failed", tostring(expected), tostring(actual)))
    end
end

local function sample_policy(policy_id, host, allow, secret)
    return {
        policy_id = policy_id,
        rules = {
            {
                id = "r1",
                match = {
                    sni = host,
                    host = host,
                    method = { "get", "post" },
                    path = "/v1/*",
                    scheme = "https",
                },
                action = {
                    allow = allow,
                    audit = "metadata",
                    inject = secret and {
                        {
                            header = "Authorization",
                            secret = secret,
                            format = "Bearer ${SECRET}",
                        },
                    } or nil,
                },
            },
        },
    }
end

-- ---------- 1. is_valid_sandbox_ip ----------

local w1 = spawn_worker()
local w2 = spawn_worker()

assert(w1.policy.is_valid_sandbox_ip("169.254.68.10") == true)
assert(w1.policy.is_valid_sandbox_ip("0.0.0.0") == true)
assert(w1.policy.is_valid_sandbox_ip("255.255.255.255") == true)
assert(w1.policy.is_valid_sandbox_ip("010.0.0.1") == false, "leading zero rejected")
assert(w1.policy.is_valid_sandbox_ip("10.0.0.256") == false, "octet > 255 rejected")
assert(w1.policy.is_valid_sandbox_ip("10.0.0") == false, "3 octets rejected")
assert(w1.policy.is_valid_sandbox_ip(12345) == false, "non-string rejected")

-- ---------- 2. Cache hit avoids cjson.decode & policy_store:get ----------

local ip = "169.254.68.10"
local ok, err = w1.policy.put(ip, sample_policy("pol-v1", "API.Example.COM", true, "top-secret-1"))
assert(ok, err)

-- Writing worker already warmed its local cache on put().
decode_calls = 0
policy_store_gets = 0
for _ = 1, 20 do
    local p, gerr = w1.policy.get(ip)
    assert(not gerr and p and p.policy_id == "pol-v1")
    local cp, compiled, cerr = w1.policy.get_compiled(ip)
    assert(not cerr and cp and cp.policy_id == "pol-v1" and #compiled == 1)
end
assert_eq(decode_calls, 0, "w1 cache hit must avoid cjson.decode")
assert_eq(policy_store_gets, 0, "w1 cache hit must avoid policy_store:get")

-- Second worker misses once (1 decode), then hits cache with 0 decodes.
decode_calls = 0
policy_store_gets = 0
local p2, err2 = w2.policy.get(ip)
assert(not err2 and p2 and p2.policy_id == "pol-v1")
assert_eq(decode_calls, 1, "w2 first lookup should decode once")
assert_eq(policy_store_gets, 1, "w2 first lookup should read policy_store once")

decode_calls = 0
policy_store_gets = 0
for _ = 1, 20 do
    reset_ngx_request({ remote_addr = ip })
    w2.access.decide()
    assert_eq(ngx.ctx.cube_decision.allow, true, "w2 decide should allow")
    assert_eq(ngx.ctx.cube_decision.policy_id, "pol-v1", "w2 decide policy_id")
    assert_eq(req_headers["Authorization"], "Bearer top-secret-1", "w2 injected header")
end
assert_eq(decode_calls, 0, "w2 repeated decide() must avoid cjson.decode")
assert_eq(policy_store_gets, 0, "w2 repeated decide() must avoid policy_store:get")

-- ---------- 3. Multi-worker invalidation on put, patch, delete ----------

-- 3a. put() on w1 invalidates w2 immediately.
ok, err = w1.policy.put(ip, sample_policy("pol-v2", "api.example.com", false, nil))
assert(ok, err)

decode_calls = 0
reset_ngx_request({ remote_addr = ip })
w2.access.decide()
assert_eq(decode_calls, 1, "w2 must reload once after w1 put")
assert_eq(ngx.ctx.cube_decision.allow, false, "w2 must immediately enforce updated deny policy")
assert_eq(ngx.ctx.cube_decision.policy_id, "pol-v2", "w2 must see pol-v2")

decode_calls = 0
reset_ngx_request({ remote_addr = ip })
w2.access.decide()
assert_eq(decode_calls, 0, "w2 must cache pol-v2 after reload")

-- 3b. patch() on w1 invalidates w2 immediately.
ok, err = w1.policy.patch(ip, {
    id = "r1",
    match = { sni = "api.example.com", host = "api.example.com", path = "/v1/*", scheme = "https" },
    action = { allow = true, audit = "full" },
})
assert(ok, err)

decode_calls = 0
reset_ngx_request({ remote_addr = ip })
w2.access.decide()
assert_eq(decode_calls, 1, "w2 must reload once after w1 patch")
assert_eq(ngx.ctx.cube_decision.allow, true, "w2 must see patched allow rule")
assert_eq(ngx.ctx.cube_decision.audit_level, "full", "w2 must see patched audit level")

-- 3c. Failed patch() leaves worker-local cache clean.
local before_p = w1.policy.get(ip)
assert_eq(#before_p.rules, 1, "before failed patch rule count")

-- Invalid rule (missing action.allow boolean) must fail validation in put().
local pok, perr = w1.policy.patch(ip, {
    id = "r-bad",
    match = { host = "bad.example.com" },
    action = { audit = "metadata" },
})
assert(not pok and perr, "invalid patch must fail")

-- Verify cached policy and compiled rules on w1 were NOT mutated by failed patch.
local after_p, after_compiled = w1.policy.get_compiled(ip)
assert_eq(#after_p.rules, 1, "failed patch must not append to cached policy.rules")
assert_eq(#after_compiled, 1, "failed patch must not change compiled rules")
assert_eq(after_p.rules[1].id, "r1", "existing rule intact")

-- Also test failed replace of existing rule id.
pok, perr = w1.policy.patch(ip, {
    id = "r1",
    match = { host = "api.example.com", port = 8443 }, -- port without scheme -> invalid
    action = { allow = true },
})
assert(not pok and perr, "invalid rule replacement must fail")
after_p = w1.policy.get(ip)
assert_eq(after_p.rules[1].match.port, nil, "failed replace must not mutate cached rule")

-- 3d. delete() on w1 invalidates w2 immediately.
ok, err = w1.policy.delete(ip)
assert(ok, err)

reset_ngx_request({ remote_addr = ip })
w2.access.decide()
assert_eq(ngx.ctx.cube_decision.allow, false, "w2 must deny after w1 delete")
assert_eq(ngx.ctx.cube_decision.reason, "no_policy_for_sandbox", "w2 must see deleted policy")
assert_eq(w2.policy.get(ip), nil, "w2 policy.get must return nil after delete")

-- ---------- 4. Nil lookups do not cache or evict active policies ----------

ok, err = w1.policy.put(ip, sample_policy("pol-active", "api.example.com", true, "secret-active"))
assert(ok, err)
assert(w2.policy.get(ip) ~= nil)

-- Probe >2048 unknown IPs; must not evict the cached active policy.
for i = 1, 2500 do
    local unknown_ip = string.format("10.1.%d.%d", math.floor(i / 250), (i % 250) + 1)
    local up, uerr = w2.policy.get(unknown_ip)
    assert(up == nil and uerr == nil, "unknown IP should return nil, nil")
end

decode_calls = 0
policy_store_gets = 0
local active_p = w2.policy.get(ip)
assert_eq(active_p.policy_id, "pol-active", "active policy must still be cached")
assert_eq(decode_calls, 0, "unknown IP lookups must not evict active policy")
assert_eq(policy_store_gets, 0, "active policy must still be served from local cache")

-- ---------- 5. meta_store:incr failure bypasses cache safely ----------

err_logs = {}
meta_store.fail_incr = true

ok, err = w1.policy.put(ip, sample_policy("pol-oom", "api.example.com", false, nil))
assert(ok, "put should still succeed when meta_store:incr fails: " .. tostring(err))
assert(#err_logs >= 1, "meta_store:incr failure must log an error")

-- Both w1 and w2 must bypass stale cached pol-active and see pol-oom.
local oom_p1 = w1.policy.get(ip)
local oom_p2 = w2.policy.get(ip)
assert_eq(oom_p1.policy_id, "pol-oom", "w1 must bypass cache on meta_store OOM")
assert_eq(oom_p2.policy_id, "pol-oom", "w2 must bypass cache on meta_store OOM")

-- Delete while meta_store:incr fails must also invalidate both workers.
err_logs = {}
ok, err = w1.policy.delete(ip)
assert(ok, err)
assert(#err_logs >= 1, "delete meta_store:incr failure must log an error")
assert_eq(w1.policy.get(ip), nil, "w1 must see nil after delete during OOM")
assert_eq(w2.policy.get(ip), nil, "w2 must see nil after delete during OOM")

meta_store.fail_incr = false

-- ---------- 6. admin.lua output schema unchanged & cache unmutated ----------

ok, err = w1.policy.put(ip, sample_policy("pol-admin", "api.example.com", true, "live-secret-value"))
assert(ok, err)

reset_ngx_request({
    request_method = "GET",
    uri = "/admin/v1/policies/" .. ip,
})
w1.admin.dispatch()
assert_eq(response_status, 200, "GET /admin/v1/policies/<ip> status")
local decoded_resp = json_decode(response_body)
assert_eq(decoded_resp.policy_id, "pol-admin", "admin response policy_id")
assert_eq(#decoded_resp.rules, 1, "admin response rule count")
assert_eq(decoded_resp.rules[1].action.inject[1].secret, "***REDACTED***", "admin redacts secret")
assert_eq(decoded_resp.rules[1].action.inject[1].secret_ref_synthetic, nil, "admin strips synthetic ref")
assert_eq(decoded_resp.compiled, nil, "no compiled field leaked in admin response")
assert_eq(decoded_resp.version, nil, "no version field leaked in admin response")

-- Cached live policy must retain real secret and synthetic ref.
local live_p, live_compiled = w1.policy.get_compiled(ip)
assert_eq(live_p.rules[1].action.inject[1].secret, "live-secret-value", "live cache secret preserved")
assert(live_p.rules[1].action.inject[1].secret_ref_synthetic ~= nil, "live cache synthetic ref preserved")
assert_eq(live_compiled[1].inject[1].secret, "live-secret-value", "compiled inject secret preserved")

-- ---------- 7. Compiled matcher parity across all match features ----------

local rich_policy = {
    policy_id = "pol-rich",
    rules = {
        {
            -- Port-less deny is port-agnostic (must catch custom port 8443).
            id = "deny-evil",
            match = { host = "*.EVIL.COM" },
            action = { allow = false },
        },
        {
            -- Scheme-only deny catches any port for http.
            id = "deny-http-internal",
            match = { host = "internal.corp", scheme = "HTTP" },
            action = { allow = false },
        },
        {
            -- Custom port allow.
            id = "allow-custom-port",
            match = { sni = "api.corp.io", host = "api.corp.io", port = 8443, scheme = "https", method = { "post" }, path = "/rpc/*" },
            action = { allow = true },
        },
        {
            -- Exact path + catch-all host "*."
            id = "allow-health",
            match = { host = "*.", path = "/healthz", method = { "GET" } },
            action = { allow = true },
        },
    },
}
ok, err = w1.policy.put(ip, rich_policy)
assert(ok, err)

-- Subdomain matches *.EVIL.COM on custom port -> denied.
reset_ngx_request({ remote_addr = ip, ssl_server_name = "sub.evil.com", http_host = "SUB.evil.com:8443", server_port = "8443", scheme = "https", request_method = "GET", uri = "/healthz" })
w1.access.decide()
assert_eq(ngx.ctx.cube_decision.allow, false, "subdomain of *.evil.com denied")
assert_eq(ngx.ctx.cube_decision.rule_id, "deny-evil")

-- Apex evil.com does NOT match *.EVIL.COM -> falls through to allow-health on /healthz:443.
reset_ngx_request({ remote_addr = ip, ssl_server_name = "evil.com", http_host = "evil.com", server_port = "443", scheme = "https", request_method = "GET", uri = "/healthz" })
w1.access.decide()
assert_eq(ngx.ctx.cube_decision.allow, true, "apex evil.com skips *.evil.com wildcard")
assert_eq(ngx.ctx.cube_decision.rule_id, "allow-health")

-- Scheme-only deny catches http on custom port 8080.
reset_ngx_request({ remote_addr = ip, ssl_server_name = nil, http_host = "internal.corp:8080", server_port = "8080", scheme = "http", request_method = "GET", uri = "/healthz" })
w1.access.decide()
assert_eq(ngx.ctx.cube_decision.allow, false, "scheme-only http deny catches :8080")
assert_eq(ngx.ctx.cube_decision.rule_id, "deny-http-internal")

-- Custom port allow matches POST /rpc/run on 8443/https.
reset_ngx_request({ remote_addr = ip, ssl_server_name = "API.CORP.IO", http_host = "api.corp.io:8443", server_port = "8443", scheme = "https", request_method = "POST", uri = "/rpc/run" })
w1.access.decide()
assert_eq(ngx.ctx.cube_decision.allow, true, "custom port allow matches")
assert_eq(ngx.ctx.cube_decision.rule_id, "allow-custom-port")

-- Wrong method (GET instead of POST) misses allow-custom-port -> default deny.
reset_ngx_request({ remote_addr = ip, ssl_server_name = "api.corp.io", http_host = "api.corp.io:8443", server_port = "8443", scheme = "https", request_method = "GET", uri = "/rpc/run" })
w1.access.decide()
assert_eq(ngx.ctx.cube_decision.allow, false, "wrong method denied")
assert_eq(ngx.ctx.cube_decision.reason, "no_rule_match")

-- ---------- 8. resty.lrucache integration ----------

local lru_created_size = nil
package.preload["resty.lrucache"] = function()
    return {
        new = function(size)
            lru_created_size = size
            local map = {}
            return {
                get = function(_, k) return map[k] end,
                set = function(_, k, v) map[k] = v end,
                delete = function(_, k) map[k] = nil end,
                flush_all = function(_) map = {} end,
            }
        end,
    }
end
local w3 = spawn_worker()
assert_eq(lru_created_size, 2048, "policy.lua must allocate resty.lrucache with 2048 entries")
assert_eq(w3.policy.get(ip).policy_id, "pol-rich", "w3 with resty.lrucache reads policy")

print("policy_cache_test: PASS")
