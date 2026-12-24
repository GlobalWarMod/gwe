-- events_demo: named combat / reaction events and the offline ALife summary
-- (wave 18C, `plans/24-roadmap-waves17-20.md` D24 item 4).
--
-- Run:
--   gwe-headless --root D:\Games\GlobalWarRust --level factory --alife --alife-squads 200 --combat --lua events_demo --lua-events 200
--
-- The module subscribes to the named gameplay events delivered by the headless
-- world through `gwe.events.on(name, fn)` (wave 18C):
--
--   * `hit`            — a shot landed: `attacker`, `victim`, `damage`
--   * `actor_damaged`  — the actor stand-in (agent 0) took damage: `entity`,
--                        `attacker`, `damage`, `hp`
--   * `death`          — an agent died: `entity`, `killer`
--   * `hear`           — a gunshot noise event: `source`, `radius`, `x`, `y`, `z`
--   * `squad_alert`    — a squad member was hit/killed: `squad`, `members`,
--                        `x`, `y`, `z`
--   * `trade_started`  — reserved for wave 19: `trader`, `actor`
--
-- and reads the offline ALife world through `gwe.alife.squads()` and
-- `gwe.alife.terrain_count()` (published once per combat tick by the headless
-- bridge; zeros before the first ALife step).
--
-- One summary line is logged per `sim_tick` (through `gwe.command("log", ...)`,
-- rate limited by the host), so a run ends with a final line holding the
-- accumulated event counters and the ALife world snapshot.

local mod = {
    version = 1,
    ticks = 0,
    summaries = 0,
    damage = 0.0,
    last_event = nil,
    counts = {
        hit = 0,
        actor_damaged = 0,
        death = 0,
        hear = 0,
        squad_alert = 0,
        trade_started = 0,
    },
}

local EVENT_NAMES = { "hit", "actor_damaged", "death", "hear", "squad_alert", "trade_started" }

--- Offline ALife snapshot formatted for the summary line.
local function alife_line()
    if type(gwe.alife) ~= "table" or type(gwe.alife.squads) ~= "function" then
        return "alife=n/a"
    end
    local s = gwe.alife.squads() or {}
    local j = s.jobs or {}
    local terrains = 0
    if type(gwe.alife.terrain_count) == "function" then
        terrains = gwe.alife.terrain_count() or 0
    end
    return string.format(
        "alife squads total=%d online=%d offline=%d terrains=%d jobs(g/p/s/t/i)=%d/%d/%d/%d/%d",
        s.total or 0,
        s.online or 0,
        s.offline or 0,
        terrains,
        j.guard or 0,
        j.patrol or 0,
        j.sleep or 0,
        j.trade or 0,
        j.idle or 0
    )
end

--- Logs (and returns) the accumulated event summary at simulation tick `tick`.
local function summary(tick)
    local c = mod.counts
    local line = string.format(
        "events_demo: tick %d hit=%d actor_damaged=%d death=%d hear=%d squad_alert=%d trade_started=%d damage_total=%.1f | %s",
        tick or 0,
        c.hit,
        c.actor_damaged,
        c.death,
        c.hear,
        c.squad_alert,
        c.trade_started,
        mod.damage,
        alife_line()
    )
    mod.summaries = mod.summaries + 1
    gwe.command("log", line)
    return line
end

function mod.on_load()
    for _, event_name in ipairs(EVENT_NAMES) do
        local name = event_name
        gwe.events.on(name, function(payload)
            mod.counts[name] = mod.counts[name] + 1
            if name == "hit" and payload then
                mod.damage = mod.damage + (tonumber(payload.damage) or 0)
            end
            mod.last_event = { name = name, payload = payload }
        end)
    end

    gwe.on("sim_tick", function(ev)
        mod.ticks = mod.ticks + 1
        summary(ev and ev.int or 0)
    end)
end

function mod.on_unload()
    mod.unloaded = true
end

function mod.stats()
    return {
        version = mod.version,
        ticks = mod.ticks,
        summaries = mod.summaries,
        damage = mod.damage,
        counts = mod.counts,
        last_event = mod.last_event,
    }
end

--- Returns the full summary line (diagnostics/tests).
function mod.summary(tick)
    return summary(tick or mod.ticks)
end

return mod
