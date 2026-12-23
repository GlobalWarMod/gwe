-- GWE demo mod (Lua API v0) - sample mod for the unified world.
--
-- Run: gwe-headless --level factory --lua gwe_demo
--
-- The module subscribes to `goal_reached`, `sim_tick`, `timer` (host
-- `set_timer` event) and, when the world runs with `--combat`, `damage`:
--
--   * counts every goal reached in the simulation;
--   * counts the real `damage` events (`ev.subject` = victim agent index,
--     `ev.number` = damage) and their total amount;
--   * sends a feedback `move_to` command for agent `TARGET_ID` to a point
--     offset from its current position - strictly rate limited to one move
--     per `MOVE_EVERY` simulation ticks (2 s at 60 Hz), so no command storm;
--   * arms one repeating host timer `gwe_demo_heartbeat` (5 s) on the first
--     `sim_tick` and counts the `timer` events it delivers.
--
-- `gwe_demo.stats()` returns the module counters; `sim_tick`/`goal_reached`
-- handlers never call the world directly, only `gwe.command(...)`.

local mod = {
    version = 1,
    ticks = 0,
    last_tick = 0,
    goals = 0,
    target_goals = 0,
    moves = 0,
    timers = 0,
    heartbeats = 0,
    damage = 0,
    damage_amount = 0.0,
}

-- Agent id in the WorldSim (entity id == agent index).
local TARGET_ID = 0
-- Simulation ticks between two feedback move orders (2 s at 60 Hz).
local MOVE_EVERY = 120
-- Repeating host timer delay in seconds.
local HEARTBEAT_SECONDS = 5.0
-- Offset of the feedback destination from the agent's current position (m).
local OFFSET_X, OFFSET_Z = 3.0, 3.0
local MOVE_SPEED = 3.5

-- Sends one `move_to` for the target agent if the rate limit allows it.
local function maybe_move()
    if mod.last_move_tick and (mod.last_tick - mod.last_move_tick) < MOVE_EVERY then
        return false
    end
    local pos = gwe.entity_pos(TARGET_ID)
    if not pos then
        return false
    end
    local ok = gwe.command("move_to", TARGET_ID, pos.x + OFFSET_X, pos.y, pos.z + OFFSET_Z, MOVE_SPEED)
    if ok then
        mod.moves = mod.moves + 1
        mod.last_move_tick = mod.last_tick
    end
    return ok
end

function mod.on_load()
    gwe.on("goal_reached", function(ev)
        mod.goals = mod.goals + 1
        if ev.subject == TARGET_ID then
            mod.target_goals = mod.target_goals + 1
        end
        maybe_move()
    end)

    gwe.on("damage", function(ev)
        mod.damage = mod.damage + 1
        mod.damage_amount = mod.damage_amount + ev.number
    end)

    gwe.on("sim_tick", function(ev)
        mod.ticks = mod.ticks + 1
        mod.last_tick = ev.int
        if mod.ticks == 1 then
            gwe.command("log", "gwe_demo: module loaded, watching agent " .. TARGET_ID)
            if gwe.command("set_timer", "gwe_demo_heartbeat", HEARTBEAT_SECONDS, true) then
                mod.timers = mod.timers + 1
            end
        end
        if mod.last_tick > 0 and mod.last_tick % 600 == 0 then
            gwe.command("log", "gwe_demo: tick " .. mod.last_tick
                .. " goals=" .. mod.goals .. " moves=" .. mod.moves)
        end
        maybe_move()
    end)

    gwe.on("timer", function(ev)
        if ev.text == "gwe_demo_heartbeat" then
            mod.heartbeats = mod.heartbeats + 1
            maybe_move()
        end
    end)
end

function mod.on_unload()
    mod.unloaded = true
end

function mod.stats()
    return {
        version = mod.version,
        ticks = mod.ticks,
        last_tick = mod.last_tick,
        goals = mod.goals,
        target_goals = mod.target_goals,
        moves = mod.moves,
        timers = mod.timers,
        heartbeats = mod.heartbeats,
        damage = mod.damage,
        damage_amount = mod.damage_amount,
    }
end

return mod
