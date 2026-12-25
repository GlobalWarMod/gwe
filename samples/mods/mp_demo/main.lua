-- mp_demo: multiplayer sample mod for the `gwe.net.*` Lua API (wave 22C).
--
-- Run with a host and one or more clients, e.g.:
--   gwe.exe --root <game> --level factory --host --port 27015 --ui-lua mp_demo --ui-hud
--   gwe.exe --root <game> --connect 127.0.0.1:27015 --ui-lua mp_demo --ui-hud
-- (the mod also loads without a network session: `gwe.net.*` is harmless offline).
--
-- What it demonstrates:
--   * `gwe.net.is_server()`, `is_client()`, `local_peer()`, `peers()` — session info;
--   * `gwe.net.on_rpc("ping", fn)` — answer a ping with `gwe.net.rpc_to(sender, "pong", n)`;
--   * `gwe.net.on_rpc("chat", fn)` — turn a chat RPC into a `net_chat` named event and
--     log it through `gwe.log`;
--   * `gwe.net.rpc(name, ...)` — the host greets each newly seen peer with `rpc_to(peer, "hello", ...)`;
--   * `gwe.events.on("net_damage" | "net_death" | "net_item_picked" | "net_sound" | "net_anim_event")`
--     — counters for the authoritative gameplay events broadcast by the server.
--
-- All handlers are module-owned: `gwe.events._drop_module` forwards the VM's unload /
-- hot-reload cleanup to `gwe.net._drop_module`, so nothing stays registered after unload.

local mod = {
    version = 1,
    pings = 0,
    chats = 0,
    hellos = 0,
    events = {
        net_damage = 0,
        net_death = 0,
        net_item_picked = 0,
        net_sound = 0,
        net_anim_event = 0,
    },
    known_peers = {},
    last_ping = nil,
    last_chat = nil,
}

local function peer_label(sender)
    local peers = gwe.net.peers()
    for i = 1, #peers do
        if peers[i].id == sender then
            return tostring(sender) .. " (" .. tostring(peers[i].name) .. ")"
        end
    end
    return tostring(sender)
end

--- Answers a `ping` RPC with a `pong` RPC carrying the same argument back.
gwe.net.on_rpc("ping", function(sender, nonce)
    mod.pings = mod.pings + 1
    mod.last_ping = { from = sender, nonce = nonce }
    local ok, err = gwe.net.rpc_to(sender, "pong", nonce)
    if not ok then
        gwe.log("mp_demo: pong to " .. peer_label(sender) .. " failed: " .. tostring(err))
    end
end)

--- Accepts a `pong` reply (the client-side half of the ping exchange).
gwe.net.on_rpc("pong", function(sender, nonce)
    mod.last_ping = { from = sender, nonce = nonce, pong = true }
end)

--- Chat RPC: emits a `net_chat` named event locally and logs the line.
gwe.net.on_rpc("chat", function(sender, text)
    mod.chats = mod.chats + 1
    mod.last_chat = { from = sender, text = tostring(text) }
    local line = string.format("mp_demo: chat from %s: %s", peer_label(sender), tostring(text))
    gwe.events.emit("net_chat", { peer = sender, text = tostring(text) })
    -- `gwe.command("log", ...)` is rate limited by the host; `gwe.log` always prints.
    gwe.log(line)
end)

--- Host greeting for peers that send a `hello` RPC.
gwe.net.on_rpc("hello", function(sender, name)
    mod.hellos = mod.hellos + 1
    gwe.log("mp_demo: hello from " .. peer_label(sender) .. " (" .. tostring(name) .. ")")
end)

--- Authoritative server gameplay events broadcast to every client.
for _, name in ipairs({
    "net_damage",
    "net_death",
    "net_item_picked",
    "net_sound",
    "net_anim_event",
}) do
    gwe.events.on(name, function(ev)
        mod.events[name] = (mod.events[name] or 0) + 1
        if name == "net_damage" then
            mod.last_damage = ev
        elseif name == "net_death" then
            mod.last_death = ev
        elseif name == "net_item_picked" then
            mod.last_pickup = ev
        end
    end)
end

--- Periodic status line and client ping RPC (`sim_tick`, once per simulated second).
local function mp_demo_on_tick(tick)
    if tick <= 0 then
        return
    end
    -- Client → server RPC every 2 simulated seconds; the server answers `pong`.
    if gwe.net.is_client() and tick % 120 == 0 then
        local ok, err = gwe.net.rpc("ping", tick)
        if not ok then
            gwe.log("mp_demo: ping rpc failed: " .. tostring(err))
        end
    end
    if tick % 60 ~= 0 then
        return
    end
    local role = "offline"
    if gwe.net.is_server() then
        role = "server"
    elseif gwe.net.is_client() then
        role = "client"
    end
    local peers = gwe.net.peers()
    local local_peer = gwe.net.local_peer()
    local line = string.format(
        "mp_demo: tick=%d role=%s local=%s peers=%d pings=%d chats=%d hellos=%d events(damage=%d death=%d pickup=%d sound=%d anim=%d)",
        tick,
        role,
        tostring(local_peer),
        #peers,
        mod.pings,
        mod.chats,
        mod.hellos,
        mod.events.net_damage,
        mod.events.net_death,
        mod.events.net_item_picked,
        mod.events.net_sound,
        mod.events.net_anim_event
    )
    if mod.screen then
        mod.screen:set_text("mp_status", line)
    end
    gwe.log(line)
end

--- Minimal screen so `--ui-lua mp_demo --ui-hud` loads in the real app and shows the live
--- network counters right next to the Rust HUD badge.
local SCREEN_NAME = "mp_demo"
mod.screen = gwe.ui.screen(SCREEN_NAME, function(v)
    v:view({
        direction = "column",
        gap = 4,
        padding = 10,
        background = "#0e1016cc",
        width = 460,
        height = 96,
    }, function(root)
        root:text({ text = "mp_demo (gwe.net sample)", font_size = 16, color = "#e6eaf0" })
        root:text({ id = "mp_status", text = "net: waiting for session...", font_size = 12, color = "#aab3c0" })
        root:text({ text = "net_damage / net_death / net_item_picked / RPC ping-pong", font_size = 11, color = "#8a94a6" })
    end)
end)

-- Host-side helper: greet peers in `gwe.net.peers()` once with a `hello` RPC.
function gwe_mp_demo_announce()
    if not gwe.net.is_client() then
        return mod.hellos
    end
    local peers = gwe.net.peers()
    for i = 1, #peers do
        local id = peers[i].id
        if id ~= 0 and not mod.known_peers[id] then
            mod.known_peers[id] = true
            gwe.net.rpc_to(id, "hello", tostring(peers[i].name))
        elseif id == 0 then
            if not mod.known_peers[0] then
                mod.known_peers[0] = true
                gwe.net.rpc_to(0, "hello", "client")
            end
        end
    end
    return mod.hellos
end

gwe.on("sim_tick", function(ev)
    mp_demo_on_tick((ev and ev.int) or 0)
end)

