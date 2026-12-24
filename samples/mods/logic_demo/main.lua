-- logic_demo — sample mod for the NPC scheme/selector layer (wave 18A).
--
-- Shows the mod-facing surface of `gwe.logic.*` / `gwe.ai.*`:
--   * registers a Lua selector predicate `low_health` (hp_pct < 35) and binds it
--     as a switch rule `walker@default -> sleeper@wounded`;
--   * subscribes to `scheme_switched` named events emitted by the simulation;
--   * logs the published logic statistics (`gwe.logic.stats()`).

local mod = {
    switches = 0,
    ticks = 0,
    printed = 0,
    last_scheme = "none",
    last_section = "none",
}

local function low_health(input)
    if type(input) ~= "table" then
        return false
    end
    return input.hp_pct ~= nil and input.hp_pct < 35
end

function mod.on_load()
    gwe.ai.register_selector("low_health", low_health)
    gwe.ai.bind_selector("walker@default", "low_health", "sleeper@wounded")

    gwe.events.on("scheme_switched", function(ev)
        mod.switches = mod.switches + 1
        mod.last_scheme = tostring(ev.scheme)
        mod.last_section = tostring(ev.section)
    end)

    gwe.on("sim_tick", function(ev)
        mod.ticks = mod.ticks + 1
        if mod.printed < 6 and (mod.ticks == 1 or ev.int % 60 == 0) then
            local stats = gwe.logic.stats()
            if stats then
                mod.printed = mod.printed + 1
                gwe.command("log", string.format(
                    "logic_demo: tick=%d switches=%d arrivals=%d agents=%d last=%s/%s",
                    stats.tick, stats.switches, stats.arrivals, stats.agents,
                    mod.last_scheme, mod.last_section))
            end
        end
    end)
end

function mod.stats()
    return {
        switches = mod.switches,
        printed = mod.printed,
        last_scheme = mod.last_scheme,
        last_section = mod.last_section,
    }
end

return mod
