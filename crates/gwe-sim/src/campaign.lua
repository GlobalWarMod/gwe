-- Opt-in campaign root. Native simulation remains the sole owner of NPC AI.
local campaign = { ticks = 0, restores = 0 }
local function dispatch(name, ...)
    local before = event_bus.callback_errors(name)
    SendScriptCallback(name, ...)
    if event_bus.callback_errors(name) ~= before then error("campaign callback failed: " .. name) end
end

function campaign.on_load()
    task_manager.get_task_manager()
    gw_tasks.on_game_start()
    gwe.save.on_save(function(writer)
        local state = {}
        task_manager.save_state(state)
        dispatch("save_state", state)
        writer:table(state)
    end)
    gwe.save.on_load(function(reader)
        local state = reader:table()
        task_manager.load_state(state)
        dispatch("load_state", state)
        campaign.restores = campaign.restores + 1
    end)
    gwe.on("sim_tick", function(ev)
        if campaign.ticks == 0 then
            dispatch("actor_on_first_update", db.actor, __campaign_tick_ms)
        end
        campaign.ticks = campaign.ticks + 1
        dispatch("actor_on_update", db.actor, __campaign_tick_ms)
        if campaign.ticks == 1 or campaign.ticks % math.max(1, math.ceil(1000 / __campaign_tick_ms)) == 0 then
            dispatch("actor_on_update_slow", db.actor, __campaign_tick_ms)
        end
    end)
end
return campaign
