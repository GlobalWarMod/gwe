-- Opt-in campaign root. Native simulation remains the sole owner of NPC AI.
local campaign = { ticks = 0, restores = 0 }
local function dispatch(name, ...)
    local before = event_bus.callback_errors(name)
    SendScriptCallback(name, ...)
    if event_bus.callback_errors(name) ~= before then error("campaign callback failed: " .. name) end
end

-- Keep serializable task records separate from the methods and actor proxy.
local tasks = {}
local methods = {}
for _, key in ipairs({"id", "type", "title", "description", "priority", "icon_name", "map_location", "map_object_id"}) do
    methods["set_" .. key] = function(self, value) self[key] = value end
    methods["get_" .. key] = function(self) return self[key] end
end
function methods:add_complete_func(name) self.complete_func = name end
function methods:add_fail_func(name) self.fail_func = name end
local task_meta = { __index = methods }
local function install_tasks()
    _G.task = { storyline = 0, additional = 1, insignificant = 2, fail = 0, in_progress = 1, completed = 2 }
    _G.CGameTask = function() return setmetatable({}, task_meta) end
    function db.actor:get_task(id) return tasks[id] end
    function db.actor:give_task(entry, deadline, check_existing, duration)
        assert(type(entry.id) == "string" and entry.id ~= "")
        if check_existing and tasks[entry.id] then return false end
        entry.deadline, entry.duration = deadline, duration
        tasks[entry.id] = entry
        return true
    end
end

local pending
function campaign.apply_loaded()
    local state = assert(pending, "missing campaign state")
    pending = nil
    tasks = state.gwe_actor_tasks or {}
    for id, entry in pairs(tasks) do
        assert(type(entry) == "table" and entry.id == id, "invalid actor task")
        setmetatable(entry, task_meta)
    end
    task_manager.get_task_manager().task_info = {}
    task_manager.load_state(state)
    for id, item in pairs(task_manager.get_task_manager().task_info) do
        item.t = tasks[id]
    end
    dispatch("load_state", state)
    campaign.restores = campaign.restores + 1
end

function campaign.on_load()
    task_manager.get_task_manager()
    -- The first read expands the system.ltx include tree. Do it on the level worker.
    system_ini():section_exist("actor")
    install_tasks()
    gw_tasks.on_game_start()
    gwe.save.on_save(function(writer)
        local state = { gwe_actor_tasks = {} }
        for id, item in pairs(task_manager.get_task_manager().task_info) do
            if item.t and tasks[id] == item.t then
                local copy = {}
                for k, v in pairs(item.t) do copy[k] = v end
                state.gwe_actor_tasks[id] = copy
            end
        end
        task_manager.save_state(state)
        dispatch("save_state", state)
        writer:table(state)
    end)
    gwe.save.on_load(function(reader)
        pending = reader:table()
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
