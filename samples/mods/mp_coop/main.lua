-- mp_coop: wave 23C co-op scenario sample mod for `gwe.net.*` (factory, 2+ players).
--
-- Run a dedicated server (or `gwe --host`) with this mod loaded, then connect clients:
--   gwe-headless --dedicated --root <game> --level factory --port 27015 --sim-agents 64 \
--       --combat --net-demo-item --lua mp_coop --lan-beacon
--   gwe.exe --root <game> --level factory --connect 127.0.0.1:27015 --ui-lua mp_coop --play \
--       --net-auto-move --net-script "wait:800,fire:nearest,pickup:nearest"
--   gwe.exe ... --connect 127.0.0.1:27015 --name Bob --ui-lua mp_coop --play --net-auto-move
--
-- What it demonstrates (same API surface as `mp_demo`, scenario-oriented):
--   * `gwe.net.is_server()/is_client()/local_peer()/peers()` role + roster;
--   * clients send `coop_ready` with their tick; the host answers `coop_ack` and tracks
--     which peers checked in (`coop_state` RPC lets a client ask for the roster/counters);
--   * `coop_chat` RPC: logs the chat line and emits the local `coop_chat` named event;
--   * authoritative gameplay events (`net_damage`, `net_death`, `net_item_picked`, `net_sound`,
--     `net_anim_event`, `net_intent_rejected`) are counted and shown on the status screen;
--   * `sim_tick` once per simulated second: periodic status log + screen text update.
--
-- Handlers are module-owned (`gwe.net.on_rpc`, `gwe.events.on`): unloading/hot-reloading the
-- module drops them through the engine's module callbacks.

local mod = {
    version = 1,
    ready = 0,
    acks = 0,
    chats = 0,
    state_requests = 0,
    peers_seen = {},
    last_ready_peer = nil,
    last_chat = nil,
    events = {
        net_damage = 0,
        net_death = 0,
        net_item_picked = 0,
        net_sound = 0,
        net_anim_event = 0,
        net_intent_rejected = 0,
    },
}

local function peer_name(id)
    local peers = gwe.net.peers()
    for i = 1, #peers do
        if peers[i].id == id then
            return tostring(peers[i].name)
        end
    end
    return tostring(id)
end

local function status_line(tick)
    local role = "offline"
    if gwe.net.is_server() then
        role = "server"
    elseif gwe.net.is_client() then
        role = "client"
    end
    return string.format(
        "mp_coop: tick=%d role=%s local=%s peers=%d ready=%d acks=%d chats=%d | dmg=%d death=%d pickup=%d sound=%d anim=%d rejects=%d",
        tick or 0,
        role,
        tostring(gwe.net.local_peer()),
        #gwe.net.peers(),
        mod.ready,
        mod.acks,
        mod.chats,
        mod.events.net_damage,
        mod.events.net_death,
        mod.events.net_item_picked,
        mod.events.net_sound,
        mod.events.net_anim_event,
        mod.events.net_intent_rejected
    )
end

--- Client check-in: host answers `coop_ack` with the sender id.
gwe.net.on_rpc("coop_ready", function(sender, nonce)
    mod.ready = mod.ready + 1
    mod.last_ready_peer = sender
    mod.peers_seen[sender] = true
    local ok, err = gwe.net.rpc_to(sender, "coop_ack", nonce or 0)
    if not ok then
        gwe.log("mp_coop: coop_ack to " .. tostring(sender) .. " failed: " .. tostring(err))
    end
end)

--- Client side of the check-in acknowledgement.
gwe.net.on_rpc("coop_ack", function(sender, nonce)
    mod.acks = mod.acks + 1
    gwe.log(string.format("mp_coop: ack from %s (nonce %s)", peer_name(sender), tostring(nonce)))
end)

--- Chat RPC: logs the line and emits a local named event.
gwe.net.on_rpc("coop_chat", function(sender, text)
    mod.chats = mod.chats + 1
    mod.last_chat = { from = sender, text = tostring(text) }
    gwe.events.emit("coop_chat", { peer = sender, text = tostring(text) })
    gwe.log("mp_coop: chat from " .. peer_name(sender) .. ": " .. tostring(text))
end)

--- Roster/counters request answered by the host.
gwe.net.on_rpc("coop_state", function(sender)
    mod.state_requests = mod.state_requests + 1
    local ok, err = gwe.net.rpc_to(
        sender,
        "coop_state_report",
        #gwe.net.peers(),
        mod.ready,
        mod.events.net_death,
        mod.events.net_item_picked
    )
    if not ok then
        gwe.log("mp_coop: coop_state_report failed: " .. tostring(err))
    end
end)

gwe.net.on_rpc("coop_state_report", function(sender, peers, ready, deaths, pickups)
    gwe.log(
        string.format(
            "mp_coop: state from %s peers=%s ready=%s deaths=%s pickups=%s",
            peer_name(sender),
            tostring(peers),
            tostring(ready),
            tostring(deaths),
            tostring(pickups)
        )
    )
end)

for _, name in ipairs({
    "net_damage",
    "net_death",
    "net_item_picked",
    "net_sound",
    "net_anim_event",
    "net_intent_rejected",
}) do
    gwe.events.on(name, function(ev)
        mod.events[name] = (mod.events[name] or 0) + 1
    end)
end

local SCREEN_NAME = "mp_coop"
mod.screen = gwe.ui.screen(SCREEN_NAME, function(v)
    v:view({
        direction = "column",
        gap = 4,
        padding = 10,
        background = "#0e1016cc",
        width = 520,
        height = 96,
    }, function(root)
        root:text({ text = "mp_coop (factory co-op scenario)", font_size = 16, color = "#e6eaf0" })
        root:text({ id = "coop_status", text = status_line(0), font_size = 11, color = "#aab3c0" })
        root:text({ text = "coop_ready / coop_ack / coop_state RPC + damage/death/pickup events", font_size = 11, color = "#8a94a6" })
    end)
end)

local function on_tick(tick)
    if not tick or tick <= 0 then
        return
    end
    -- Client check-in once every ~3 simulated seconds; host roster query every ~5 s.
    if gwe.net.is_client() and tick % 180 == 0 then
        local ok, err = gwe.net.rpc("coop_ready", tick)
        if not ok then
            gwe.log("mp_coop: coop_ready failed: " .. tostring(err))
        end
    end
    if gwe.net.is_server() and tick % 300 == 0 then
        gwe.log(status_line(tick))
    end
    if tick % 300 == 0 then
        local line = status_line(tick)
        if mod.screen then
            mod.screen:set_text("coop_status", line)
        end
        if gwe.net.is_client() then
            gwe.log(line)
        end
    end
end

gwe.on("sim_tick", function(ev)
    on_tick((ev and ev.int) or 0)
end)

gwe.log("mp_coop: loaded (co-op scenario sample)")
