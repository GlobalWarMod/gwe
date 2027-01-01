-- Opt-in campaign root. Native simulation remains the sole owner of NPC AI.
local campaign = { ticks = 0, restores = 0, events = {} }
local function dispatch(name, ...)
    local before = event_bus.callback_errors(name)
    local stat = campaign.events[name]
    if not stat then
        stat = {dispatches = 0, delivered = 0}
        campaign.events[name] = stat
    end
    stat.subscribers = event_bus.callback_count(name)
    stat.dispatches = stat.dispatches + 1
    local delivered
    if name == "save_state" then
        delivered = event_bus._snapshot(...)
    else
        delivered = event_bus.emit(name, ...)
    end
    stat.delivered = stat.delivered + delivered
    if event_bus.callback_errors(name) ~= before then error("campaign callback failed: " .. name) end
end

-- Keep serializable task records separate from the methods and actor proxy.
local tasks, active_id = {}, nil
local methods = {}
for _, key in ipairs({"id", "type", "title", "description", "priority", "icon_name", "map_location", "map_object_id"}) do
    methods["set_" .. key] = function(self, value) self[key] = value end
    methods["get_" .. key] = function(self) return self[key] end
end
function methods:add_complete_func(name) self.complete_func = name end
function methods:add_fail_func(name) self.fail_func = name end
local task_meta = { __index = methods }
local actor_rank, actor_reputation = 0, 0
local script_tasks = {"faction_base_defense", "main_5_search_labx8"}
local function install_tasks()
    local story_object = get_story_object
    function _G.get_story_object(id)
        if id == "actor" then return db.actor end
        return story_object(id)
    end
    local actor_object = db.actor.object
    function db.actor:object(section)
        if type(section) ~= "string" then return actor_object(self, section) end
        if gwe.inventory.count(section) == 0 then return nil end
        return { section = function() return section end }
    end
    function db.actor:character_rank() return actor_rank end
    function db.actor:set_character_rank(value)
        assert(type(value) == "number" and value == value and math.abs(value) < math.huge)
        actor_rank = math.modf(value)
    end
    function db.actor:change_character_rank(delta)
        self:set_character_rank(actor_rank + delta)
    end
    function db.actor:character_reputation() return actor_reputation end
    function db.actor:set_character_reputation(value)
        assert(type(value) == "number" and value == value and math.abs(value) < math.huge)
        actor_reputation = math.modf(value)
    end
    function db.actor:change_character_reputation(delta)
        self:set_character_reputation(actor_reputation + delta)
    end
    _G.task = { storyline = 0, additional = 1, insignificant = 2, fail = 0, in_progress = 1, completed = 2 }
    _G.CGameTask = function() return setmetatable({}, task_meta) end
    function db.actor:get_task(id) return tasks[id] end
    function db.actor:is_active_task(entry)
        return entry ~= nil and tasks[active_id] == entry
    end
    function db.actor:set_active_task(entry)
        if entry and tasks[entry.id] ~= entry then return false end
        active_id = entry and entry.id
        return true
    end
    function db.actor:give_task(entry, deadline, check_existing, duration)
        assert(type(entry.id) == "string" and entry.id ~= "")
        if check_existing and tasks[entry.id] then return false end
        entry.deadline, entry.duration = deadline, duration
        tasks[entry.id] = entry
        active_id = active_id or entry.id
        return true
    end
end

-- A native order has already rolled its target, required items and payout.
-- Keep GW's task object and manager, but do not roll it again in on_init.
local function check_native(self)
    self.stage = self.t.gwe_ready and 1 or 0
end

local function sync_orders()
    local tm = task_manager.get_task_manager()
    local seen = {}
    for _, row in ipairs(gwe.quests.journal()) do
        if row.giver and row.id:match("^simulation_task_%d+$") then
            local id = row.id
            local item = tm.task_info[id]
            if row.stage == "active" then
                if not item then
                    item = task_objects.CGeneralTask(id)
                    item.on_init = {}
                    item:give_task()
                    item.t.gwe_order = true
                    tm.task_info[id] = item
                end
                if item.t and item.t.gwe_order then
                    seen[id] = true
                    item.task_giver_id = tonumber(row.giver:match("^npc:(%d+):"))
                    item.t.gwe_ready = row.ready
                    item.t.gwe_target = row.target
                    item.check_task = check_native
                    item.forced_status = "doing"
                end
            elseif item and item.t and item.t.gwe_order then
                if row.stage == "completed" then tm:set_task_completed(id)
                elseif row.stage == "cancelled" then tm:set_task_cancelled(id)
                else tm:set_task_failed(id) end
            end
        end
    end
    for id, item in pairs(tm.task_info) do
        if item.t and item.t.gwe_order and not seen[id] then
            tasks[id], tm.task_info[id] = nil, nil
            if active_id == id then active_id = nil end
        end
    end
end

local pending
function campaign.apply_loaded()
    local state = assert(pending, "missing campaign state")
    pending = nil
    data_bus._restore(state.gwe_bus)
    tasks = state.gwe_actor_tasks or {}
    for id, entry in pairs(tasks) do
        assert(type(entry) == "table" and entry.id == id, "invalid actor task")
        setmetatable(entry, task_meta)
    end
    db.actor:set_character_rank(state.gwe_actor_rank or 0)
    db.actor:set_character_reputation(state.gwe_actor_reputation or 0)
    active_id = state.gwe_active_task
    assert(not active_id or tasks[active_id], "missing selected task")
    task_manager.get_task_manager().task_info = {}
    task_manager.load_state(state)
    for id, item in pairs(task_manager.get_task_manager().task_info) do
        item.t = tasks[id]
        if item.t and item.t.gwe_order then item.check_task = check_native end
    end
    dispatch("load_state", state)
    campaign.restores = campaign.restores + 1
end

-- Build the native GW phrase trees once per VM. Only known script actions
-- cross the boundary. Their economic effects belong to the Rust transaction.
local function build_task_dialogs()
    local dm = dialog_manager
    local saved_utils = rawget(dm, "alun_utils")
    local graph, current = {}, nil
    local dialog = {}
    function dialog:AddPhrase(text, id, parent)
        local phrase = { text = text, id = id, parent = parent }
        current[id] = phrase
        function phrase:GetPhraseScript() return self end
        function phrase:AddAction(name) self.action = name end
        function phrase:AddPrecondition(name) self.condition = name end
        function phrase:SetScriptText(name) self.script = name end
        return phrase
    end
    -- Resolve references without executing the legacy callbacks or registering
    -- fake global handlers. Validate the supported subset after construction.
    rawset(dm, "alun_utils", {findfunction=function(name)
        return type(name) == "string" and name:match("^dialogs%.[%w_]+$") ~= nil
    end})
    for _, suffix in ipairs({"", "_completed", "_cancel"}) do
        current = {}
        graph[suffix] = current
        dm["dm_init_sim_dynamic_task" .. suffix .. "_dialog"](dialog)
    end
    dm.set_saved_dialog(nil)
    rawset(dm, "alun_utils", saved_utils)
    local function label(tree, id, action, condition)
        local phrase = assert(graph[tree][id], "missing GW task phrase")
        assert(phrase.action == action and phrase.condition == condition, "unexpected GW task action " .. id)
        return phrase.text
    end
    assert(graph[""]["0"].action == "dialogs.sim_generate_available_tasks")
    assert(graph["_completed"]["1"].action == "dialogs.npc_set_finished_task_complete")
    assert(graph["_cancel"]["2"].action == "dialogs.npc_cancel_task")
    campaign.task_labels = table.concat({
        label("", "2", "dialogs.npc_give_task", "dialogs.npc_has_task"),
        label("", "10", "dialogs.npc_skip_task", "dialogs.npc_has_task"),
        label("_completed", "0", nil, "dialogs.sim_actor_has_finished_task"),
        label("_cancel", "0", nil, "dialogs.sim_actor_has_ongoing_task")
    }, "|")
end

function campaign.on_load()
    build_task_dialogs()
    task_manager.get_task_manager()
    -- The first read expands the system.ltx include tree. Do it on the level worker.
    system_ini():section_exist("actor")
    install_tasks()
    gw_tasks.on_game_start()
    gw_lastline_conquest.on_game_start()
    gwe.save.on_save(function(writer)
        -- Strict save hooks cannot query the host. The first restored tick reconciles the journal.
        local state = { gwe_actor_tasks = {} }
        for id, item in pairs(task_manager.get_task_manager().task_info) do
            if item.t and tasks[id] == item.t then
                local copy = {}
                for k, v in pairs(item.t) do copy[k] = v end
                state.gwe_actor_tasks[id] = copy
            end
        end
        state.gwe_actor_rank = actor_rank
        state.gwe_actor_reputation = actor_reputation
        if tasks[active_id] and state.gwe_actor_tasks[active_id] then state.gwe_active_task = active_id end
        task_manager.save_state(state)
        dispatch("save_state", state)
        state.gwe_bus = data_bus._snapshot()
        writer:table(state)
    end)
    gwe.save.on_load(function(reader)
        pending = reader:table()
    end)
    gwe.on("sim_tick", function(ev)
        if campaign.ticks == 0 then
            dispatch("actor_on_first_update", db.actor, __campaign_tick_ms)
        end
        if campaign.ticks % math.max(1, math.ceil(100 / __campaign_tick_ms)) == 0 then
            sync_orders()
        end
        local tm = task_manager.get_task_manager()
        tm:update()
        -- Complete the supported legacy quests through their task-manager callbacks.
        for _, id in ipairs(script_tasks) do
            local item = tm.task_info[id]
            local entry = item and item.t
            if entry and not entry.gwe_order then
                local result = item.last_check_task
                if (result == "complete" or result == "fail") and tasks[id] == entry then
                    task_manager.task_callback(entry, result == "complete" and task.completed or task.fail)
                    gwe.log(string.format("campaign task: %s %s rank=%d reputation=%d", id, result, actor_rank, actor_reputation))
                    if tasks[id] == entry then
                        tasks[id] = nil
                        if active_id == id then active_id = nil end
                    end
                end
            end
        end
        campaign.ticks = campaign.ticks + 1
        dispatch("actor_on_update", db.actor, __campaign_tick_ms)
        if campaign.ticks == 1 or campaign.ticks % math.max(1, math.ceil(1000 / __campaign_tick_ms)) == 0 then
            dispatch("actor_on_update_slow", db.actor, __campaign_tick_ms)
        end
    end)
end
return campaign
