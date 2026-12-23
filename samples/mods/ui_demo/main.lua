-- GWE UI demo mod (UI-4: Lua UI bindings `gwe.ui.*`).
--
-- Load: LuaApi::load_module_vfs("ui_demo", "scripts/ui_demo/main.lua")
-- (see gwe-lua-api/tests/ui_lua.rs and src/bin/ui_lua_bench.rs).
--
-- The module registers the screen `ui_demo` at load time:
--   * view/text/button (top row: title + Start/Close buttons),
--   * tabs (Inventory/Skills/Map), slider + checkbox row,
--   * virtual_list with 1000 rows (only visible rows are laid out/drawn),
--   * scroll container with 20 text lines,
--   * tooltip (hover/flag controlled) and a modal overlay.
--
-- Callbacks (declarative props): `on_click(screen, id)`,
-- `on_change(screen, id, value)`, `on_checked(screen, id, checked)`
-- (falls back to `on_change`), `on_tab(screen, id, index)`,
-- `on_select(screen, id, row)`, `on_dismiss(screen, id)`.
-- Callbacks never run in the engine frame path; they are invoked by the host
-- from `LuaUi::send_event` when the tree emits an action.

local mod = {
    version = 1,
    clicks = 0,
    volume = 50,
    hardcore = false,
    tab = 0,
    selected = 0,
    dismissals = 0,
}

-- Design tokens (merged into the default `gwe_ui::Tokens`).
gwe.ui.theme({
    primary = "#c6983e",
    accent = "#569cd6",
    font_family = "DroidSans",
    font_size_body = 16,
    spacing_md = 12,
    radius_small = 4,
})

-- Rebuilding the screen replaces the tree and its callbacks atomically.
gwe.ui.screen("ui_demo", function(v)
    v:view({
        direction = "column",
        gap = 10,
        padding = 16,
        -- Semi-transparent so the 3D scene stays visible behind the menu.
        background = "#0e1016b3",
        width = "100%",
        height = "100%",
    }, function(root)
        root:view({ direction = "row", gap = 8, align = "center", height = 44 }, function(row)
            row:text(gwe.loc("ui_demo_title", "GWE UI demo"), { font_size = 24, color = "#e6eaf0", grow = 1 })
            row:button("Start", {
                id = "start_button",
                width = 120,
                height = 36,
                on_click = function(screen, id)
                    mod.clicks = mod.clicks + 1
                    gwe.command("log", "ui_demo: start clicked " .. mod.clicks)
                    gwe.ui.set_text(screen, "status_text", "Started x" .. mod.clicks)
                    gwe.ui.set_modal_open(screen, "demo_modal", true)
                end,
            })
            row:button("Close", {
                id = "close_button",
                width = 120,
                height = 36,
                on_click = function(screen, id)
                    gwe.ui.set_modal_open(screen, "demo_modal", false)
                    gwe.ui.set_text(screen, "status_text", "Modal closed")
                end,
            })
        end)

        root:text({ id = "status_text", text = "Ready", font_size = 16, color = "#9ca3af" })

        root:tabs({
            id = "main_tabs",
            tabs = { "Inventory", "Skills", "Map" },
            active = 0,
            height = 36,
            on_tab = function(screen, id, index)
                mod.tab = index
                gwe.ui.set_text(screen, "status_text", "Tab " .. tostring(index))
            end,
        })

        root:view({ direction = "row", gap = 12, align = "center", height = 32 }, function(row)
            row:slider({
                id = "volume_slider",
                min = 0,
                max = 100,
                value = 50,
                step = 5,
                width = 240,
                height = 24,
                on_change = function(screen, id, value)
                    mod.volume = value
                    gwe.ui.set_text(screen, "status_text", "Volume " .. tostring(value))
                end,
            })
            row:checkbox({
                id = "hardcore_check",
                text = "Hardcore",
                checked = false,
                height = 24,
                on_change = function(screen, id, checked)
                    mod.hardcore = checked
                    gwe.ui.set_text(screen, "status_text", "Hardcore " .. tostring(checked))
                end,
            })
        end)

        -- Virtualised list: 1000 rows, only the visible ones are drawn.
        local items = {}
        for i = 1, 1000 do
            items[i] = "log row " .. i
        end
        root:virtual_list({
            id = "log_list",
            items = items,
            row_height = 20,
            height = 260,
            width = 420,
            font_size = 14,
            on_select = function(screen, id, row)
                mod.selected = row
                gwe.ui.set_text(screen, "status_text", "Selected row " .. tostring(row))
            end,
        })

        -- Scroll container with plain text children.
        root:scroll({
            id = "about_scroll",
            height = 110,
            width = 420,
            offset = 0,
        }, function(sc)
            for i = 1, 20 do
                sc:text("about line " .. i, { font_size = 14 })
            end
        end)

        root:tooltip({
            id = "hint_tooltip",
            text = "Hint tooltip",
            visible = false,
            delay = 0.3,
            anchor = "bottom_right",
            offset_x = 16,
            offset_y = 16,
        })

        -- Modal overlay: covers the viewport and captures input while open.
        root:modal({
            id = "demo_modal",
            open = false,
            close_on_backdrop = true,
            animated = false,
            anchor = "top_left",
            width = "100%",
            height = "100%",
            on_dismiss = function(screen, id)
                mod.dismissals = mod.dismissals + 1
                gwe.ui.set_modal_open(screen, "demo_modal", false)
                gwe.ui.set_text(screen, "status_text", "Modal dismissed")
            end,
        }, function(m)
            m:view({
                anchor = "center",
                direction = "column",
                gap = 12,
                padding = 20,
                width = 360,
                background = "#181c24",
                border = 1,
                border_color = "#4c566a",
                radius = 8,
            }, function(box)
                box:text({ id = "modal_title", text = "Demo modal", font_size = 20, color = "#e6eaf0" })
                box:text({
                    id = "modal_body",
                    text = "Click OK or the backdrop (Escape also dismisses).",
                    font_size = 14,
                    color = "#9ca3af",
                    text_wrap = "wrap",
                })
                box:button("OK", {
                    id = "modal_ok",
                    width = 120,
                    height = 36,
                    on_click = function(screen, id)
                        gwe.ui.set_modal_open(screen, "demo_modal", false)
                        gwe.ui.set_text(screen, "status_text", "Modal closed")
                    end,
                })
            end)
        end)
    end)
end)

-- Lightweight HUD screen for the `--sim` link: its text is updated from the
-- `sim_tick` event handler below (`gwe.ui.set_text`) without touching the
-- interactive `ui_demo` screen.
gwe.ui.screen("hud", function(v)
    v:view({
        direction = "column",
        gap = 4,
        padding = 16,
        width = "100%",
        height = "100%",
    }, function(root)
        root:text({
            id = "hud_title",
            text = gwe.loc("ui_hud_title", "GWE HUD"),
            font_size = 18,
            color = "#e6eaf0",
        })
        root:text({
            id = "hud_tick",
            text = "sim tick 0",
            font_size = 14,
            color = "#9ca3af",
        })
    end)
end)

function mod.on_load()
    gwe.command("log", "ui_demo: module loaded")
    -- Simulation -> Lua link: the host pushes `sim_tick` events (`--sim`);
    -- the HUD text is refreshed every few ticks so the draw list is not
    -- rebuilt on every single tick.
    gwe.on("sim_tick", function(ev)
        mod.ticks = (mod.ticks or 0) + 1
        if mod.ticks <= 1 or mod.ticks % 5 == 0 then
            gwe.ui.set_text("hud", "hud_tick", "sim tick " .. tostring(ev.int) .. " | events " .. tostring(mod.ticks))
        end
    end)
end

function mod.on_unload()
    mod.unloaded = true
end

function mod.stats()
    return {
        version = mod.version,
        clicks = mod.clicks,
        volume = mod.volume,
        hardcore = mod.hardcore,
        tab = mod.tab,
        selected = mod.selected,
        dismissals = mod.dismissals,
    }
end

return mod
