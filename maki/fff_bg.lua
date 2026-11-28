-- FFF daemon bridge. The daemon speaks newline-delimited JSON over a Unix
-- socket; one connection per request, so there is nothing to correlate and
-- no shared mutable state. The daemon itself is spawned via jobstart with
-- argv (no shell), stdout discarded, stderr appended to err.log.
local STATE_DIR_PARENT = maki.env.state_dir() or "/tmp"

local cwd = maki.uv.cwd() or "."

local function hash_path(s)
    local h = 5381
    for i = 1, #s do
        h = (h * 33 + s:byte(i)) % 4294967296
    end
    return string.format("%x", h)
end

local hash = hash_path(cwd)
local STATE_DIR = STATE_DIR_PARENT .. "/fff-bg/" .. hash
local SOCK = STATE_DIR .. "/fff-bg.sock"
local ERR_LOG = STATE_DIR .. "/err.log"
local JOB_NAME = "fff-bg-" .. hash

local daemon_job = nil

-- Resolution order: $FFF_BG_BIN, then "fff-bg" from PATH.
local function daemon_bin()
    local ok, v = pcall(maki.uv.os_getenv, "FFF_BG_BIN")
    if ok and v and v ~= "" then
        return v
    end
    return "fff-bg"
end

local function on_exit(_, code)
    daemon_job = nil
    maki.log.debug("fff-bg exited with code " .. tostring(code))
end

local function start_daemon()
    maki.fs.mkdir(STATE_DIR, { parents = true })
    -- A stale socket from a dead daemon is fine: the daemon unlinks it before
    -- binding. A stale *job* is not fine: jobfind will have returned nil above.
    local id, err = maki.fn.jobstart({ daemon_bin(), "--socket", SOCK, cwd }, {
        env = { FFF_ENABLE_HOME_DIR_SCANNING = "1" },
        name = JOB_NAME,
        scope = "plugin",
        stderr = ERR_LOG,
        on_exit = on_exit,
    })
    if not id then
        return nil, "failed to start fff-bg (is it on PATH, or set FFF_BG_BIN?): " .. tostring(err)
    end
    daemon_job = id
    -- Wait until the socket accepts connections. A stale socket file can exist
    -- before the new daemon has removed it and bound its listener.
    for _ = 1, 60 do
        local conn = maki.net.connect_unix(SOCK, { timeout = 1 })
        if conn then
            conn:close()
            return true
        end
        if not maki.fn.jobfind(JOB_NAME) then
            return nil, "fff-bg exited during startup; see " .. ERR_LOG
        end
        maki.async.sleep(50)
    end
    return nil, "timed out waiting for " .. SOCK .. " (see " .. ERR_LOG .. ")"
end

local function ensure_daemon()
    if daemon_job then
        if maki.fn.jobfind(JOB_NAME) then
            return true
        end
        daemon_job = nil
    end
    -- Adopt a daemon we did not start (e.g. after /reload).
    local job = maki.fn.jobfind(JOB_NAME)
    if job then
        daemon_job = job
        return true
    end
    return start_daemon()
end

-- One request per connection: the connection is the correlation, no ids to track.
local function call(method, params, retried)
    local ok, err = ensure_daemon()
    if not ok then
        return nil, err
    end

    local conn, cerr = maki.net.connect_unix(SOCK, { timeout = 5 })
    if not conn then
        -- Possibly a stale job entry; drop it and retry once with a fresh daemon.
        if not retried then
            daemon_job = nil
            return call(method, params, true)
        end
        return nil, "cannot connect to fff-bg: " .. tostring(cerr)
    end

    local req = maki.json.encode({ method = method, params = params or {} }) .. "\n"
    local wok, werr = conn:write(req)
    if not wok then
        conn:close()
        return nil, "failed to write request: " .. tostring(werr)
    end

    local buf = ""
    while true do
        local chunk = conn:read()
        if not chunk then
            break
        end
        buf = buf .. chunk
        if buf:find("\n", 1, true) then
            break
        end
    end
    conn:close()

    local line = buf:match("[^\n]*")
    if not line or line == "" then
        return nil, "fff-bg closed the connection without a response; see " .. ERR_LOG
    end
    local ok2, resp = pcall(maki.json.decode, line)
    if not ok2 or type(resp) ~= "table" then
        return nil, "invalid response from fff-bg: " .. tostring(line:sub(1, 120))
    end
    if resp.error then
        return nil, tostring(resp.error)
    end
    return resp.result, nil
end

local function search(query, opts)
    opts = opts or {}
    return call("search", {
        query = query,
        page_size = opts.limit or 50,
        page_index = opts.page or 0,
    })
end

local function grep(query, opts)
    opts = opts or {}
    return call("grep", {
        query = query,
        mode = opts.mode or "plain",
        page_limit = opts.limit or 50,
        smart_case = opts.smart_case ~= false,
    })
end

maki.api.register_tool({
    name = "fffind",
    kind = "search",
    description = "Fuzzy-search indexed project files with FFF (persistent daemon).",
    schema = {
        type = "object",
        properties = {
            pattern = { type = "string", description = "Fuzzy path/filename query." },
            limit = { type = "integer", minimum = 1, maximum = 200, default = 50, description = "Max results." },
        },
        required = { "pattern" },
    },
    handler = function(input, ctx)
        local res, err = search(input.pattern, { limit = input.limit })
        if err then
            return { llm_output = "fff search error: " .. err, is_error = true }
        end
        if #res.items == 0 then
            return { llm_output = "No files found" }
        end
        local lines = {}
        for _, item in ipairs(res.items) do
            table.insert(lines, item.relative_path)
        end
        return { llm_output = table.concat(lines, "\n") }
    end,
})

maki.api.register_tool({
    name = "ffgrep",
    kind = "search",
    description = "Search indexed file contents with FFF (persistent daemon).",
    schema = {
        type = "object",
        properties = {
            pattern = { type = "string", description = "Content pattern to search for." },
            mode = { type = "string", enum = { "plain", "regex", "fuzzy" }, description = "Pattern mode." },
            limit = { type = "integer", minimum = 1, maximum = 200, default = 50, description = "Max matches." },
            smart_case = { type = "boolean", description = "Smart case (default true)." },
        },
        required = { "pattern" },
    },
    handler = function(input, ctx)
        local res, err = grep(input.pattern, { mode = input.mode, limit = input.limit, smart_case = input.smart_case })
        if err then
            return { llm_output = "fff grep error: " .. err, is_error = true }
        end
        if #res.items == 0 then
            return { llm_output = "No matches found" }
        end
        local lines = {}
        local current_file = ""
        for _, m in ipairs(res.items) do
            if m.relative_path ~= current_file then
                current_file = m.relative_path
                table.insert(lines, "")
                table.insert(lines, current_file)
            end
            table.insert(lines, string.format("  %d: %s", m.line_number, m.line_content))
        end
        return { llm_output = table.concat(lines, "\n") }
    end,
})
