-- classes_demo: X-Ray style Lua classes and the ALife spawn factory (wave 17C, D23).
--
-- Run:
--   gwe-headless --root D:\Games\GlobalWarRust --level factory --lua classes_demo
--   gwe-app      --root D:\Games\GlobalWarRust --level factory --play --ui-lua classes_demo
--
-- The module ports the class hierarchy of four GlobalWar scripts in a
-- simplified form (real GW scripts live in `gamedata/scripts/se_*.script` and
-- depend on the whole simulator; here only the class shape is kept):
--
--   * `se_actor`   <- `se_actor.script`   (`se_actor(cse_alife_creature_actor)`)
--   * `se_stalker` <- `se_stalker.script` (`se_stalker(cse_alife_human_stalker)`;
--                     here it inherits `se_actor` to show a 3-level `super` chain)
--   * `se_item`    <- `se_item.script`    (`se_item(cse_alife_item)`)
--   * `se_zones`   <- `se_zones.script`   (`se_zone_anom(cse_anomalous_zone)`,
--                     `se_restrictor(cse_alife_space_restrictor)`)
--
-- The `cse_*` server prototypes come from the `gwe-classes` registry
-- (`gwe.classes.registry()`): every `cse_*` class is a global prototype table
-- with default `__init/on_register/on_unregister/update/name/clsid/position`.
--
-- `mod.on_load` installs the dispatcher (class -> script class, section ->
-- class), runs `gwe.classes.spawn_all()` over `gamedata/spawns/all.spawn` and
-- logs the statistics line `classes_demo: spawned N / skipped M ...`.
-- `mod.run(opts)` can be called again with `{ level = "factory" }` /
-- `{ all = true, limit = N }` / `{ path = "..." }`.

local mod = {
    version = 1,
    spawned = 0,
    registered = false,
    last = nil,
}

-- Extra field set by every ported class on register (sanity check that the
-- script class ran, not only the `cse_*` default method).
local registered_objects = 0

--------------------------------------------------------------------------------
-- se_actor (port of se_actor.script)
--------------------------------------------------------------------------------
class "se_actor"(cse_alife_creature_actor)

function se_actor:__init(section)
    super(section)
    self.m_registred = false
    self.start_position_filled = false
end

function se_actor:on_register()
    cse_alife_creature_actor.on_register(self)
    self.m_registred = true
    self.start_position_filled = true
    registered_objects = registered_objects + 1
end

function se_actor:on_unregister()
    self.m_registred = false
    cse_alife_creature_actor.on_unregister(self)
end

function se_actor:get_location()
    return self.position, self.angle
end

function se_actor:describe()
    return string.format(
        "se_actor(%s) id=%d section=%s at (%0.1f, %0.1f, %0.1f)",
        tostring(self:name()),
        self.id,
        tostring(self:section_name()),
        self.position.x,
        self.position.y,
        self.position.z
    )
end

--------------------------------------------------------------------------------
-- se_stalker (port of se_stalker.script; simplified: inherits se_actor)
--------------------------------------------------------------------------------
class "se_stalker"(se_actor)

function se_stalker:__init(section)
    super(section)
    self.group_id = nil
    self.online = false
    self.death_droped = false
end

function se_stalker:on_register()
    -- `super()` without arguments calls se_actor.on_register(self).
    super()
    self.online = true
    self.npc_ranks = "novice"
end

function se_stalker:switch_online()
    self.online = true
end

function se_stalker:switch_offline()
    self.online = false
end

function se_stalker:describe()
    return "se_stalker(" .. tostring(self:name()) .. ") online=" .. tostring(self.online)
end

--------------------------------------------------------------------------------
-- se_item (port of se_item.script: se_item(cse_alife_item))
--------------------------------------------------------------------------------
class "se_item"(cse_alife_item)

function se_item:__init(section)
    super(section)
    self.m_charges = nil
    self.dynamic_name = nil
end

function se_item:on_register()
    cse_alife_item.on_register(self)
    registered_objects = registered_objects + 1
end

function se_item:on_unregister()
    cse_alife_item.on_unregister(self)
end

function se_item:describe()
    return "se_item(" .. tostring(self:name()) .. ") section=" .. tostring(self:section_name())
end

--------------------------------------------------------------------------------
-- se_zones (port of se_zones.script: anomalous zones and restrictors)
--------------------------------------------------------------------------------
class "se_zone_anom"(cse_anomalous_zone)

function se_zone_anom:__init(section)
    super(section)
    self.enabled = true
    self.respawn_time_sec = 0
end

function se_zone_anom:on_register()
    cse_anomalous_zone.on_register(self)
    registered_objects = registered_objects + 1
    self.m_registred = true
end

function se_zone_anom:update()
    cse_anomalous_zone.update(self)
end

class "se_restrictor"(cse_alife_space_restrictor)

function se_restrictor:__init(section)
    super(section)
    self.distance = 0
end

function se_restrictor:on_register()
    cse_alife_space_restrictor.on_register(self)
    registered_objects = registered_objects + 1
    self.m_registred = true
end

function se_restrictor:describe()
    return "se_restrictor(" .. tostring(self:name()) .. ") section=" .. tostring(self:section_name())
end

--------------------------------------------------------------------------------
-- se_monster (port of se_monster.script: se_monster(cse_alife_monster_base))
--------------------------------------------------------------------------------
class "se_monster"(cse_alife_monster_base)

function se_monster:__init(section)
    super(section)
    self.hp = 100
end

function se_monster:on_register()
    cse_alife_monster_base.on_register(self)
    registered_objects = registered_objects + 1
    self.m_registred = true
end

function se_monster:describe()
    return "se_monster(" .. tostring(self:name()) .. ") section=" .. tostring(self:section_name())
end

--------------------------------------------------------------------------------
-- se_smart_terrain (port of smart_terrain.script: se_smart_terrain(cse_alife_smart_zone))
--------------------------------------------------------------------------------
class "se_smart_terrain"(cse_alife_smart_zone)

function se_smart_terrain:__init(section)
    super(section)
    self.job_count = 0
end

function se_smart_terrain:on_register()
    cse_alife_smart_zone.on_register(self)
    registered_objects = registered_objects + 1
    self.m_registred = true
end

function se_smart_terrain:describe()
    return "se_smart_terrain(" .. tostring(self:name()) .. ") section=" .. tostring(self:section_name())
end

--------------------------------------------------------------------------------
-- Dispatcher: server class (or CLSID) -> script class, spawn section -> class
--------------------------------------------------------------------------------
local function install_dispatcher()
    -- Server classes ported above (simplified: weapons/ammo map to se_item too
    -- because se_weapon/se_ammo are not ported in this demo).
    gwe.classes.register("cse_alife_creature_actor", "se_actor")
    gwe.classes.register("cse_alife_human_stalker", "se_stalker")
    gwe.classes.register("cse_alife_trader", "se_stalker")
    gwe.classes.register("cse_alife_monster_base", "se_monster")
    gwe.classes.register("cse_alife_smart_zone", "se_smart_terrain")
    gwe.classes.register("cse_alife_item", "se_item")
    gwe.classes.register("cse_alife_item_weapon", "se_item")
    gwe.classes.register("cse_alife_item_ammo", "se_item")
    gwe.classes.register("cse_anomalous_zone", "se_zone_anom")
    gwe.classes.register("cse_alife_space_restrictor", "se_restrictor")

    -- Section -> class. Sections without an explicit rule fall back to the
    -- config database (`gwe-configs`, `class = <CLSID text>` of the LTX
    -- section) resolved through the `gwe-classes` registry (the GlobalWar
    -- texts `AI_STL_S`, `AI_TRD_S`, `SM_*`, `SMRTTRRN`, `ZS_*`, `WP_*`, ... are
    -- CLSID aliases there), so only the demo-specific sections stay explicit.
    gwe.classes.set_section_class("actor", "cse_alife_creature_actor")
    gwe.classes.set_section_class("m_trader", "cse_alife_trader")
    gwe.classes.set_section_class("anomal_zone", "cse_anomalous_zone")
    gwe.classes.set_section_class("space_restrictor", "cse_alife_space_restrictor")
    gwe.classes.set_section_prefix("zone_", "cse_anomalous_zone")
    gwe.classes.set_section_prefix("fireball_", "cse_anomalous_zone")
    mod.registered = true
end

local function sorted_pairs(map)
    local list = {}
    for name, count in pairs(map) do
        list[#list + 1] = { name = name, count = count }
    end
    table.sort(list, function(a, b)
        if a.count ~= b.count then
            return a.count > b.count
        end
        return a.name < b.name
    end)
    return list
end

--- Runs the spawn factory (`opts` is passed to `gwe.classes.spawn_all`) and
--- logs the one-line summary. Returns the statistics table.
function mod.run(opts)
    -- `module.on_load` is emitted as one command (so `gwe-headless`
    -- prints it), but the API layers themselves live in `gwe.classes.*`.
    local stats, err = gwe.classes.spawn_all(opts or { all = true })
    if not stats then
        local message = "classes_demo: spawn_all failed: " .. tostring(err)
        gwe.log(message)
        gwe.command("log", message)
        return nil, err
    end
    mod.last = stats
    mod.spawned = stats.spawned
    local parts = {}
    local by_class = sorted_pairs(stats.by_class)
    for i = 1, math.min(#by_class, 8) do
        parts[#parts + 1] = by_class[i].name .. "=" .. tostring(by_class[i].count)
    end
    local all_names = {}
    for name, count in pairs(stats.by_class) do
        all_names[#all_names + 1] = name .. ":" .. tostring(count)
    end
    table.sort(all_names)
    local detail = ""
    if #stats.error_messages > 0 then
        detail = " first_error=" .. tostring(stats.error_messages[1])
    end
    local line = string.format(
        "classes_demo: spawned %d / skipped %d of %d (%s; %s) errors=%d classes=%s%s",
        stats.spawned,
        stats.skipped,
        stats.total,
        table.concat(parts, ", "),
        tostring(stats.source),
        stats.errors,
        table.concat(all_names, " "),
        detail
    )
    gwe.log(line)
    gwe.command("log", line)
    return stats
end

function mod.on_load()
    install_dispatcher()
    mod.run({ all = true })
end

return mod
