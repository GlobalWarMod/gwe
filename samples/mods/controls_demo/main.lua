-- GWE controls screen demo (wave 14B: `gwe.input.*` + `gwe.ui.*`).
--
-- Load: gwe.exe --root D:\Games\GlobalWarRust --ui-lua controls_demo
--       --ui-screen controls --width 1280 --height 720 --screenshot ...
--
-- The screen lists every action from `gwe.input.actions()` under its default
-- context (gameplay / menu) with two slots (primary, alternate):
--   * clicking a slot arms `gwe.input.capture_key` — the next non-repeat key
--     or mouse press becomes the binding (`gwe.input.rebind`);
--   * clashes with other actions are marked `! <actions>` next to the row;
--   * `Reset` restores the default layout (`gwe.input.reset`);
--   * `Back` / Escape in the Menu context leaves the screen (the host exits).
--
-- Everything is persisted to `<root>/appdata/controls.ltx` by `gwe.input.*`.

local SCREEN_NAME = "controls"

local mod = {
    version = 1,
    screen = nil,
    actions = {},
    capturing = nil, -- { action, slot, context }
    status = "Select a binding to rebind",
}

gwe.ui.theme({
    primary = "#c6983e",
    accent = "#569cd6",
    font_family = "DroidSans",
    font_size_body = 16,
    spacing_md = 10,
    radius_small = 4,
})

local function slot_id(slot, action)
    if slot == 0 then
        return "slot0_" .. action
    end
    return "slot1_" .. action
end

local function binding_of(action, slot, context)
    local list = gwe.input.bindings(action, context)
    local value = list[slot + 1]
    if value == nil or value == "" then
        return nil
    end
    return value
end

local function conflicts_of(action, slot, context)
    local binding = binding_of(action, slot, context)
    if not binding then
        return {}
    end
    local out = {}
    for _, other in ipairs(gwe.input.conflicts(binding, context)) do
        if other ~= action then
            out[#out + 1] = other
        end
    end
    return out
end

local function row_conflict_text(action, context)
    local seen = {}
    local out = {}
    for slot = 0, 1 do
        for _, other in ipairs(conflicts_of(action, slot, context)) do
            if not seen[other] then
                seen[other] = true
                out[#out + 1] = other
            end
        end
    end
    if #out == 0 then
        return ""
    end
    return "! " .. table.concat(out, ", ")
end

local function slot_text(action, slot, context)
    if mod.capturing
        and mod.capturing.action == action
        and mod.capturing.slot == slot
        and mod.capturing.context == context
    then
        return "press a key..."
    end
    local binding = binding_of(action, slot, context)
    if not binding then
        return "-"
    end
    if #conflicts_of(action, slot, context) > 0 then
        return binding .. " !"
    end
    return binding
end

-- Refreshes every slot label, conflict marker and the status line through the
-- `gwe.ui.set_text` runtime setter (no screen rebuild).
function mod.refresh()
    if not gwe.ui or not mod.screen then
        return
    end
    for _, action in ipairs(mod.actions) do
        local context = action.context
        for slot = 0, 1 do
            gwe.ui.set_text(
                SCREEN_NAME,
                slot_id(slot, action.name),
                slot_text(action.name, slot, context)
            )
        end
        gwe.ui.set_text(
            SCREEN_NAME,
            "conf_" .. action.name,
            row_conflict_text(action.name, context)
        )
    end
    gwe.ui.set_text(SCREEN_NAME, "status_text", mod.status)
end

local function finish_capture(binding_name)
    local capture = mod.capturing
    mod.capturing = nil
    if not capture then
        return
    end
    local ok, detail = gwe.input.rebind(
        capture.action,
        capture.slot,
        binding_name,
        capture.context
    )
    if ok then
        local conflicts = (detail and detail.conflicts) or {}
        if #conflicts > 0 then
            mod.status = "Bound " .. capture.action .. " slot " .. capture.slot
                .. " -> " .. binding_name .. " (conflicts: " .. table.concat(conflicts, ", ") .. ")"
        else
            mod.status = "Bound " .. capture.action .. " slot " .. capture.slot
                .. " -> " .. binding_name
        end
    else
        mod.status = "Rebind failed: " .. tostring(detail)
    end
    gwe.command("log", "controls_demo: " .. mod.status)
    mod.refresh()
end

local function begin_capture(action, slot, context)
    mod.capturing = { action = action, slot = slot, context = context }
    mod.status = "Press a key or mouse button for " .. action .. " (slot " .. slot .. ")"
    mod.refresh()
    gwe.command("log", "controls_demo: capture for " .. action .. " slot " .. slot)
    gwe.input.capture_key(function(binding_name)
        finish_capture(binding_name)
    end)
end

local function do_reset()
    if gwe.input.is_capturing() then
        gwe.input.cancel_capture()
    end
    mod.capturing = nil
    local ok, err = gwe.input.reset()
    if ok then
        mod.status = "Defaults restored"
    else
        mod.status = "Reset failed: " .. tostring(err)
    end
    gwe.command("log", "controls_demo: " .. mod.status)
    mod.refresh()
end

local function do_back()
    if gwe.input.is_capturing() then
        gwe.input.cancel_capture()
    end
    mod.capturing = nil
    mod.status = "Back: press Escape in the menu to exit"
    gwe.command("log", "controls_demo: back")
    mod.refresh()
end

mod.actions = gwe.input.actions()

local function build_row(parent, action)
    local name = action.name
    local context = action.context
    parent:view({
        direction = "row",
        gap = 8,
        align = "center",
        height = 34,
        width = "100%",
    }, function(row)
        row:text({
            id = "name_" .. name,
            text = name,
            font_size = 15,
            width = 190,
            color = "#e6eaf0",
        })
        row:button(slot_text(name, 0, context), {
            id = slot_id(0, name),
            width = 170,
            height = 30,
            on_click = function()
                begin_capture(name, 0, context)
            end,
        })
        row:button(slot_text(name, 1, context), {
            id = slot_id(1, name),
            width = 170,
            height = 30,
            on_click = function()
                begin_capture(name, 1, context)
            end,
        })
        row:text({
            id = "conf_" .. name,
            text = row_conflict_text(name, context),
            font_size = 13,
            grow = 1,
            color = "#d98e8e",
        })
    end)
end

mod.screen = gwe.ui.screen(SCREEN_NAME, function(v)
    v:view({
        direction = "column",
        gap = 8,
        padding = 16,
        background = "#0e1016e6",
        width = "100%",
        height = "100%",
    }, function(root)
        root:view({
            direction = "row",
            gap = 8,
            align = "center",
            height = 44,
            width = "100%",
        }, function(header)
            header:text({
                id = "title_text",
                text = "Controls",
                font_size = 24,
                color = "#e6eaf0",
                grow = 1,
            })
            header:button("Reset", {
                id = "reset_button",
                width = 120,
                height = 34,
                on_click = function()
                    do_reset()
                end,
            })
            header:button("Back", {
                id = "back_button",
                width = 100,
                height = 34,
                on_click = function()
                    do_back()
                end,
            })
        end)
        root:text({
            id = "status_text",
            text = mod.status,
            font_size = 15,
            height = 24,
            color = "#9ca3af",
        })
        root:scroll({
            id = "controls_scroll",
            direction = "column",
            gap = 4,
            offset = 0,
            width = "100%",
            height = 560,
        }, function(list)
            list:text({
                id = "gameplay_header",
                text = "Gameplay",
                font_size = 18,
                height = 30,
                color = "#c6983e",
            })
            for _, action in ipairs(mod.actions) do
                if action.context == "gameplay" then
                    build_row(list, action)
                end
            end
            list:text({
                id = "menu_header",
                text = "Menu",
                font_size = 18,
                height = 30,
                color = "#c6983e",
            })
            for _, action in ipairs(mod.actions) do
                if action.context == "menu" then
                    build_row(list, action)
                end
            end
        end)
    end)
end)

mod.refresh()

function mod.on_load()
    gwe.command("log", "controls_demo: module loaded")
end

function mod.on_unload()
    gwe.input.cancel_capture()
    mod.capturing = nil
end

function mod.stats()
    return {
        version = mod.version,
        actions = #mod.actions,
        context = gwe.input.context(),
    }
end

return mod
