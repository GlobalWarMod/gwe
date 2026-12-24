-- GWE HUD + inventory demo mod (wave 19, UI/HUD).
--
-- Load: gwe.exe --root D:\Games\GlobalWarRust --level factory --play \
--         --ui-lua inventory_demo --ui-hud --hud-inventory \
--         --frames 120 --width 1280 --height 720 --no-vsync \
--         --screenshot w19_hud_inv.png
--
-- The module registers the Lua screen `inventory_demo` (small event log panel,
-- drawn in the same UI frame as the Rust HUD overlay `--ui-hud`) and drives
-- the shared gameplay state that the HUD reads:
--   * fills the inventory with a few real item sections at load
--     (`gwe.items.list/get` + `gwe.inventory.add`),
--   * equips the first outfit when `gwe.actor.equip` exists (wave 19A API â€”
--     guarded so the demo also runs without it),
--   * sets HP / stamina / ammo / money,
--   * on `sim_tick` (one per rendered frame) triggers scripted events:
--     damage (`gwe.actor.apply_damage` -> `player_damaged`), wallet changes
--     (`gwe.inventory.add_money` -> `money_changed`), pickups
--     (`gwe.events.emit("item_picked", ...)` + `gwe.inventory.add`),
--   * `player_damaged` / `item_picked` / `money_changed` handlers log through
--     `gwe.command("log", ...)` and refresh the Lua event-log screen.
--
-- The Rust HUD (`--ui-hud`) reads the same `gwe.actor.*` / `gwe.inventory.*`
-- state each frame and turns the deltas into the HP/stamina bars, ammo/money
-- readouts, damage flash, popups and the Tab / I inventory panel.

local SCREEN = "inventory_demo"

local mod = {
    version = 1,
    ui = nil,
    tick = 0,
    damage_events = 0,
    pickup_events = 0,
    money_events = 0,
    last_event = "loaded",
    items = {},
    outfit = nil,
    consumable = nil,
    equipped = false,
    ui_dirty = true,
}

local function log(text)
    gwe.command("log", "inventory_demo: " .. text)
end

-- First registry section of `kind` that is not in `skip` yet.
local function first_of_kind(kind, skip)
    local list = gwe.items.list()
    for i = 1, #list do
        local section = list[i]
        if not skip[section] then
            local def = gwe.items.get(section)
            if def and def.kind == kind then
                return section, def
            end
        end
    end
    return nil, nil
end

local function add_item(section, count)
    if not section then
        return false
    end
    local ok = gwe.inventory.add(section, count or 1)
    if ok then
        mod.items[#mod.items + 1] = section
        return true
    end
    return false
end

-- ---- startup: fill the inventory, set the actor state ----------------------

local function setup_inventory()
    local skip = {}
    -- Preferred consumables / food from the items directory (registry
    -- sections, `inv_name` is a localization id that the HUD shows raw).
    for _, entry in ipairs({
        { "bread", 2 },
        { "kolbasa", 1 },
        { "medkit", 1 },
        { "harmonica_a", 1 },
        { "guitar_a", 1 },
    }) do
        local section, count = entry[1], entry[2]
        if gwe.items.get(section) then
            add_item(section, count)
            skip[section] = true
            if not mod.consumable then
                mod.consumable = section
            end
        end
    end
    -- One weapon, one ammo stack, one outfit (and a generic item when the
    -- preferred list added none).
    for _, kind in ipairs({ "weapon", "ammo", "outfit", "item" }) do
        if not (kind == "item" and mod.consumable) then
            local section, def = first_of_kind(kind, skip)
            if section then
                local count = 1
                if kind == "ammo" then
                    count = 30
                end
                add_item(section, count)
                skip[section] = true
                if kind == "outfit" then
                    mod.outfit = section
                elseif kind == "item" and not mod.consumable then
                    mod.consumable = section
                end
                if def then
                    mod.last_event = "added " .. section
                end
            end
        end
    end
    if #mod.items == 0 then
        -- Empty registry fallback (tests / minimal installs).
        add_item("bread", 2)
        add_item("medkit", 1)
    end
end

local function setup_actor()
    gwe.actor.set_hp(72)
    gwe.actor.set_stamina(85)
    gwe.actor.set_ammo(11)
    gwe.inventory.add_money(12345)
end

local function setup_equip()
    -- Optional wave 19A API: guard so the demo also runs without it.
    if not (gwe.actor and gwe.actor.equip) then
        log("equip API not available (guarded skip)")
        return
    end
    if not mod.outfit then
        log("no outfit in the registry to equip")
        return
    end
    local res, err = gwe.actor.equip(mod.outfit)
    if type(res) == "table" and res.ok then
        mod.equipped = true
        mod.last_event = "equipped " .. mod.outfit
        log("equipped " .. mod.outfit .. " (slot " .. tostring(res.slot) .. ")")
    else
        local reason = err
        if type(res) == "table" and res.err then
            reason = res.err
        end
        log("equip skipped: " .. tostring(reason))
    end
    if gwe.actor.equipped then
        local list = gwe.actor.equipped()
        if type(list) == "table" then
            log("equipped slots: " .. tostring(#list))
        end
    end
end

-- ---- Lua UI screen: event log of the demo (same UI frame as the HUD) ------

local function build(v)
    local state = gwe.actor.state()
    local lines = {
        string.format(
            "Lua UI (inventory_demo): tick %d | damage %d | pickup %d | money %d",
            mod.tick,
            mod.damage_events,
            mod.pickup_events,
            mod.money_events
        ),
        string.format(
            "inventory %d stack(s) | hp %.0f/%.0f | ammo %d/%d | %s",
            #mod.items,
            tonumber(state.hp) or 0,
            tonumber(state.max_hp) or 0,
            tonumber(state.ammo) or 0,
            tonumber(state.max_ammo) or 0,
            mod.last_event
        ),
    }
    v:view({
        direction = "column",
        width = "100%",
        height = "100%",
        pointer_events = false,
    }, function(root)
        root:view({
            id = "lua_log_panel",
            anchor = "bottom_left",
            offset_x = 24,
            offset_y = 24,
            width = 560,
            height = 54,
            shrink = 0,
            background = "#0c0e13cc",
            border = 1,
            border_color = "#39404d",
            radius = 6,
            padding = 8,
            direction = "column",
            gap = 2,
            pointer_events = false,
        }, function(panel)
            for i = 1, #lines do
                panel:text({
                    id = "lua_log_" .. i,
                    text = lines[i],
                    font_size = 14,
                    color = i == 1 and "#9ad0ff" or "#94a0b0",
                    pointer_events = false,
                })
            end
        end)
    end)
end

function mod.rebuild()
    if not mod.ui then
        return
    end
    mod.ui:build(build)
end

-- ---- gameplay event subscriptions -----------------------------------------

gwe.events.on("player_damaged", function(p)
    local dmg = tonumber(p.damage) or 0
    mod.damage_events = mod.damage_events + 1
    mod.last_event = string.format("damaged -%.0f HP (hp %.0f)", dmg, tonumber(p.hp) or 0)
    mod.ui_dirty = true
    log(string.format("player_damaged %.0f -> hp %.0f", dmg, tonumber(p.hp) or 0))
end)

gwe.events.on("item_picked", function(p)
    local section = tostring(p.section or "?")
    local count = tonumber(p.count) or 1
    mod.pickup_events = mod.pickup_events + 1
    mod.last_event = string.format("picked %s x%d", section, count)
    mod.ui_dirty = true
    log(string.format("item_picked %s x%d", section, count))
end)

gwe.events.on("money_changed", function(p)
    mod.money_events = mod.money_events + 1
    mod.last_event = string.format("money %d", tonumber(p.money) or 0)
    mod.ui_dirty = true
    log(string.format("money_changed -> %d", tonumber(p.money) or 0))
end)

-- ---- scripted demo timeline (deterministic by frame tick) ------------------

local function tick_events(t)

    -- The first `item` kind registry entry: the HUD `Use` action consumes it.
    local consumable = mod.consumable
    if t == 15 then
        gwe.actor.apply_damage(12)
    elseif t == 35 then
        gwe.inventory.add_money(350)
    elseif t == 50 then
        local section = mod.items[#mod.items] or "bread"
        gwe.inventory.add(section, 1)
        mod.last_event = "looted " .. section
        mod.ui_dirty = true
    elseif t == 70 then
        gwe.actor.apply_damage(8)
    elseif t == 85 then
        gwe.inventory.add_money(120)
    elseif t == 100 then
        local section = consumable or mod.items[#mod.items] or "bread"
        gwe.events.emit("item_picked", { section = section, count = 1 })
    elseif t == 110 then
        gwe.actor.apply_damage(5)
    end
end

gwe.on("sim_tick", function(ev)
    mod.tick = tonumber(ev and ev.tick) or (mod.tick + 1)
    tick_events(mod.tick)
    if mod.ui_dirty then
        mod.ui_dirty = false
        mod.rebuild()
    end
end)

-- ---- module lifecycle ------------------------------------------------------

mod.ui = gwe.ui.screen(SCREEN, build)

function mod.on_load()
    log("module loaded")
    mod.rebuild()
end

function mod.on_unload()
    gwe.events.off("player_damaged")
    gwe.events.off("item_picked")
    gwe.events.off("money_changed")
end

function mod.stats()
    local state = gwe.actor.state()
    return {
        version = mod.version,
        tick = mod.tick,
        hp = state.hp,
        max_hp = state.max_hp,
        stamina = state.stamina,
        ammo = state.ammo,
        money = state.money,
        rows = #mod.items,
        equipped = mod.equipped,
        damage_events = mod.damage_events,
        pickup_events = mod.pickup_events,
        money_events = mod.money_events,
    }
end

-- Startup: state first (so the first HUD sync sees the baseline), then the
-- event subscriptions are already in place above.
setup_inventory()
setup_actor()
setup_equip()
gwe.command(
    "log",
    string.format(
        "inventory_demo: %d item stack(s) added, %d row(s) in inventory, consumable %s",
        #mod.items,
        #gwe.inventory.list(),
        tostring(mod.consumable)
    )
)

return mod
