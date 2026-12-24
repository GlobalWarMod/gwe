-- GWE HUD demo mod (waves 15B/15C): `gwe.actor.*`, `gwe.inventory.*`,
-- `gwe.events.*`.
--
-- Load: gwe.exe --root D:\Games\GlobalWarRust --level labx8 --play \
--         --ui-lua hud_demo --ui-screen hud --frames 20 --width 1280 --height 720 \
--         --no-vsync --items-selftest --screenshot hud.png
--
-- The `hud` screen is rebuilt every `sim_tick` (the host pushes one per frame):
--   * HP bar (colour by percentage: green > 50%, yellow > 25%, red below) + text,
--   * stamina bar,
--   * ammo / money panel (bottom right),
--   * crosshair (center),
--   * full-screen red flash + "-N HP" text on `player_damaged`,
--   * "+ <section> xN" popups on `item_picked` (fade out over 2.5 s),
--   * "+N RUB" delta on `money_changed`.
--
-- Everything is read from the live Rust state through `gwe.actor.state()` and
-- `gwe.inventory.*`; the mod never writes gameplay state.

local SCREEN = "hud"
local DT = 1.0 / 60.0

local mod = {
    version = 1,
    hud = nil,
    -- damage flash (0..1) + hit text timer
    flash = 0.0,
    hit_text = nil,
    hit_ttl = 0.0,
    -- pickup popups: { { text = "...", ttl = seconds }, ... }
    pickups = {},
    -- last money change (delta + timer)
    money = 0,
    money_delta = 0,
    money_ttl = 0.0,
    ticks = 0,
    damage_events = 0,
    pickup_events = 0,
    money_events = 0,
}

local function clamp(v, lo, hi)
    if v < lo then
        return lo
    end
    if v > hi then
        return hi
    end
    return v
end

local function hp_color(ratio)
    if ratio > 0.5 then
        return "#5bd75b"
    elseif ratio > 0.25 then
        return "#e0b040"
    end
    return "#e05050"
end

-- 12345 -> "12 345"
local function fmt_money(n)
    local out = tostring(math.floor(n))
    while true do
        local replaced, count = string.gsub(out, "^(%d+)(%d%d%d)", "%1 %2")
        if count == 0 then
            break
        end
        out = replaced
    end
    return out
end

local function build(v)
    local state = gwe.actor.state()
    local hp = tonumber(state.hp) or 0
    local max_hp = math.max(tonumber(state.max_hp) or 1, 1)
    local stamina = tonumber(state.stamina) or 0
    local max_stamina = math.max(tonumber(state.max_stamina) or 1, 1)
    local ammo = tonumber(state.ammo) or 0
    local max_ammo = tonumber(state.max_ammo) or 0
    local money = tonumber(state.money) or 0
    local ratio = clamp(hp / max_hp, 0, 1)
    local stamina_ratio = clamp(stamina / max_stamina, 0, 1)

    v:view({
        direction = "column",
        width = "100%",
        height = "100%",
        pointer_events = false,
    }, function(root)
        -- Damage flash: full-screen translucent red overlay.
        if mod.flash > 0.01 then
            local alpha = math.floor(clamp(mod.flash, 0, 1) * 130)
            root:view({
                id = "damage_flash",
                anchor = "top_left",
                offset_x = 0,
                offset_y = 0,
                width = "100%",
                height = "100%",
                shrink = 0,
                background = string.format("#ff2020%02x", alpha),
                pointer_events = false,
            })
        end

        -- HP bar: frame + fill + text.
        root:view({
            id = "hp_bar_bg",
            anchor = "top_left",
            offset_x = 24,
            offset_y = 22,
            width = 264,
            height = 22,
            shrink = 0,
            background = "#0c0e13cc",
            border = 1,
            border_color = "#39404d",
            radius = 4,
        })
        root:view({
            id = "hp_bar_fill",
            anchor = "top_left",
            offset_x = 27,
            offset_y = 25,
            width = math.max(2, math.floor(258 * ratio)),
            height = 16,
            shrink = 0,
            background = hp_color(ratio),
            radius = 3,
        })
        root:text({
            id = "hp_text",
            text = string.format("HP %d / %d", math.floor(hp + 0.5), math.floor(max_hp + 0.5)),
            anchor = "top_left",
            offset_x = 32,
            offset_y = 25,
            shrink = 0,
            font_size = 14,
            font_weight = 700,
            color = "#f2f5f8",
        })

        -- Stamina bar.
        root:view({
            id = "stamina_bar_bg",
            anchor = "top_left",
            offset_x = 24,
            offset_y = 50,
            width = 204,
            height = 10,
            shrink = 0,
            background = "#0c0e13cc",
            border = 1,
            border_color = "#39404d",
            radius = 3,
        })
        root:view({
            id = "stamina_bar_fill",
            anchor = "top_left",
            offset_x = 26,
            offset_y = 52,
            width = math.max(2, math.floor(200 * stamina_ratio)),
            height = 6,
            shrink = 0,
            background = "#4aa3e0",
            radius = 2,
        })

        -- Damage text under the health bar.
        if mod.hit_text and mod.hit_ttl > 0.0 then
            local alpha = math.floor(clamp(mod.hit_ttl / 0.5, 0, 1) * 200) + 40
            root:text({
                id = "damage_text",
                text = mod.hit_text,
                anchor = "top_left",
                offset_x = 24,
                offset_y = 68,
                shrink = 0,
                font_size = 18,
                font_weight = 700,
                color = string.format("#ff706a%02x", alpha),
            })
        end

        -- Crosshair (center).
        root:view({
            id = "crosshair_dot",
            anchor = "center",
            width = 4,
            height = 4,
            shrink = 0,
            background = "#f2f2f2cc",
            radius = 2,
        })
        root:view({
            id = "crosshair_h",
            anchor = "center",
            width = 18,
            height = 2,
            shrink = 0,
            background = "#f2f2f299",
        })
        root:view({
            id = "crosshair_v",
            anchor = "center",
            width = 2,
            height = 18,
            shrink = 0,
            background = "#f2f2f299",
        })

        -- Ammo / money panel (bottom right).
        root:view({
            id = "ammo_bg",
            anchor = "bottom_right",
            offset_x = 24,
            offset_y = 24,
            width = 250,
            height = 56,
            shrink = 0,
            background = "#0c0e13b3",
            border = 1,
            border_color = "#39404d",
            radius = 6,
            padding = 10,
            direction = "row",
            align = "center",
            gap = 14,
        }, function(row)
            row:text({
                id = "ammo_text",
                text = string.format("AMMO %d / %d", ammo, max_ammo),
                font_size = 19,
                font_weight = 700,
                color = "#e6eaf0",
            })
            row:text({
                id = "money_text",
                text = string.format("%s RUB", fmt_money(money)),
                font_size = 18,
                color = "#e0c060",
                grow = 1,
                text_align = "right",
            })
        end)

        -- Money delta (transient, above the ammo panel).
        if mod.money_ttl > 0.0 and mod.money_delta ~= 0 then
            local alpha = math.floor(clamp(mod.money_ttl / 0.4, 0, 1) * 200) + 40
            root:text({
                id = "money_delta",
                text = string.format("%+d RUB", mod.money_delta),
                anchor = "bottom_right",
                offset_x = 24,
                offset_y = 90,
                shrink = 0,
                font_size = 16,
                font_weight = 700,
                color = string.format(
                    mod.money_delta > 0 and "#7ee081%02x" or "#e08a8a%02x",
                    alpha
                ),
            })
        end

        -- Pickup popups (bottom center, newest first).
        local slot = 0
        for i = #mod.pickups, 1, -1 do
            local p = mod.pickups[i]
            if p.ttl > 0.0 then
                slot = slot + 1
                if slot <= 4 then
                    local alpha = math.floor(clamp(p.ttl / 0.6, 0, 1) * 210) + 40
                    root:text({
                        id = "pickup_" .. slot,
                        text = "+ " .. p.text,
                        anchor = "bottom",
                        offset_x = 0,
                        offset_y = 150 + (slot - 1) * 26,
                        shrink = 0,
                        font_size = 20,
                        font_weight = 700,
                        color = string.format("#d8e8ff%02x", alpha),
                    })
                end
            end
        end
    end)
end

function mod.rebuild()
    if not mod.hud then
        return
    end
    local ok, err = pcall(function()
        mod.hud:build(build)
    end)
    if not ok then
        gwe.log("hud_demo: rebuild failed: " .. tostring(err))
    end
end

-- ---- gameplay events (wave 15C) ---------------------------------------------

gwe.events.on("player_damaged", function(p)
    local dmg = tonumber(p.damage) or 0
    mod.damage_events = mod.damage_events + 1
    mod.flash = math.min(1.0, mod.flash + 0.55 + dmg / 100)
    mod.hit_text = string.format("-%d HP", math.floor(dmg + 0.5))
    mod.hit_ttl = 0.9
end)

gwe.events.on("item_picked", function(p)
    local section = tostring(p.section or "?")
    local count = tonumber(p.count) or 1
    mod.pickup_events = mod.pickup_events + 1
    mod.pickups[#mod.pickups + 1] = {
        text = string.format("%s x%d", section, count),
        ttl = 2.5,
    }
    while #mod.pickups > 4 do
        table.remove(mod.pickups, 1)
    end
end)

gwe.events.on("money_changed", function(p)
    local money = tonumber(p.money) or 0
    mod.money_events = mod.money_events + 1
    mod.money_delta = money - mod.money
    mod.money = money
    mod.money_ttl = 1.2
end)

-- Per-frame HUD refresh: the host pushes one `sim_tick` per rendered frame.
gwe.on("sim_tick", function(ev)
    mod.ticks = mod.ticks + 1
    mod.flash = math.max(0.0, mod.flash - DT * 1.8)
    if mod.hit_ttl > 0.0 then
        mod.hit_ttl = mod.hit_ttl - DT
    end
    if mod.money_ttl > 0.0 then
        mod.money_ttl = mod.money_ttl - DT
    end
    for i = #mod.pickups, 1, -1 do
        mod.pickups[i].ttl = mod.pickups[i].ttl - DT
        if mod.pickups[i].ttl <= 0.0 then
            table.remove(mod.pickups, i)
        end
    end
    mod.rebuild()
end)

mod.money = gwe.inventory.money()
mod.hud = gwe.ui.screen(SCREEN, build)

function mod.on_load()
    gwe.command("log", "hud_demo: module loaded")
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
        ticks = mod.ticks,
        hp = state.hp,
        max_hp = state.max_hp,
        ammo = state.ammo,
        money = state.money,
        damage_events = mod.damage_events,
        pickup_events = mod.pickup_events,
        money_events = mod.money_events,
        flash = mod.flash,
        pickups = #mod.pickups,
    }
end

return mod
