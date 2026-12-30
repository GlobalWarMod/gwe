# GWE Lua API (GlobalWar Engine)

Documentation of the **GWE (GlobalWar Engine, Rust)** engine Lua API. Maintained in this repository only;
the xray-16 mod wiki (gw-site, `addons.*`) is separate and is not mirrored here.
Moved from gw-site (waves 13–19).

Russian version: [lua_api.md](lua_api.md).

## API surface and coverage

Cross-check against the sources: which tables and globals are actually registered in the GWE Lua machine and where they are declared. Everything below is verified against the code (`register_fn` and the Lua preludes), not against the plans.

| Table / global | What it gives | Source | Section |
|---|---|---|---|
| `gwe` (core) | `version`, `log`, `tick`, `time`, `command`, `loc*`, `entity*`, `vector`, `on` / `off` | `crates/gwe-lua-api/src/api.rs`, `command.rs`, `world.rs` | "Core: the `gwe` table, globals and userdata" |
| `on`, `off`, `Vector`, `vector`, `Entity`, `class` | adapter globals: subscriptions, userdata, classes | `crates/gwe-script-lua/src/{vm,init,types}.rs` | same section and "`gwe.classes`" |
| `gwe.input` | actions, bindings, key capture | `input/{prelude,natives}.rs` | "`gwe.input`" |
| `gwe.items`, `gwe.inventory`, `gwe.actor`, `gwe.events` | items, inventory and wallet, player state, equipment, named events | `gameplay/{items,inventory,actor,equipment,events}.rs` | "`gwe.items`, `gwe.inventory`, `gwe.actor`, `gwe.events`" |
| `gwe.classes` | X-Ray classes, dispatcher, object factory | `classes/{prelude,natives,mod}.rs` | "`gwe.classes`" |
| `gwe.logic`, `gwe.ai` | NPC schemes, selectors and rules | `logic/mod.rs` | "`gwe.logic`, `gwe.ai`" |
| `gwe.alife` | offline world summary | `crates/gwe-sim/src/lua_bridge.rs` | "`gwe.alife`" |
| `gwe.trade` | traders, prices, deals | `trade/mod.rs` | "`gwe.trade`" |
| `gwe.dialogs` | dialogs, info flags, hooks | `dialogs/mod.rs` | "`gwe.dialogs`" |
| `gwe.cvars` | engine settings (CVars) | `cvars.rs` | "`gwe.cvars`" |
| `gwe.save` | Lua state save/load via hooks and binary IO (core; engine-side hook invocation on save/load is still being wired up) | `save/mod.rs`, `save/io.rs` | "`gwe.save`" |
| `gwe.ui` | declarative screens, callbacks, themes | `ui/{prelude,natives,props,mod}.rs` | "`gwe.ui`" |
| `gwe.net` | network: role, peers, stats, RPC (`rpc`/`rpc_to`/`on_rpc`) and named network events | `net.rs` | "`gwe.net` — network" |
| `gwe.level` | current level name: `gwe.level.name()` (set by the host) | `api.rs`, `scripts.rs` | "`gwe.level` — current level name" |
| `package`, `require`, `dofile`, `loadfile`, `io` | VFS loader of X-Ray scripts: `gamedata/scripts/<name>.script`/`.lua`, or `scripts/<name>/main.lua` per the layout manifest `scripts/gwe_layout.txt`, `require`, `io` (writes go to `appdata/...` only) | `gwe-script-lua/src/{loader,loader_lua,fs}.rs` | "Script loader and X-Ray compatibility", `docs/scripting.md` |
| `gwe.script` | script record store (`db.storage`): index, scalar mirror white list, `store_*` / `field_*` | `script_store.rs`, `db_compat.rs`, `db_lua_a.rs`, `db_lua_b.rs` | "`gwe.script` — script record store (`db.storage` mirror)" |
| none | `gwe.weather`, `gwe.configs`, `gwe.world`, `gwe.hud`, X-Ray callbacks | — | "What the Lua API does not have yet" |

## `gwe.input` — actions and bindings

`gwe` is the Lua API table of the GWE engine (GlobalWar Engine, Rust; the LuaJIT virtual machine `gwe-lua-api`). `gwe.input.*` reads and changes the **live** action layout: a rebind from Lua takes effect in the application immediately, and the layout itself is saved to `<root>/appdata/controls.ltx`.

Actions are the 24 named engine actions (`move_forward`, `move_back`, `move_left`, `move_right`, `jump`, `sprint`, `crouch`, `interact`, `use`, `aim`, `fire`, `reload`, `inventory`, `pause`, `ui_accept`, `ui_cancel`, `ui_up`, `ui_down`, `ui_left`, `ui_right`, `ui_tab`, `ui_back_tab`, `quick_save`, `quick_load`); an action name is not case-sensitive and ignores `_` and `-`. Contexts are `gameplay` (in-game controls) and `menu` (menus and UI): one key name may belong to different actions in different contexts (`Escape` is `pause` in game and `ui_cancel` in menus). An action has its own slot list in each context: `0` is the primary binding, `1` the alternate, further slots are added later; every slot has a priority (higher goes first, equal priorities tie-break by engine action order).

| Function | Arguments | Returns | Notes |
|---|---|---|---|
| `gwe.input.actions()` | — | array `{name, context, ui}` | every engine action; `context` is the default context, `ui = true` marks a UI action |
| `gwe.input.bindings(action[, context])` | action name; context (default: the action's context) | array of binding names by slot | an empty array means the action has no bindings. Names are the same as in `controls.ltx`: `KeyW`, `Space`, `ShiftLeft`, `ArrowUp`, `Digit3`, `Mouse0` (left), `Mouse1` (right), `WheelUp`, `WheelDown`; modifiers are written `Shift+`, `Ctrl+`, `Alt+` (`Shift+Tab`) |
| `gwe.input.entries([context])` | context (default: the live one, `gwe.input.context()`) | array `{action, slot, priority, binding, context}` | every binding of the context in engine action and slot order |
| `gwe.input.rebind(action, slot, binding[, context])` | action, slot number (integer `0..4294967295`), binding name, context (default: the action's context) | `true, {conflicts = {…}}` or `nil, err` | replaces the binding of the slot (a slot past the end appends a binding with the primary slot's priority); the file is saved before the live layout is replaced. `conflicts` are other actions of this context on the same input (the action itself is excluded); a conflict is not an error |
| `gwe.input.unbind(action, slot[, context])` | action, slot, context | `true` or `nil, err` | removes the slot binding, later slots shift up; an empty slot also returns `true` (nothing to change) |
| `gwe.input.unbind_all(action[, context])` | action, context | `true` or `nil, err` | removes every slot of the action in the context |
| `gwe.input.reset([context])` | context (without an argument — both contexts) | `true` or `nil, err` | restores the built-in default layout and saves the file |
| `gwe.input.conflicts(binding[, context])` | binding name, context (default: the live one) | array of action names | who occupies the binding in the context, including the owning action; ordered by priority |
| `gwe.input.save()` | — | `bool` | writes the current layout to `<root>/appdata/controls.ltx`; `false` means the file was not written (the reason is logged as `gwe.input.save: ...`) |
| `gwe.input.context()` | — | `"gameplay"` or `"menu"` | the live application context: `gameplay` while a game is running and the cursor is captured, `menu` otherwise |
| `gwe.input.capture_key(callback)` | function or `nil` | `true` | arms capture: the next key or mouse button press (not a repeat) is swallowed by the application and delivered to `callback(name)` — `"KeyJ"`, `"Mouse0"`; actions and menus do not fire meanwhile. `nil` arms capture without a handler |
| `gwe.input.cancel_capture()` | — | `bool` | cancels the capture; `true` means a capture was armed |
| `gwe.input.is_capturing()` | — | `bool` | whether a capture is armed right now |

The built-in default layout (`gwe.input.reset()`): `gameplay` — `W`/`S`/`A`/`D` and arrows — `move_*`, `Space` — `jump`, `ShiftLeft`/`ShiftRight` — `sprint`, `ControlLeft`/`KeyC` — `crouch`, `KeyE` — `interact` (priority 10) and `use` (0), `Mouse1` — `aim`, `Mouse0` — `fire`, `KeyR` — `reload`, `KeyI`/`Tab` — `inventory`, `Escape` — `pause`, `F5` — `quick_save`, `F9` — `quick_load` (`quick` slot, plan 44D); `menu` — `Enter`/`NumpadEnter` — `ui_accept`, `Escape` — `ui_cancel` (10) and `pause` (0), arrows and `W`/`S`/`A`/`D` — `ui_up`/`ui_down`/`ui_left`/`ui_right`, `Tab` — `ui_tab`, `Shift+Tab` — `ui_back_tab`.

### Example: controls screen

```lua
local mod = {}
local capturing = nil   -- { action, slot, context }

-- A click on a slot: wait for the next press and rebind.
local function begin_capture(action, slot, context)
  capturing = { action = action, slot = slot, context = context }
  -- the next key / mouse press arrives in the callback as "KeyJ" / "Mouse0"
  gwe.input.capture_key(function(binding)
    local target = capturing
    capturing = nil
    if not target then
      return
    end
    local ok, extra = gwe.input.rebind(target.action, target.slot, binding, target.context)
    if ok then
      -- a conflict is not an error: show the clashing actions
      local conflicts = extra.conflicts or {}
      gwe.log("controls: bound " .. target.action .. " -> " .. binding
        .. " (conflicts: " .. table.concat(conflicts, ", ") .. ")")
    else
      gwe.log("controls: rebind failed: " .. tostring(extra))
    end
  end)
end

-- Slot caption: gwe.input.bindings(action, context)[slot + 1]
local jump_keys = gwe.input.bindings("jump", "gameplay")      -- { "Space" }
local clashes = gwe.input.conflicts("KeyE", "gameplay")       -- { "interact", "use" }
local live = gwe.input.context()                              -- "menu" while a menu is open
-- begin_capture("jump", 0, "gameplay")

function mod.on_unload()
  if gwe.input.is_capturing() then
    gwe.input.cancel_capture()
  end
end

return mod
```

### `gwe.input` limitations

- The layout lives in `<root>/appdata/controls.ltx`: sections `[gameplay]` and `[menu]`, lines `action|slot|priority|binding` (for example `jump|0|0|Space`). `rebind`, `unbind`, `unbind_all`, and `reset` save the file themselves; a failed write returns `nil, err` (a message like `save <path>: ...`) and leaves the live layout untouched. An invalid binding name in `rebind` is also `nil, err`, and neither the file nor the layout is touched.
- A binding conflict is not rejected: `rebind` returns `true` with the `conflicts` list, while `conflicts(binding)` reports occupancy.
- Lua errors (not `nil, err`): an unknown action (`gwe.input: unknown action ...`), an unknown context (`gwe.input: unknown context ...`), an argument of the wrong type (including a non-integer or negative `slot`), an invalid binding name in `conflicts`, a `callback` in `capture_key` that is neither a function nor `nil`.
- There is one capture: a repeated `capture_key` replaces the handler. While a capture is armed, actions and menus do not fire, and the mouse wheel and pointer movement do not reach the UI; the completing press is delivered to `callback` and ends the capture.
- `context()`, `entries()`, and `conflicts()` without a context use the live application context (`gameplay` while a game is running and the cursor is captured, `menu` otherwise).

## `gwe.items`, `gwe.inventory`, `gwe.actor`, `gwe.events` — items, inventory, player state and events

The live player state in GWE: the item definition registry (`gwe.items.*`), the inventory and wallet (`gwe.inventory.*`), actor health, stamina, and ammo (`gwe.actor.*`), and named events (`gwe.events.*`). Lua reads and changes the same state as the application, so changes are visible to the game at once; `gwe.inventory` and `gwe.actor` share one wallet.

### `gwe.items` — item registry

The engine builds definitions from configs (`configs/system.ltx`, `weapons/*.ltx`, `misc/items/*.ltx`, `misc/outfit/*.ltx`); sections and lookups are case-insensitive.

| Function | Arguments | Returns | Notes |
|---|---|---|---|
| `gwe.items.list()` | — | array of section names | every definition in the registry, names in lower case |
| `gwe.items.get(section)` | section string | table or `nil` | `{section, name, weight, cost, kind, class, visual, weapon, outfit}`: `name` is the `inv_name` value (a localization string id), `weight` is in kg, `cost` is the price, `kind` is `"item"`, `"weapon"`, `"ammo"`, or `"outfit"` (the raw class for anything else), `class` is the section class (`AMMO`, `WP_PM`, ...), `visual` is the model or `nil`. `weapon = {hit_power, rpm, mag_size, fire_modes, ammo_class}` and `outfit = {max_weight}` exist only for weapons and outfits, otherwise `nil` (a field missing from the config is `nil`). A non-string argument is a Lua error |

### `gwe.inventory` — inventory and wallet

| Function | Arguments | Returns | Notes |
|---|---|---|---|
| `gwe.inventory.list()` | — | array `{section, count}` | stacks in insertion order |
| `gwe.inventory.count(section)` | section | number | stack size; `0` when the item is absent (a non-string argument is also `0`) |
| `gwe.inventory.weight()` | — | number | total weight in kg against the registry (unknown sections weigh 0) |
| `gwe.inventory.money()` | — | integer | wallet balance |
| `gwe.inventory.add(section, n)` | section, count | `true` or `nil, err` | `n` is an integer greater than zero; adds a stack or increases it |
| `gwe.inventory.remove(section, n)` | section, count | `true` or `nil, err` | `nil, err` when fewer than `n` items are held or the section is not in the inventory |
| `gwe.inventory.add_money(n)` | number | new balance or `nil, err` | a negative amount lowers the balance (never below zero); on success emits `money_changed {money}` |
| `gwe.inventory.spend_money(n)` | number | `true` or `nil, err` | `nil, err` when the wallet holds less than `n` (or `n` is negative); on success emits `money_changed {money}` |
| `gwe.inventory.set_money(n)` | number | new balance or `nil, err` | sets the balance directly (negative becomes 0); on success emits `money_changed {money}` |

### `gwe.actor` — player state

| Function | Arguments | Returns | Notes |
|---|---|---|---|
| `gwe.actor.state()` | — | `{hp, max_hp, stamina, max_stamina, ammo, max_ammo, money}` plus the equipment fields (`armor`, `hit_fraction_actor`, `protection`, `weight`, `max_weight`, `weight_bonus`, `artefact_count`, `upgrades_applied`, `equipped`) | `money` is the shared wallet balance (`gwe.inventory.money()`); the equipment fields are described in "Equipment, upgrades and stats" below |
| `gwe.actor.apply_damage(n)` | number | `{damage, hp, max_hp}` | subtracts health (never below 0), `damage` is what was actually taken; `player_damaged` is emitted only when `damage > 0` |
| `gwe.actor.heal(n)` | number | new health | capped at `max_hp`, negative values are ignored |
| `gwe.actor.set_hp(hp)` | number | stored health | clamped to `0..max_hp` |
| `gwe.actor.set_stamina(s)` | number | stored stamina | clamped to `0..max_stamina` |
| `gwe.actor.change_hp(delta)` | number | new health | increment (X-Ray `ChangeHealth`): positive heals, negative hurts; clamped to `0..max_hp` |
| `gwe.actor.change_stamina(delta)` | number | new stamina | increment (X-Ray `ChangePower`); clamped to `0..max_stamina` |
| `gwe.actor.set_ammo(n)` | integer ≥ 0 | stored ammo | clamped to `max_ammo`; a non-integer or negative value is a Lua error |
| `gwe.actor.reload_ammo()` | — | ammo | sets `ammo = max_ammo` |
| `gwe.actor.set_money(n)` | number | new balance or `nil, err` | writes to the shared wallet and emits `money_changed {money}` |

A non-numeric argument of `apply_damage`, `heal`, `set_hp`, `set_stamina`, `change_hp`, `change_stamina` and a non-integer/negative one of `set_ammo` are Lua errors (`gwe.actor.<function>: expected ...`).

### Equipment, upgrades and stats (`gwe.actor.*`)

The equipment layer (`gwe-items::EquipmentState`) keeps slots, equipped items, upgrades and derived stats: item slots and the upgrade catalog are built from the configs (`configs/misc/outfit/**`, `misc/outfit_upgrades/**`, `misc/upgrade_infos/**`) on the first `gwe.actor.equip*` call (lazily, once per session, sharing one parse with `gwe.trade.*`). Equipped items leave the shared inventory: `equip` takes one item out, `unequip` puts it back.

| Function | Arguments | Returns | Notes |
|---|---|---|---|
| `gwe.actor.equip(item)` | item section | `{ok, slot, slot_name, item, replaced}` or `nil, err` | puts one item into its engine slot; the item that occupied the same slot goes back into the inventory (`replaced` is its section or `nil`) |
| `gwe.actor.unequip(slot_or_item)` | slot number (integer `0..255`) or item section | `{ok, slot, slot_name, section}` or `nil, err` | takes the item off and puts it into the inventory |
| `gwe.actor.equipped()` | — | array `{slot, slot_name, item}` | equipped items in ascending slot order |
| `gwe.actor.equipment_stats()` | — | `{ok, armor, hit_fraction_actor, protection, weight, max_weight, weight_bonus, artefact_count, power_loss, control_inertion_factor, upgrades_applied, modifiers, equipped}` | derived stats of the equipped set (fields in the table below) |
| `gwe.actor.apply_upgrade(item, upgrade)` | item section, upgrade node section | `{ok, item, upgrade, target, cost, value, money, upgrades_applied}` or `nil, err` | installs an upgrade node (the item must be equipped or in the inventory), pays `cost` from the shared wallet and emits `money_changed {money}` on success |
| `gwe.actor.upgrades(item)` | item section | array of node sections | which nodes the item already has |
| `gwe.actor.available_upgrades(item)` | item section | array `{section, target, cost, value, property, name, description, icon, known, has_script_hooks}` | nodes installable right now: from the item's unlocked groups, not installed yet, with an effect section (`target`) |

Fields of the `gwe.actor.equipment_stats()` table:

| Field | Meaning |
|---|---|
| `armor` | armour rating `1 - hit_fraction_actor` (`0.0` without armour) |
| `hit_fraction_actor` | fraction of incoming damage that passes through, `0..1` (`1.0` — no reduction) |
| `protection` | `{burn, shock, radiation, chemical_burn, telepatic, strike, explosion, wound, fire_wound, hit_fraction_actor}` — equipped outfit values plus upgrade deltas |
| `weight` | weight of the equipped items, kg (including `inv_weight` deltas) |
| `max_weight` | carry limit `50 + weight_bonus`, kg |
| `weight_bonus` | extra carry weight from the outfit (`additional_inventory_weight2`) and upgrades, kg |
| `artefact_count` | outfit artefact slots plus upgrades |
| `power_loss`, `control_inertion_factor` | equipped outfit values (the maximum over the equipped items) |
| `upgrades_applied` | how many upgrades are installed on the equipped items |
| `modifiers` | `{ [delta key] = sum }` — raw numeric deltas of every equipped upgrade |
| `equipped` | array `{slot, slot_name, item}` (same as `gwe.actor.equipped()`) |

`gwe.actor.state()` additionally reports the equipped-set fields: `armor`, `hit_fraction_actor`, `protection`, `weight`, `max_weight`, `weight_bonus`, `artefact_count`, `upgrades_applied` and `equipped`; the original fields (`hp`, `max_hp`, `stamina`, `max_stamina`, `ammo`, `max_ammo`, `money`) are unchanged.

Engine slots (slot number and `slot_name`): `0` `none` (no slot), `1` `knife`, `2` `pistol`, `3` `rifle`, `4` `grenade`, `5` `binocular`, `6` `bolt`, `7` `outfit`, `8` `pda`, `9` `detector`, `10` `torch`, `11` `artefact`, `12` `helmet`, `13` `backpack`. The number comes from the `slot` key of the config section using SoC numbering: engine slot = `slot + 1`, valid ids are `1..13`. The `slot = 13` of food and medkits is the quick-use marker (it maps to `14`, outside the range), not a slot.

Upgrade groups: an item supports the groups in its `upgrades = up_gr_*`; an installed node unlocks the groups in its `effects = up_gr_*`; a node is available when it is an element of any unlocked group. `available_upgrades` and `apply_upgrade` check the same chain.

#### Example: equipping an outfit and installing an upgrade

```lua
local mod = {}

function mod.on_load()
  -- Put an outfit on from the inventory: the item leaves it for slot 7 (outfit).
  local res, err = gwe.actor.equip("stalker_outfit")
  if not res then
    gwe.log("equip failed: " .. tostring(err))
    return
  end
  gwe.log(string.format("equipped %s -> slot %d (%s), replaced=%s",
    res.item, res.slot, res.slot_name, tostring(res.replaced)))

  -- Derived stats of the equipped set.
  local stats = gwe.actor.equipment_stats()
  gwe.log(string.format("armor=%.2f hit_fraction=%.2f max_weight=%.1f equipped=%d",
    stats.armor, stats.hit_fraction_actor, stats.max_weight, #stats.equipped))

  -- What can be installed on this outfit and how much it costs.
  for _, up in ipairs(gwe.actor.available_upgrades("stalker_outfit")) do
    gwe.log(string.format("upgrade %s cost=%d value=%.0f known=%s hooks=%s",
      up.section, up.cost, up.value, tostring(up.known), tostring(up.has_script_hooks)))
  end

  -- Install a node: the cost is paid from the shared wallet (money_changed).
  local receipt, up_err = gwe.actor.apply_upgrade("stalker_outfit", "up_firsta_stalker_outfit")
  if receipt then
    gwe.log(string.format("applied %s -> %s: cost=%d money=%d upgrades=%d",
      receipt.upgrade, tostring(receipt.target), receipt.cost, receipt.money,
      receipt.upgrades_applied))
  else
    gwe.log("apply_upgrade failed: " .. tostring(up_err))
  end

  -- The player state now carries the equipment fields.
  local state = gwe.actor.state()
  gwe.log(string.format("state: armor=%.2f weight=%.1f/%.1f fire_wound=%.2f upgrades=%d",
    state.armor, state.weight, state.max_weight, state.protection.fire_wound,
    state.upgrades_applied))

  -- Take everything equipped off, back into the inventory.
  for _, item in ipairs(gwe.actor.equipped()) do
    gwe.actor.unequip(item.slot)
  end
end

return mod
```

#### Equipment and upgrade limitations

- A non-string or empty argument is a Lua error from the prelude (`gwe.actor.equip: item must be a non-empty string`, `gwe.actor.unequip: expected a slot id or an item section`, `gwe.actor.apply_upgrade: upgrade must be a non-empty string`); the slot number in `unequip` must be an integer `0..255`. Domain failures return `nil, err` with the engine text: `item '<section>' is not in the inventory`, `item '<section>' has no slot`, `slot <N> (<name>) is empty`, `item '<section>' is not equipped`, `item '<section>' is neither equipped nor in the inventory`, `unknown upgrade '<section>'`, `item '<section>' does not support upgrade '<node>'`, `upgrade '<node>' is not unlocked on item '<section>'`, `upgrade '<node>' is already installed on '<section>'`, `not enough money: need <N>, have <M>`.
- Every mutating call is transactional: on a failure the inventory, the wallet and the equipment state stay as they were; `apply_upgrade` with a zero cost does not touch the balance but still emits `money_changed` on success.
- Stats are computed from equipped items only: upgrades installed on an item in the inventory are remembered for it (`gwe.actor.upgrades(item)`) but do not show up in `equipment_stats()` and `actor.state()` until the item is equipped.
- Protection, armour, `power_loss` and `control_inertion_factor` come from the outfits of the equipment database (`configs/misc/outfit/*`): the first one found is taken as is, the protection values of the rest are summed, and `hit_fraction_actor` takes the minimum; the weight of equipped items missing from the equipment database comes from the `gwe.items` registry.
- Script functors of upgrades (`precondition_functor`, `effect_functor`, `prereq_functor`, `*_parameter`) are not evaluated — a node is only flagged with `has_script_hooks`; technician availability tables (`misc/upgrade_infos/**`) are not exposed to Lua, and the layer performs no "technician/tool required" checks.
- The `inventory_demo` sample (`--ui-lua inventory_demo --ui-hud --hud-inventory`) fills the inventory, equips the first outfit through `gwe.actor.equip` (the call is guarded by `if gwe.actor.equip`) and logs the number of equipped slots. The HUD is enabled by `--ui-hud` and reads the same `gwe.actor.*` / `gwe.inventory.*` state (health, stamina, ammo, money, inventory stacks); `--ui-hud` works only together with `--ui-lua`, and `--hud-inventory` only with `--ui-hud`.

### `gwe.events` — events

| Function | Arguments | Returns | Notes |
|---|---|---|---|
| `gwe.events.on(name, fn)` | event name, function | subscription index (`1..`) | `fn(fields)` is called for every dispatch; a non-string/empty name or a non-function `fn` is a Lua error |
| `gwe.events.off(name[, fn])` | name, function or `nil` | `bool` | with `fn` removes one subscription to that function; without `fn` removes only the calling module's subscriptions (outside a module — unowned ones); `false` when there was nothing to remove |
| `gwe.events.emit(name, payload)` | name, table or `nil` | number of handlers called | a custom event; `payload` reaches the handlers as is (`{}` when `nil`); an empty/non-string name or a non-table `payload` is a Lua error |
| `gwe.events.handlers(name)` | name | number | how many subscriptions the event has right now |

**Engine events** (dispatched by the application; fields arrive as a table):

| Event | When | Fields |
|---|---|---|
| `item_picked` | a `level.spawn` item was picked up in the world (the `interact` action, `E` by default) | `section`, `count` — the picked stack; `money` — the balance after the pickup; `weight` — inventory weight after the pickup, kg; `taken` — how many items have been picked up; `total` — total items on the level |
| `player_damaged` | after `gwe.actor.apply_damage`, when more than zero health was taken | `damage` — health taken, `hp`, `max_hp` |
| `money_changed` | `gwe.inventory.add_money` / `spend_money` / `set_money`, `gwe.actor.set_money`, or the application changing the wallet | `money` — the new balance |

A handler that fails with a Lua error is isolated (`pcall`): the error is logged through `gwe.log` (`gwe.events: handler for '<name>' failed: ...`), and the remaining handlers still run. Handlers may subscribe and unsubscribe during a dispatch — they are taken from a snapshot of the list.

Limitations:

- The VM tracks the owner and generation across nested handlers. Writing `__gwe_module` has no effect on ownership. `gwe.events.off(name)` removes only the calling module's subscriptions.
- A failed chunk, `on_load` or `on_unload` preserves the old registrations and their order. A failed initial load can be retried immediately. A successful replacement retires the old callbacks, queued commands, outgoing RPCs and simulation timers. Queued events use the handlers active at delivery.
- Keep file writes and direct changes to world state or shared Lua tables outside registration hooks. The registration transaction cannot undo these effects.
- Events are synchronous: `emit` and events from Lua (`money_changed`, `player_damaged`) are dispatched right in the call, while `item_picked` arrives from an application frame.

### Engine named events

Besides the application events from the table above (`item_picked`, `player_damaged`, `money_changed`), the engine dispatches named simulation events through `gwe.events.on(name, fn)`. The fields arrive as a table, and subscribing/unsubscribing works the same way (module ownership, `pcall` error isolation).

| Event | When | Fields |
|---|---|---|
| `hit` | a shot hit (successful hit roll, `--combat`) | `attacker`, `victim` — agent indices; `damage` — damage dealt |
| `actor_damaged` | Legacy event. Damage to NPC 0 no longer fires it. Use `player_damaged` for `gwe.actor.apply_damage`. | — |
| `death` | An NPC died | `entity`, `killer` |
| `hear` | a shot as a noise event (`--combat`, up to 8 processed per tick) | `source` — the shooter, `radius` — hearing radius (60 m), `x`, `y`, `z` — the shooter position |
| `squad_alert` | a squad member was wounded or killed (`--combat`); emitted only when at least one ally was alerted (alive, without a target, within 40 m) | `squad` — the ALife squad id or `0`; `members` — how many allies were alerted; `x`, `y`, `z` — the victim position |
| `trade_started` | reserved for wave 19: the variant and the event name exist, but the simulation does not emit it yet | `trader`, `actor` |
| `scheme_switched` | an agent switched its logic scheme/section (by a section rule or a `gwe.logic.set_scheme` / `switch_section` command) | `entity` — agent index, `scheme` — scheme name, `section` — section name as a string |

Limitations:

- `death` and `scheme_switched` travel through a separate queue even at `--lua-events 0`. Both include `epoch`, delivery `tick`, `sequence`, `entity_id`, `generation`, `event_id` and `source` (`npc`, `unknown` or `logic`). NPC sources have `source_id` and `source_generation`. Event identifiers are local to the running world.
- After slot reuse the old section change is discarded. Death retains `entity_id` with `entity = nil`. An unknown or stale source yields `killer = nil`.
- `--lua-events` (default 200) limits notifications and timers. Timers with equal deadlines run in creation order. Missed repeats do not produce a burst. `hear` and `squad_alert` still process up to 8 each per tick.

`gwe.events.on` covers the engine's named events only (an arbitrary payload table). Adapter events (`sim_tick`, `goal_reached`, `entity_moved`, `damage`, `timer` with the fields `{name, subject, int, number, text}`) arrive through `gwe.on` and the global `on` — see "Core: the `gwe` table, globals and userdata".

### Example: HUD driven by events

```lua
local mod = {}
local hp, max_hp = 100, 100
local pickups = {}

gwe.events.on("item_picked", function(p)
  -- p = { section, count, money, weight, taken, total }
  pickups[#pickups + 1] = string.format("+ %s x%d", tostring(p.section), p.count)
  gwe.log("picked " .. tostring(p.section) .. ", taken "
    .. tostring(p.taken) .. "/" .. tostring(p.total))
end)

gwe.events.on("player_damaged", function(p)
  -- p = { damage, hp, max_hp }
  hp, max_hp = p.hp, p.max_hp
  gwe.log(string.format("hit for %d HP -> %d/%d",
    math.floor(p.damage + 0.5), math.floor(p.hp + 0.5), math.floor(p.max_hp + 0.5)))
end)

gwe.events.on("money_changed", function(p)
  gwe.log("money: " .. tostring(p.money))
end)

-- Querying state and acting from Lua.
local state = gwe.actor.state()             -- { hp, max_hp, stamina, max_stamina, ammo, max_ammo, money }
local def = gwe.items.get("bread")          -- name = "st_bread", kind = "item", weight = 0.3
if def then
  gwe.inventory.add("bread", 2)             -- true or nil, err
end
if gwe.actor.state().money >= 500 then
  gwe.inventory.spend_money(500)            -- emits money_changed { money }
end

function mod.on_unload()
  -- the engine would drop them on module unload too; explicit so it does not depend on that
  gwe.events.off("item_picked")
  gwe.events.off("player_damaged")
  gwe.events.off("money_changed")
end

return mod
```

## `gwe.classes` — X-Ray classes, `cse_*` and `se_*`

`gwe.classes.*` — X-Ray server classes in Lua: the `class "name"(parent)` syntax, global `cse_*` prototypes, a dispatcher from a server class to a Lua class, and the object factory over `all.spawn` / `level.spawn`. Code is written in the X-Ray `.script` style: `class "se_actor"(cse_alife_creature_actor)`, `function se_actor:__init(section) super(section) ... end`.

### X-Ray class syntax

A module source passes the `transform_class_syntax` rewrite before it reaches the VM: `class "Name"(parent)` becomes `class("Name", parent)`, and `class "Name"` becomes `class("Name")`. The rewrite is applied when a module is loaded or reloaded from VFS (`load_module_vfs` / `reload_module_vfs`); raw Lua passed to `eval` is not transformed.

| Form | What it does |
|---|---|
| `class "Name"(parent)` | declares a class with a parent class; the class table is exported as the global `Name` |
| `class "Name"` | a root class without a parent |
| `class(parent)` / `class()` | the old anonymous wrapper (`cls.new(...)`, `self:init(...)`) — for compatibility |
| `super(...)` | calls the parent class method with the same name for the current `self` |
| `isinstance(obj, target)` | `true` when `obj` is an instance of the class `target` (a class table or a name string) or of its descendant |
| `get_class(obj)` | the class name of the instance as a string or `nil`; there is no `obj:get_class()` method |

Example:

```lua
class "se_actor"(cse_alife_creature_actor)

function se_actor:__init(section)
  super(section)                 -- cse_alife_creature_actor.__init
  self.m_registred = false
end

function se_actor:on_register()
  cse_alife_creature_actor.on_register(self)
  self.m_registred = true
end

function se_actor:describe()
  return tostring(self:name()) .. " section=" .. tostring(self:section_name())
end

class "se_stalker"(se_actor)

function se_stalker:__init(section)
  super(section)                 -- se_actor.__init -> cse_alife_creature_actor.__init
  self.online = false
end
```

### `cse_*` and `se_*` prototypes

The global `cse_*` tables are built once from the `gwe-classes` registry (69 xray-16 classes). Each `cse_*` is a class table with `__index` over the parent chain (`cse_alife_human_stalker` → `cse_alife_human_abstract` → … → `cse_abstract`). Root classes carry default methods inherited by the whole chain:

| Method | What it does |
|---|---|
| `__init(self, section)` | stores `_section_name = section` (when passed) and sets `_initialized = true` |
| `on_register(self)` | sets `_registered = true` |
| `on_unregister(self)` | sets `_registered = false` |
| `update(self)` | empty |
| `name(self)` | returns `self.m_name` |
| `clsid(self)` | returns `self.class_id`, or `self.clsid` when it is absent |
| `position(self)` | returns `self.position` |
| `spawn_ini(self)` | returns `nil` |
| `section_name(self)` | returns `self._section_name` |

Instances (from the factory, `create`, `instantiate`) carry the fields: `id`, `spawn_id`, `parent`, `_section_name`, `class_name`, `platform_class` (the same value), `class_id`, `clsid`, `version`, `script_class`, `m_name`, `position`, `angle`, `respawn_time`, `flags`. `position` and `angle` are `{x, y, z}` tables with `__call`: both `obj.position` and `obj:position()` work (the same table). The X-Ray call style `cse_alife_item.on_register(self)` and `self:on_register()` are equivalent. Registry categories (`gwe.classes.registry()[i].category`): `abstract`, `alife_object`, `dynamic_object`, `item`, `weapon`, `ammo`, `outfit`, `creature`, `actor`, `monster`, `zone`, `anomaly`, `smart_cover`, `vehicle`, `helicopter`, `squad`, `trader`, `restrictor`, `other`.

`se_*` are **script classes** declared by a mod (`class "se_actor"(…)`). The registry has a default per server class (`gwe.classes.registry()[i].script_class`): for example `cse_alife_creature_actor` → `se_actor`, `cse_alife_human_stalker` → `se_stalker`, `cse_alife_item` → `se_item`, `cse_alife_item_weapon` → `se_weapon`, `cse_anomalous_zone` → `se_zone_anom`, `cse_alife_space_restrictor` → `se_restrictor`, `cse_alife_smart_zone` → `se_smart_terrain`, `cse_alife_monster_base` → `se_monster`, `cse_alife_online_offline_group` → `se_squad`, `cse_smart_cover` → `se_smart_cover`. The full list of defaults (GlobalWar class ports): `se_car`, `se_actor`, `se_heli`, `se_stalker`, `se_invbox`, `se_item` (and `se_eatable`, `CSE_NewAttachableItem`), `se_ammo`, `se_artefact`, `se_item_bolt`, `se_outfit`, `se_detector`, `se_explosive`, `se_grenade`, `se_helmet`, `se_pda`, `se_item_torch`, `se_weapon`, `se_weapon_automatic_shotgun`, `se_weapon_magazined`, `se_weapon_magazined_w_gl`, `se_weapon_shotgun`, `se_level_changer`, `se_monster`, `se_mgun`, `se_lamp`, `se_physic` (and `se_layout_decor`), `se_squad` (and `sim_squad_scripted`), `se_smart_terrain`, `se_restrictor`, `se_trader`, `se_zone_anom`, `se_smart_cover`, `se_zone_torrid`, `se_zone_visual`. These are only defaults: the actual Lua class is picked by the dispatcher (`gwe.classes.register` and section rules). 8-character CLSID texts from `class = ...` (including the GlobalWar aliases `AI_STL_S`, `AI_TRD_S`, `S_ACTOR`, `SM_*`, `SMRTTRRN`, `ZS_*`, `WP_*`, …) also resolve to a registry class — both `register` and `resolve` work with them.

### Dispatcher and factory `gwe.classes.*`

| Function | Arguments | Returns | Notes |
|---|---|---|---|
| `gwe.classes.register(key, script_class)` | class name, 8-character CLSID text or integer | `true` or `nil, err` | binds a server class to a Lua class; re-registering the same key replaces the script class (the counter does not grow). `nil, err` — an empty/non-string key, a non-integer number or an empty class name |
| `gwe.classes.set_section_class(section, class_name)` | section, class name or `false` | `true` or `nil, err` | an explicit section-to-class rule (case-insensitive); `false` clears the rule |
| `gwe.classes.set_section_prefix(prefix, class_name)` | prefix, class name or `false` | `true` or `nil, err` | a rule for every section starting with the prefix; the longest matching prefix wins, and an exact section rule always takes priority; `false` clears the rule |
| `gwe.classes.spawn_all([opts])` | table `{all, level, path, limit}` or `nil` | statistics table or `nil, err` | the factory over `all.spawn` / `level.spawn`; see the fields below |
| `gwe.classes.create(class_or_clsid, fields)` | name/CLSID (string or number), fields table or `nil` | object or `nil, err` | for a single object: resolves the script class through the dispatcher, calls `__init(section)` and `on_register()` |
| `gwe.classes.instantiate(class_or_name, fields)` | class table or name string, fields table | object or `nil, err` | no dispatcher and no `on_register()`: only `__init(section)`; an unknown class — `nil, err` |
| `gwe.classes.resolve(key)` | name/CLSID | script class name or `nil` | never raises: a bad argument gives `nil` |
| `gwe.classes.registered()` | — | array `{key, script_class}` | in registration order (1-based) |
| `gwe.classes.count()` | — | number | number of registrations |
| `gwe.classes.registry()` | — | array `{name, parent, clsid, script_class, category, clsid_texts}` | a copy of the `gwe-classes` registry list (69 classes); `clsid_texts` is a 1-based array of the class CLSID texts |
| `gwe.classes.registry_count()` | — | number | registry size |
| `gwe.classes.is_a(class_name, base_name)` | two name strings | `bool` or `nil, err` | along the full C++ inheritance graph (secondary bases included); `is_a(x, x)` is `true`; a non-string argument gives `nil, err` |

`spawn_all` options: `all` (`true` — `spawns/all.spawn`), `level` (`levels/<level>/level.spawn`), `path` (a file path; the format follows the file name: `level.spawn` is level, otherwise all), `limit` (a non-negative integer: above zero — take only the first N objects, `0` — no limit). Without `level` and `path` it reads `all.spawn`. The root is resolved by the `GameDataRoot` rules: the game root and the `gamedata` folder itself yield one `gamedata` directory (never a doubled `gamedata` segment), and the file is looked up as `<gamedata>/spawns/all.spawn` or `<gamedata>/levels/<level>/level.spawn`. An explicit `path` is relative to `gamedata` or absolute inside it; `..` and escaping `gamedata` are rejected. A bad option type (not a table, a non-boolean `all`, a negative/non-integer `limit`), an invalid level name or path, or a missing file gives `nil, err`.

How the class of a spawn object is resolved by its section:

1. a Lua rule — an exact `set_section_class`, otherwise the longest matching `set_section_prefix` (case-insensitive);
2. the `gwe-configs` database: the section's `class = <text>` (with LTX inheritance) → the `gwe-classes` registry class and the numeric `class_id` (an FNV hash of the text);
3. the class key → script class: `register` (by class name, CLSID text or number), then the registry default `script_class`, then a Lua class of the same name.

Configs are loaded lazily on the first `spawn_all`; a root without `configs/` yields an empty database and step 2 is skipped.

Fields of the `spawn_all` statistics table:

| Field | Meaning |
|---|---|
| `source` | path of the spawn file that was read |
| `source_root` | resolved `gamedata` directory the file was selected from |
| `source_format` | `"all"` or `"level"` |
| `source_total` | total objects in the file |
| `total` | how many objects were processed (with `limit` applied) |
| `spawned` | objects created |
| `skipped` | objects skipped (a class without a Lua class, or an `__init` / `on_register` error) |
| `errors` | how many were skipped due to a Lua error in `__init` / `on_register` |
| `by_class` | `{ [script class name] = count }` of created objects |
| `skipped_by_class` | `{ [class or section] = count }`: the mapped class/section when the class is missing, the script class name on an error |
| `skipped_by_section` | `{ [section] = count }` |
| `warnings` | array of spawn reader warnings |
| `error_messages` | up to 8 Lua error texts |
| `objects` | array of created instances (1-based); the factory also stores the latest results in `gwe.classes.objects` and `gwe.classes.last_stats` |

### Example: dispatcher and `spawn_all`

```lua
local mod = {}

function mod.on_load()
  -- server class (or a CLSID text/number) -> our Lua class
  gwe.classes.register("cse_alife_creature_actor", "se_actor")
  gwe.classes.register("cse_alife_human_stalker", "se_stalker")
  gwe.classes.register("cse_alife_item", "se_item")
  gwe.classes.register("cse_anomalous_zone", "se_zone_anom")
  -- sections without a class in the configs — by explicit rules
  gwe.classes.set_section_class("actor", "cse_alife_creature_actor")
  gwe.classes.set_section_class("anomal_zone", "cse_anomalous_zone")
  gwe.classes.set_section_prefix("zone_", "cse_anomalous_zone")

  local stats, err = gwe.classes.spawn_all({ all = true })
  if not stats then
    gwe.log("classes: spawn_all failed: " .. tostring(err))
    return
  end
  gwe.log(string.format("classes: spawned %d / skipped %d of %d (errors=%d, objects=%d)",
    stats.spawned, stats.skipped, stats.total, stats.errors, #stats.objects))
  for class_name, n in pairs(stats.by_class) do
    gwe.log("classes: " .. tostring(class_name) .. " = " .. tostring(n))
  end
end

return mod
```

The `classes_demo` sample ports 7 classes (`se_actor`, `se_stalker`, `se_item`, `se_zone_anom`, `se_restrictor`, `se_monster`, `se_smart_terrain`), registers 10 server-class → script-class pairs (including `cse_alife_trader` → `se_stalker`, `cse_alife_item_weapon` and `cse_alife_item_ammo` → `se_item`) and the section rules `actor`, `m_trader`, `anomal_zone`, `space_restrictor` plus the `zone_`, `fireball_` prefixes.

### `gwe.classes` limitations

- The `class "..."` rewrite is a byte scanner, not a Lua parser: comments (`--`, `--[[ … ]]`, `--[==[ … ]==]`) and strings are left alone; a `class` after `.` or `:` is not rewritten (`foo.class "x"()` stays as is); the parent is a single `[A-Za-z0-9_.:]` identifier, and expressions such as `class "x"(a or b)` are not supported and produce a regular Lua syntax error. The line count is preserved, so error positions match the original source.
- `super(...)` works only inside a class method (outside one it raises `super() called outside of a class method`); when the parent has no method of that name it raises `parent of class '...' has no method '...'`. A method wrapper costs one `pcall` per call and drops the inner traceback frames; a method set through `rawset` is not wrapped and cannot use `super`.
- Re-declaring `class "Name"(parent)` (a module hot reload) with the same parent clears the class table and its methods in place (methods not re-declared disappear, live instances see the new ones); a different parent is an error `class '...' is already defined with another parent`.
- During a reload, the old module's `on_unload` and `on_unregister` use its own methods. On rollback, objects created by the replacement run its `on_unregister`. If the VM enforces per-call limits, each of these finalizers receives a separate budget. Exhausting it leaves cleanup of the remaining objects unaffected.
- `spawn_all` reads the file on a worker thread (not on the VM thread): the container is streamed through a fixed buffer, only the requested `limit` range is parsed, and the parsed prefix is cached per file content generation (path, format, size, modification time). Limits before allocation: file up to 512 MB, 131,072 records, `section`/`name` strings up to 512 bytes, at most 32,768 objects per reply (with a warning), bounded warnings; cancellation, an exceeded time budget (3 s) or a parse error frees the whole package. It is a one-shot operation, not a per-frame path; the ~96 MB game-level graph is never read. `source_total` for `level.spawn` needs one header pass over the records, for `all.spawn` the declared vertex count is used (a stream mismatch is warned and corrected on a full read).
- Classes without a registered Lua class are not created and go to `skipped`. Example of `classes_demo` on the real `all.spawn` (22,081 objects): `spawned 8036 / skipped 14045` (`se_zone_anom=5446`, `se_restrictor=1241`, `se_smart_terrain=569`, `se_item=777`, `se_stalker=2`, `se_actor=1`), `errors=0` — the skipped ones are classes without a ported `se_*` in the demo or without a class alias.
- `create` and `instantiate` differ: `create` resolves the script class through the dispatcher and calls `__init(section)` + `on_register()`, while `instantiate` calls only `__init(section)` (no dispatcher, no `on_register`). A Lua error during initialization is not hidden: the object does not enter `objects`, `errors` and `skipped` grow, and `create`/`instantiate` return `nil, err`.
- `obj:clsid()` returns `class_id` — the numeric hash of the 8-character `class = ...` text from the config (or `clsid` from the fields), not the 64-bit X-Ray `CLASS_ID`. `isinstance` and `get_class` only understand objects created by the factory / `create` / `instantiate`; on arbitrary tables `get_class` returns `nil`.

## `gwe.logic`, `gwe.ai` — NPC schemes and selectors

`gwe.logic.*` and `gwe.ai.*` — the NPC logic layer: the active scheme and section of an agent, switching commands, statistics and custom Lua selector predicates. The model is X-Ray: LTX logic sections of the scheme families `walker`, `camper` (including `animpoint`), `patrol`, `sleeper`, `combat`, `meet`, `follow`, `mob_home`; section rules (`on_actor_dist_le/ge`, `on_timer`, `on_hit`, `on_actor_damaged`, `on_signal`, `on_info`, `active`), `logic@...` wrappers. The simulation performs the rule-based switches itself (deterministically, within a budget), while Lua can read the state, queue commands and add its own selectors and rules.

### Schemes, sections and selectors

| Scheme | Default section | Name aliases |
|---|---|---|
| `walker` | `walker@default` | `walk` |
| `camper` | `camper@guard` | `camp`, `animpoint` |
| `patrol` | `patrol@route` | — |
| `sleeper` | `sleeper@wounded` | `sleep` |
| `combat` | `combat@engage` | `combat_camper` |
| `meet` | `meet@default` | — |
| `follow` | `follow@leader` | — |
| `mob_home` | `mob_home@zone` | `mobhome`, `home` |

Built-in rule selectors: `Always` (unconditional), `DistanceLe(m)` and `DistanceGe(m)` (horizontal distance to the current destination; an agent that is not walking carries infinity, so distance rules never fire), `HpPctBelow(pct)` (strictly below, 0..100), `DamagedRecent` (damage within the last 90 ticks), `HeardRecent` (a stimulus within the last 120 ticks; in the simulation — an enemy spotted), `EnemySeen` (alert/combat or a current combat target), `TimerElapsed(secs)` (time since the section was activated, seconds). Section rules are checked in declaration order: the first matching one with a different target wins; a switch to the same section is a no-op.

The built-in table (used when no LTX logic is loaded) gives a cycle: `walker@default` → (hp < 40 %) `sleeper@wounded`, (distance to the destination ≤ 2 m) `camper@guard`, (2.5 s) `walker@patrol`; `camper@guard` and `walker@patrol` → (hp < 40 %) `sleeper@wounded`; `camper@guard` → (4 s) `walker@patrol`; `walker@patrol` → (10 s) `walker@default`; `sleeper@wounded` → (8 s) `walker@default`; `camper@rest` → (6 s) `walker@default`; `meet@default` → (5 s) `walker@default`; `patrol@route`, `follow@leader` and `mob_home@zone` → (30 s), `combat@engage` → (10 s) `walker@default`. `logic@...` blocks and the sections of the scheme families are read from the `gwe-configs` files (`logic@` is a wrapper whose rules come from `active`); the supported LTX fields are `on_actor_dist_le*`, `on_actor_dist_ge*`, `on_timer` / `on_game_timer`, `on_hit` / `on_actor_damaged` (→ `DamagedRecent`), `on_signal` (→ `HeardRecent`), `on_info` (branches `{condition} target`). Section parameters (`path_walk`, `path_look`, `use_camp`, `def_state_standing`, `def_state_moving*`, `sound_idle`, `radius`, `meet_distance`, `close_distance`, `far_distance`, `combat_range`, `sniper` / `sniper_mode`, `shoot`, `wakeable`, `move_type`, `formation`, `commander`, `active`, `prior`) are stored in the section table; unresolved rule targets and skipped sections do not break the table.

### `gwe.logic` — state and commands

| Function | Arguments | Returns | Notes |
|---|---|---|---|
| `gwe.logic.get_logic(id)` | non-negative integer (agent index) | `{id, scheme, section, switches}` or `nil` | `scheme` is the scheme name as a string; `section` is the **numeric** section index (not a name!); `switches` — switches of the agent. A bad `id` gives `nil` without an error |
| `gwe.logic.list()` | — | array of the same `{id, scheme, section, switches}` tables | for every agent of the last published snapshot (1-based) |
| `gwe.logic.stats()` | — | `{tick, switches, arrivals, evaluated, agents, sections, selectors, rules}` | `tick` — the snapshot tick; `switches` — total scheme switches; `arrivals` — destination arrivals; `evaluated` — agent evaluations by the selector phase (cumulative); `agents` — agent count; `sections` — 1-based array of section names (`sections[section + 1]` is the name for the `get_logic` section); `selectors` and `rules` — how many Lua selectors and rules are registered |
| `gwe.logic.set_scheme(id, scheme[, section])` | agent id, scheme name, section name or `nil` | `bool` | queues a command that the host applies on the next tick; `false` — the queue is full (4096). `scheme` must be a non-empty string, otherwise a Lua error; without `section` the scheme default section is used |
| `gwe.logic.switch_section(id, section)` | agent id, section name | `bool` | the same for a concrete section (`camper@guard`); an empty/non-string section is a Lua error |

The `id` of `set_scheme` / `switch_section` is a non-negative integer (or an object with a numeric `.id` field); otherwise a Lua error `expected a non-negative integer entity id`. Unknown schemes, sections and out-of-range agent ids are silently skipped by the host.

### `gwe.ai` — custom selectors and rules

| Function | Arguments | Returns | Notes |
|---|---|---|---|
| `gwe.ai.register_selector(name, fn)` | name (non-empty string), predicate function | `bool` | `fn(input) -> bool`; `true` — the selector is registered or updated; `false` — an empty name or the limit is reached (64); a non-string name or a non-function is a Lua error |
| `gwe.ai.bind_selector(from_section, selector, to_section)` | section name, selector name, section name | `bool` | a rule: while the agent is in `from_section`, switch to `to_section` when `selector` is true. `false` — the selector is not registered, a section name has no `@`, a name is empty or the limit is reached (256); a duplicate rule is not added again; non-string arguments are a Lua error |

`fn(input)` receives a table: `id` — agent index, `tick`, `hp_pct` (0..100), `dist_to_goal` (horizontal distance to the destination, m; infinity for a standing agent), `scheme` (scheme name as a string), `section` (numeric section index), `enemy_seen` (bool), `damaged` (bool — damage within the last 90 ticks). Any `true` or non-`false`/non-`nil` value counts as true; a Lua error inside the predicate counts as `false`.

### Example: the `low_health` selector and `scheme_switched`

```lua
local mod = { switches = 0 }

local function low_health(input)
  if type(input) ~= "table" then
    return false
  end
  return input.hp_pct ~= nil and input.hp_pct < 35
end

function mod.on_load()
  -- a custom Lua selector and a switch rule: walker@default -> sleeper@wounded
  gwe.ai.register_selector("low_health", low_health)
  gwe.ai.bind_selector("walker@default", "low_health", "sleeper@wounded")

  gwe.events.on("scheme_switched", function(ev)
    -- ev = { entity, scheme, section }
    mod.switches = mod.switches + 1
    gwe.log(string.format("logic: agent %d -> %s (%s)",
      ev.entity, tostring(ev.scheme), tostring(ev.section)))
  end)

  gwe.on("sim_tick", function(ev)
    if ev and ev.int and ev.int % 60 == 0 then
      local stats = gwe.logic.stats()
      local a0 = gwe.logic.get_logic(0)
      if a0 then
        gwe.log(string.format(
          "logic: tick=%d switches=%d agents=%d | agent 0: %s / %s",
          stats.tick, stats.switches, stats.agents, tostring(a0.scheme),
          tostring(stats.sections[a0.section + 1])))
      end
      -- switch agent 0 to the sleeper scheme (default section — sleeper@wounded)
      gwe.logic.set_scheme(0, "sleeper")
    end
  end)
end

return mod
```

### `gwe.logic` and `gwe.ai` limitations

- Lua runs on the VM thread while the simulation runs on the host thread. `set_scheme` and `switch_section` only queue a command (FIFO, at most 4096); the host applies it on the next tick and skips unknown schemes/sections/ids. `get_logic`, `list` and `stats` read the last published snapshot (updated every 8 ticks), so they may lag behind the current state.
- Selectors and rules are read by the host through a registration version counter; the limits are 64 selectors and 256 rules. `bind_selector` requires the selector to be registered already and both section names to contain `@`; it does not check whether the sections exist in the logic table — a rule for a missing section simply never fires.
- Lua rules are checked only when the built-in section rules did not switch the agent. The predicate is called inside the budgeted selector phase: at most 64 calls per tick; the result is cached for 32 ticks within one section activation, agent generation and selector/rule set version (a section switch via `switch_to`/`LogicCommand`, `respawn` and re-registering a selector under the same name reset the cache immediately; `false` at tick 0 is a valid result); with no registered selectors the phase never enters Lua.
- `scheme_switched` includes `entity`, `scheme` and `section` for each committed section change. The old 16-event limit has been removed.

## `gwe.alife` — squads, terrains and offline jobs

`gwe.alife.*` — a summary of the offline ALife world (squads, online/offline state, smart terrains, derived jobs). The functions are always available when the Lua bridge is open (the prelude is installed when the VM opens), including without `--combat`: the synchronization runs every Lua tick (`run_lua_step`) and publishes the snapshot only when it changed. Without `--alife` the offline world is not built — the functions exist but return zeros.

### `gwe.alife.squads()` and `gwe.alife.terrain_count()`

| Function | Returns | Notes |
|---|---|---|
| `gwe.alife.squads()` | a table | `total`, `online`, `offline` — squads; `agents_online`, `agents_offline` — members; `terrains`, `terrains_real`, `terrains_synthetic` — smart terrains; `purposes = {trade, rest, outpost, generic}`; `jobs = {idle, guard, patrol, sleep, trade}` — squads per derived job |
| `gwe.alife.terrain_count()` | number | number of registered smart terrains (same as `terrains`) |

The offline world is enabled by `--alife`: the squad count comes from `--alife-squads` (200 by default), the step runs every `--alife-rate` ticks (60 by default, that is 1 Hz). Smart terrains come from the level data, and synthetic ones are added when places are short (`terrains_real` / `terrains_synthetic`); the 120 m online bubble around the agent centroid tags squads online/offline. Squad jobs: `idle`, `guard`, `patrol`, `sleep`, `trade`.

### Example: offline world summary

```lua
local mod = {}

function mod.report()
  local s = gwe.alife.squads()
  local j = s.jobs
  gwe.log(string.format(
    "alife: squads total=%d online=%d offline=%d agents=%d/%d terrains=%d (real=%d synthetic=%d) jobs=%d/%d/%d/%d/%d",
    s.total, s.online, s.offline, s.agents_online, s.agents_offline,
    s.terrains, s.terrains_real, s.terrains_synthetic,
    j.idle, j.guard, j.patrol, j.sleep, j.trade))
  gwe.log(string.format(
    "alife: terrain_count=%d trade=%d rest=%d outpost=%d generic=%d",
    gwe.alife.terrain_count(),
    s.purposes.trade, s.purposes.rest, s.purposes.outpost, s.purposes.generic))
end

function mod.on_load()
  gwe.on("sim_tick", function(ev)
    if ev and ev.int and ev.int % 60 == 0 then
      mod.report()
    end
  end)
end

return mod
```

### `gwe.alife` limitations

- The summary is read-only: the functions change nothing in the world, and `squads()` builds a fresh table from the last snapshot on every call.
- Without `--alife` (or before the first ALife step) all fields are zero: `total = 0`, `terrains = 0`, `terrain_count() = 0`.
- The snapshot is refreshed on every Lua tick even without `--combat`, but the offline world itself steps once per `--alife-rate` ticks, so the values change at that frequency.
- Jobs and terrain purposes are derived estimates of the simulation (from the squad state and the terrain type), not saved data; across runs with the same `--alife` and seed they are deterministic.

## `gwe.trade` — trade

`gwe.trade.*` — trading between the actor and traders: the trader list, prices, buying and selling, trader stock and the carry limit. Traders are read from the configs on the first `gwe.trade.*` call (lazily, once per session; `configs/misc/trade/**`: `trader.ltx`, `trade_*.ltx`, the `[buy_*]` / `[sell_*]` profiles, `discounts.ltx`); without a `configs/` folder the market is empty and can be filled from Lua through `register_trader`. The inventory, wallet and item registry are the same as in `gwe.inventory.*` and `gwe.items.*`. The semantics follow the engine (`xray-16/src/xrGame/trade2.cpp`): `buy` is the actor buying from a trader, `sell` is the actor selling to a trader.

| Function | Arguments | Returns | Notes |
|---|---|---|---|
| `gwe.trade.list_traders()` | — | array of ids | trader ids (strings, sorted) |
| `gwe.trade.trader(id)` | id | table or `nil` | the trader description (fields in the table below); a non-string id is a Lua error |
| `gwe.trade.price(trader, item[, count[, side]])` | trader id, item section, count (integer ≥ 1, 1 by default), `"buy"` (default) or `"sell"` | `{ok, trader, item, count, unit, total, side}` or `nil, err` | the price at item condition `1.0`: `unit` per item, `total` for `count`; `side` is case-sensitive |
| `gwe.trade.buy(trader, item, count)` | id, section, count | receipt or `nil, err` | a purchase: the item must be in the trader's `[sell_*]` list and in stock |
| `gwe.trade.sell(trader, item, count)` | id, section, count | receipt or `nil, err` | selling to the trader: the item must be in the `[buy_*]` list, the condition counts as `1.0` |
| `gwe.trade.stock(trader, item)` | id, section | number | the trader's stock of the item; `0` when absent |
| `gwe.trade.max_weight()` | — | number | carry limit in kg (`50` by default) |
| `gwe.trade.set_max_weight(kg)` | number | the stored limit | clamped at zero from below; a non-number is a Lua error |
| `gwe.trade.register_trader(def)` | table | `true` or `nil, err` | a synthetic trader (replaces a same-named one) together with its stock |

A purchase/sale receipt: `{ok, trader, item, count, unit_price, total, money, stock, weight}` — `unit_price` per item, `total` spent (purchase) or earned (sale), `money` — the balance after the deal, `stock` — the trader's remaining stock of the item, `weight` — inventory weight after the deal, kg. A successful deal emits `money_changed {money}`.

Fields of the `gwe.trade.trader(id)` table:

| Field | Meaning |
|---|---|
| `id`, `file` | trader id (the `[trader]` section name in lower case) and the config file path relative to `configs/` |
| `buy_condition`, `sell_condition`, `buy_supplies`, `price_profile` | section names and values from the config (`nil` when absent) |
| `condition_factor` | `buy_item_condition_factor`: the minimum condition at which the trader accepts an item (`0.3` in the base configs) |
| `discounts` | array of discount section names from the `discounts` list (`{= ...}` prefixes stripped) |
| `discount_section`, `discount_buy`, `discount_sell` | the unconditional discount section picked and its `buy` / `sell` multipliers (`1.0` when there is no discount) |
| `buy`, `sell` | `{ [item section] = price factor }` — the `[buy_*]` (the trader buys from the actor) and `[sell_*]` (the trader sells to the actor) whitelists |
| `goods` | the `[supplies_*]` assortment: array `{section, count, probability, price, sell_price, stock}`, where `price` is the price the actor pays and `sell_price` the price the actor gets at condition `1.0` |
| `stock` | array `{section, count}` of the current stock |
| `max_weight` | the current carry limit, kg |

`register_trader(def)` takes `{id, buy, sell, goods, condition_factor, discount_buy, discount_sell}`: `buy` and `sell` are `{section = factor}`, `goods` is `{section = count}`; only `id` is required, the rest defaults to empty lists, `condition_factor = 0.3` and `discount_buy = discount_sell = 1.0`. The stock of the new trader is seeded from `goods`.

The price is `cost * condition_factor(condition) * factor * discount`, where `condition_factor(condition) = (condition * 0.9 + 0.1) ^ 0.75` (`1.0` at `1.0`), `factor` is the trader whitelist factor and `discount` is `discount_buy` for a purchase and `discount_sell` for a sale; the result is floored and clamped to `1..1_000_000`.

The order of `buy` checks: count, trader, item definition in the registry, the `sell` whitelist, stock, whether the wallet covers the total, and the carry limit (inventory weight plus the purchase weight must not exceed `max_weight`). The order of `sell` checks: count, trader, definition, how many items are held, the `buy` whitelist, and a condition not below `condition_factor`. A success is applied as a whole: a purchase spends money, adds the item and reduces the stock; a sale removes the items, adds money and increases the stock.

**Errors.** Domain failures return `nil, err` with the engine text, and a failed call changes neither the inventory, nor the wallet, nor the trader stock: `unknown trader '<id>'`, `unknown item '<section>'`, `trader '<id>' does not sell '<section>'`, `trader '<id>' does not buy '<section>'`, `trader '<id>' has <N> of '<section>', wanted <M>`, `not enough '<section>': have <N>, wanted <M>`, `not enough money: need <N>, have <M>`, `too heavy: <W> kg > <M> kg`, `item condition <c> is below the accepted <m>`, `count must be positive`. Argument errors are raised by the prelude with `error(...)`: `gwe.trade.buy: trader must be a non-empty string`, `gwe.trade.buy: count must be a positive integer`, `gwe.trade.price: count must be a positive integer`, `gwe.trade.price: side must be "buy" or "sell"`, `gwe.trade.trader: id must be a string`, `gwe.trade.set_max_weight: kg must be a number`, `gwe.trade.register_trader: expected a table`, `gwe.trade.register_trader: <buy|sell|goods> must be a table`; malformed keys and values inside `buy`/`sell`/`goods` are Lua errors too (`... keys must be item sections`, `... must be a number`, `... must be a non-negative integer`).

### Example: trade (trade_demo)

```lua
local mod = {}

function mod.trade()
  -- 1. Traders from the configs.
  local traders = gwe.trade.list_traders()          -- { "trade_barman", ... }
  local barman = gwe.trade.trader("trade_barman")   -- { id, goods = {...}, stock = {...}, ... }

  -- 2. Price: buying and selling.
  local price = assert(gwe.trade.price("trade_barman", "bread", 3))
  gwe.log(string.format("bread x3: unit=%d total=%d side=%s",
    price.unit, price.total, price.side))

  -- 3. A custom trader (headless runs, tests, an addition to the configs).
  assert(gwe.trade.register_trader({
    id = "trade_demo_shop",
    buy = { bread = 0.5, medkit = 0.5 },   -- the trader buys from the actor
    sell = { bread = 1.0, medkit = 1.0 },  -- the trader sells to the actor
    goods = { bread = 5, medkit = 2 },     -- initial stock
    condition_factor = 0.3,
    discount_buy = 1.0,
    discount_sell = 0.9,
  }))

  -- 4. A deal: a receipt or nil, err; a failure changes nothing.
  gwe.inventory.set_money(1000)
  local receipt, err = gwe.trade.buy("trade_demo_shop", "bread", 2)
  if receipt then
    gwe.log(string.format("buy: unit=%d total=%d money=%d stock=%d weight=%.2f",
      receipt.unit_price, receipt.total, receipt.money, receipt.stock, receipt.weight))
  else
    gwe.log("buy failed: " .. tostring(err))
  end

  local sold, sell_err = gwe.trade.sell("trade_demo_shop", "bread", 1)
  if not sold then
    gwe.log("sell failed: " .. tostring(sell_err))
  end

  -- 5. Failures: stock, the trader's whitelist, an unknown trader, the carry limit.
  gwe.trade.buy("trade_demo_shop", "bread", 99)        -- out of stock
  gwe.trade.buy("trade_demo_shop", "wpn_pm_bas", 1)    -- not sold by this trader
  gwe.trade.buy("no_such_trader", "bread", 1)          -- unknown trader
  gwe.trade.set_max_weight(0.1)
  local heavy, heavy_err = gwe.trade.buy("trade_demo_shop", "bread", 1)  -- too heavy
  gwe.trade.set_max_weight(50)

  -- 6. An argument error is a Lua error (caught with pcall).
  local ok, call_err = pcall(gwe.trade.buy, "trade_demo_shop", "bread", 0)
  gwe.log("count=0 -> " .. tostring(ok) .. " / " .. tostring(call_err))
end

return mod
```

### `gwe.trade` limitations

- Script discount functors (`{= heavy_pockets_functor_5} discount_...`) cannot be evaluated from Rust: the unconditional entry of the `discounts` list (the first one without a `{=}` prefix, usually `discount_0`) is picked and its `buy` / `sell` multipliers go into the price. Conditional discounts (rank, faction, reputation) are ignored; with no unconditional entry the multipliers are `1.0`.
- The `probability` of `[supplies_*]` is informational: the market stocks the full `count` at once (deterministically, without rolls).
- Selling from Lua always counts at condition `1.0` (the engine `sell_with_condition` is not exposed to Lua), while the trader's `condition_factor` is still checked: an item with a worse condition cannot be sold through Lua.
- The `gwe.trade.max_weight()` limit is separate from `actor.state().max_weight` (equipment): `buy` compares the inventory weight (`gwe.inventory.weight()`) with `gwe.trade.max_weight()`.
- The configs are parsed lazily, on the first `gwe.trade.*` call (one parse shared with the equipment layer, once per session); without a `configs/` folder the market is empty and `list_traders()` returns an empty array.
- There is no direct stock API (`set_stock` / `restock`) in Lua: the stock is changed by purchases, sales and `register_trader`; registering the same id again replaces the trader and re-seeds the stock from `goods`.
- The market state lives in run memory: items bought and sold change the stock until the run ends and it never returns to the configs.
- The `trade_started` event is not dispatched yet (see "Engine named events").
- Deals are serialized by a mutex (Lua and the host may trade from different threads); the lock order is market first, then inventory. The headless demo run: `gwe-headless --root <game folder> --level factory --lua trade_demo --lua-events 200 --ticks 600 --agents 20`.

## `gwe.dialogs` — X-Ray dialogs

`gwe.dialogs.*` — X-Ray dialogue graphs: the XML catalog (`configs/gameplay/dialogs*.xml`, `character_dialogs*.xml`, NPC profiles `character_desc*.xml`), the dialog session (current phrase, replies, conditions, actions), the actor's info flags and Lua predicate and action hooks. The real GW data: 87 XML files, 841 dialogs, 4445 phrases. The database loads lazily, on the first `gwe.dialogs.*` call (57–62 ms — longer than the API open itself, so not at `LuaApi::open`); the measured time is reported in `info().load_ms`. A missing or broken catalog yields an empty database with diagnostics and never panics.

| Function | Arguments | Returns | Notes |
|---|---|---|---|
| `gwe.dialogs.list()` | — | array of ids | every dialog in the database, sorted |
| `gwe.dialogs.has(id)` | id | `bool` | whether the dialog is in the database |
| `gwe.dialogs.available(id[, profile])` | id, NPC profile name or `nil` | `true` or `false, reasons` | dialog-level conditions (`precondition`, `has_info`, `dont_has_info`); with `profile` the dialog must also be listed by the profile (`start_dialog` / `actor_dialog`). `reasons` is an array of labels (see below) |
| `gwe.dialogs.open(id[, speaker])` | id, optional numeric WorldView entity ID | state table or `nil, err` | Call `available` first. A bound session expires when its speaker disappears or the world is replaced. |
| `gwe.dialogs.current()` | — | state table or `nil` | the open session or `nil` |
| `gwe.dialogs.select(index[, revision])` | zero-based reply index and displayed revision | step table or `nil, err` | Pass the displayed revision for delayed commands. Omitting it selects in the current session. |
| `gwe.dialogs.close()` | — | `bool` | drops the session; `true` when one was open |
| `gwe.dialogs.info()` | — | table | session state, database counters, event log |
| `gwe.dialogs.set_info(id[, on])` | id, `bool` (`true` by default) | `bool` | sets or clears an actor info flag (game state that lives between sessions) |
| `gwe.dialogs.has_info(id)` | id | `bool` | whether the info flag is set |
| `gwe.dialogs.register_predicate(name, fn)` | name (`module.func`), function | `bool` | the callback for `<precondition>module.func` / `{=module.func}`; `false` — an empty name or the limit is reached (128) |
| `gwe.dialogs.register_action(name, fn)` | name, function | `bool` | the callback for `<action>module.func`; the limit is 128 |

Predicates cannot open, close or advance a dialog. Built-in debits, grants and flags commit together. Lua actions run after success. Saves preserve earned progress, while sessions bound to a live NPC close on load.

The state table (`open`, `current`):

| Field | Meaning |
|---|---|
| `revision` | Unique identity of this presentation. Refresh after every step or load. |
| `ok` | `true` — in `open` only |
| `id` | dialog id |
| `phrase` | current phrase id (`"0"` for the start phrase) |
| `text` | the phrase `<text>`: a localization key or a literal (localize with `gwe.loc`) |
| `script_text` | the phrase `<script_text>` or `nil` (not executed) |
| `caption` | the dialog `<caption>` or `nil` |
| `finished`, `finish_reason` | whether the session ended and why: `no_replies`, `no_available_replies`, `step_limit`, `jump:<dialog>` |
| `replies` | array of the current phrase replies (see below) |
| `actions` | in `open` and `select` only: the actions the engine invoked, `{name, args, ok}`; in `select` only `name` and `ok` are filled |
| `events` | in `open` and `select` only: the log lines the call added |

A reply `replies[i]`: `index` (0-based, the value to pass to `select`), `phrase` (target phrase id), `to_dialog` (dialog id for a cross-dialog jump), `text`, `script_text`, `is_final`, `is_dummy` (the phrase has neither `text` nor `script_text`), `available`, `reason` (the first failed condition label or `nil`) and `blocked_by` (the array of every failed label).

The step table (`select`): `ok`, `index`, `phrase`, `text`, `script_text`, `jump_to` (dialog id on a cross-dialog jump), `finished`, `finish_reason`, `actions`, `events`, `snapshot` (the state table after the step; `nil` on a cross-dialog jump).

Fields of `gwe.dialogs.info()`: `loaded` (always `true`), `load_ms`, `dialogs`, `phrases`, `replies` (number of `next` links in the database), `errors_total` (XML parse errors), `money`, `relation`, `infos`, `facts`, `predicates`, `actions` (registered hook names), `events` (session log lines), `dialog`, `phrase`, `steps`, `finished`, `finish_reason` and `errors` (Lua hook errors, accumulated since the last `open`).

Reason labels (in `reasons`, `reason` and `blocked_by`): `unknown_dialog:<id>`, `profile_unknown:<profile>`, `profile_no_dialog:<profile>`, `has_info:<id>`, `dont_has_info:<id>`, `predicate_false:<module.func>`, `predicate_unknown:<module.func>`, `expr_false:<expression>`, `expr_unknown:<name>`, `missing_phrase:<id>`.

The engine also understands the built-in X-Ray conditions and actions: conditions `{actor_has_info(id)}`, `{actor_has_item(section[, count])}`, `{actor_has_money(amount)}`, `{actor_relation_ge(value)}`, `{actor_faction_is(id)}`, `{actor_has_fact(name)}`; actions `{actor_give_item}`, `{actor_take_item}`, `{actor_add_money}`, `{actor_take_money}`, `{actor_give_info}`, `{actor_disable_info}`, `{actor_set_fact}`, `{actor_change_relation}`, plus the `<give_info>` / `<disable_info>` tags of a dialog and a phrase. Money and items come from the shared inventory (`gwe.inventory.money()` / `count`), and the info flags are the ones of `gwe.dialogs.has_info`. A session is protected from cycles: at most 512 said phrases (`step_limit`).

### Lua hooks: predicates and actions

A Rust native cannot call back into Lua (the VM thread is busy), so the prelude collects the predicate results before the native call itself: the internal `_predicts(id)` lists every `(name, args)` pair of the dialog graph (the dialog, phrases, `next cond`), the prelude calls the registered function of each one with the context `{name, args, dialog, phrase, money, relation, faction, infos, facts}` and passes the results to the native. The result key is `name`, or `name(a,b)` for a call with arguments.

- A Lua error in a predicate is isolated with `pcall`: the predicate counts as `false` and the error text goes to `info().errors` (`predicate <name>: ...`).
- An unregistered predicate fails its condition with `predicate_unknown:<name>`; an unregistered action is logged with `ok = false`.
- An action runs after the native returns: `open` and `select` report `actions` (name, arguments, `ok`), and the prelude invokes the functions right away; an action error goes to `info().errors` (`action <name>: ...`). In `select` no arguments are passed to an action (`args = {}`).
- In the context `money` is the shared wallet balance (`gwe.inventory.money()`), `infos` and `facts` are the current sets of the actor, `relation` is `0` by default and `faction` is `nil` until the host sets it; `relation`, `faction` and `facts` cannot be changed from Lua (facts change only through built-in dialog actions).

### Example: walking a dialogue branch (dialogs_demo)

```lua
local mod = { action_hook_calls = 0 }
local DIALOG = "bar_arena_man_job"   -- the Bar arena manager dialog

function mod.walk()
  -- 1. Hooks: the arena dialog runs a script action when a fight starts.
  gwe.dialogs.register_action("dialogs.break_dialog", function(ctx)
    -- ctx = { name, args, dialog, phrase, money, relation, faction, infos, facts }
    mod.action_hook_calls = mod.action_hook_calls + 1
  end)
  gwe.dialogs.register_predicate("dialogs_demo.always_false", function(ctx)
    return false
  end)

  -- 2. The catalog (the database is parsed on this first call).
  local ids = gwe.dialogs.list()
  local info = gwe.dialogs.info()
  gwe.log(string.format("%d dialog(s), %d dialogs / %d phrases in db, load %.2f ms",
    #ids, info.dialogs, info.phrases, info.load_ms))

  -- 3. Availability: a real dialog has no reasons, a foreign id does.
  local ok, reasons = gwe.dialogs.available(DIALOG)
  local bad, bad_reasons = gwe.dialogs.available("no_such_dialog")
  gwe.log(string.format("available(%s)=%s; available(no_such_dialog)=%s reason=%s",
    DIALOG, tostring(ok), tostring(bad), tostring(bad_reasons and bad_reasons[1])))

  -- 4. Open it: phrase 0 with eight replies, exactly one available.
  local state, err = gwe.dialogs.open(DIALOG)
  if not state then
    gwe.log("open failed: " .. tostring(err))
    return
  end
  for _, reply in ipairs(state.replies) do
    gwe.log(string.format("reply[%d] '%s' available=%s reason=%s",
      reply.index, gwe.loc(reply.text), tostring(reply.available), tostring(reply.reason)))
  end

  -- 5. A locked reply: nil, err, the state stays on phrase 0.
  local bad_select, bad_err = gwe.dialogs.select(state.replies[2].index)
  gwe.log(string.format("select(locked) -> %s, err='%s'; phrase=%s",
    tostring(bad_select), tostring(bad_err), gwe.dialogs.current().phrase))

  -- 6. The available reply -> phrase 11 ("I am ready." / "I am not ready.").
  local step = assert(gwe.dialogs.select(state.replies[1].index))
  gwe.log(string.format("select(0) -> phrase '%s' '%s' finished=%s",
    step.phrase, gwe.loc(step.text), tostring(step.finished)))

  -- 7. "I am ready." -> phrase 111: info flags and the dialogs.break_dialog action.
  local last = assert(gwe.dialogs.select(gwe.dialogs.current().replies[1].index))
  gwe.log(string.format("phrase '%s' finished=%s reason=%s fight_1=%s hook_calls=%d",
    last.phrase, tostring(last.finished), tostring(last.finish_reason),
    tostring(gwe.dialogs.has_info("bar_arena_fight_1")), mod.action_hook_calls))

  -- 8. The session log and closing.
  local done = gwe.dialogs.info()
  gwe.log(table.concat(done.events, " | "))
  gwe.log("close()=" .. tostring(gwe.dialogs.close()))
end

return mod
```

### `gwe.dialogs` limitations

- Dynamic dialogs (`<init_func>`, about 100 in the GW database, for example `hello_dialog`, `dm_universal_dialog`) are not executed: the script builds the phrases, the database has no static phrase `"0"`, so `open` returns `nil, err` `dialog '<id>' has no start phrase '0'`.
- `<script_text>` (`dialog_manager.create_bye_phrase` and the like) is not executed — the value is only reported in `script_text`.
- Dialog texts are localized through the string table (`gwe.loc`); when the key is missing from `text/rus`, the key itself is shown. In the real GW data about 39 % of the phrases have no translation in `text/rus` (1573 out of 4101).
- `open(id)` does not check the dialog conditions (just like the engine) — check availability with `available(id[, profile])`.
- `available`, `open` and `select` recompute the predicates over the whole dialog graph on every call; with different arguments the key is `name(a,b)`, falling back to `name`.
- The hook registries are their own (not `gwe.ai`), with limits of 128 predicates and 128 actions; a hook belongs to its owner module and is dropped when the module is unloaded or reloaded (like `gwe.events` subscriptions); a failed reload rolls back the hooks the failed attempt added.
- One active session per engine: `open` replaces the previous one; `select` after the session finished gives `nil, err` `dialog session already finished`, and `select` with an out-of-range index gives `reply index <N> is out of range (0..<M>)`.
- Argument errors are raised by the prelude (`gwe.dialogs.has: dialog id must be a non-empty string`, `gwe.dialogs.select: index must be a non-negative integer`, `gwe.dialogs.register_predicate: predicate must be a function`, `gwe.dialogs.set_info: on must be a boolean`); domain failures return `nil, err` (`unknown dialog '<id>'`, `dialog '<id>' has no start phrase '0'`, `dialog '<id>' has no phrase '<id>'`, `reply <N> ('<phrase>') is not available: ...`, `dialog session already finished`).
- The `events` list is a diagnostic line format (`started:`, `phrase:`, `info:`, `action:`, `builtin:`, `condition:`, `jump:`, `finished:`, `diag:`) and is not a public contract.
- The dialog window in the application: `gwe.exe --root <game folder> --level factory --play --dialog bar_arena_man_job` (the dialog panel in the UI pass; with `--ui-lua` the UI pass runs in overlay mode) and `--dialog-profile <profile>` — additionally check that the dialog is offered to the NPC profile (requires `--dialog`); a foreign profile gives `profile_no_dialog:<id>`, an unknown one `profile_unknown:<id>`. The panel's own strings (`Choose`, `Close`, `[locked]`, `(final)`) are English: there is no localization for `gwe-ui` in the project. The headless demo run: `gwe-headless --root <game folder> --level factory --lua dialogs_demo --lua-events 200 --ticks 120 --agents 20`.

## `gwe.quests` — quest markers

Pass `npc:<id>:<generation>` as the `target` to `gwe.quests.accept` or `gwe.quests.accept_catalog` to track a live NPC on the PDA. Use the original simulation event's `entity_id` and `generation` and pass their level of origin as `level`. Keep that identity when the NPC travels. The PDA shows the position of a living target on the loaded level and hides the pin in transit or after the NPC dies. The reference is saved with the quest.

A campaign can also bind quest story IDs to live NPCs via `gamedata/configs/pda_story_npcs.csv`. Start the file with `story_id,home_level,slot,generation` and add one unquoted row per binding, such as `guide,factory,1,3`. Blank lines and lines starting with `#` are ignored. Story IDs are case-insensitive and unique, the home level must have a PDA map area, and the slot and nonzero generation come from the NPC's original simulation identity. A valid file replaces the legacy `[pda_story_npcs]` section of `game_maps_single.ltx`. An invalid file produces a warning and the PDA uses the legacy section.

## `gwe.cvars` — engine settings (CVars)

Engine cvar registry (`gwe-core::cvars`): typed values with ranges and flags (`archive` — saved to `appdata/gwe_settings.ltx`, `cheat`, `runtime`, `hidden`). Mods can read and change settings at runtime; subsystems apply changes by `revision()`.

* `gwe.cvars.get(name)` → value string | `nil, err` (`unknown cvar '<name>'`).
* `gwe.cvars.set(name, value)` → `true` | `nil, err`; `value` is a string or a number/boolean (converted to string); type, range and enum names are validated; error: `bad value for <name> (expected <type/range>): '<value>'`.
* `gwe.cvars.list([filter])` → array of tables `{ name, value, default, kind, help, archive, cheat, runtime, hidden }`; `filter` is a case-insensitive name substring; `hidden` cvars are listed only when a filter is given.
* `gwe.cvars.reset(name)` / `gwe.cvars.reset("all")` → `true` | `nil, err`; resets to the default and clears the CLI lock; without an argument resets everything.

Built-in cvars (`register_engine_cvars`, 33): render — `r_deferred`, `r_shadows`, `r_shadow_res`, `r_tonemap` (`none|reinhard|aces|xray`), `r_exposure`, `r_vsync`, `r_water`, `r_clouds`, `r_cloud_shadow`, `r_cloud_density`, `r_cloud_opacity`, `r_rain`, `r_sky`, `r_pbr`, `r_hdr`, `r_view_far`, `r_cull`, `r_portal_cull`, `r_statics`, `r_fixed_time`, `r_weather`, `r_weather_hour`, `r_shader_cache`, `r_shader_dir`, `r_sync_shaders`; game/sim — `g_sim_agents`, `g_fixed_time`; input — `in_sensitivity`; sound — `snd_enabled`, `snd_volume`; network — `net_port`, `net_max_clients`; console — `con_open`, `con_height`, `con_font_scale`.

`r_portal_cull` is retained for compatibility. Both `0` and `1` are valid writes. `gwe.cvars.get("r_portal_cull")` always returns `"0"`. The engine logs one deprecation warning per run and omits the setting when writing the profile. Spatial culling of the world depends on `r_cull` at startup.

Values coming from the command line (`--cvar name=value` and the mapping of the other flags) are locked for the session: the `appdata/gwe_settings.ltx` archive never overrides them (priority CLI > file > default); `gwe.cvars.reset` clears the lock.

### `gwe.cvars` limitations

- The section is available when the engine is created with a registry (`LuaApiConfig::with_cvars`); `gwe-headless` creates its own default registry.
- `set` updates the registry immediately; applying it to subsystems (renderer, simulation, sound) is done by the application via `revision()` — some cvars are stored only and will be wired as subsystems are ported.
- Changes to `cheat` cvars are not replicated over the network (local client/host settings).

## `gwe.level` — current level name and game time

| Function | Returns | Notes |
|---|---|---|
| `gwe.level.name()` | string | the level name set by the host (`LuaApiConfig::with_level_name` / `LuaApi::set_level_name`); empty by default. In X-Ray mode the shim global `level.name()` reads it |
| `gwe.level.get_time_hours()` / `get_time_minutes()` / `get_time_days()` | number | game time of day: the Lua API has no game clock yet (`gwe.time`, W2), so all three answer `0` — a documented default, not an error; the X-Ray shim `level.get_time_hours/minutes/days` forward here |

## `gwe.configs` — LTX reading and writing (`ini_file` / `system_ini()`)

A thin facade over the same store as the X-Ray `ini_file` (plan 50 §4, W1; `crates/gwe-lua-api/src/xray_ini.rs`): reads go through `gwe-assets` (`LtxEditor`/`LtxDocument`, with `#include` and `[section]:base`), writes are line-preserving edits (`LtxEditor`) through the `gwe-assets` write targets. The section exists only with the X-Ray shim (`gwe.configs` is created by the shim prelude).

| Function | Arguments | Returns | Notes |
|---|---|---|---|
| `gwe.configs.system()` | — | `ini_file` object | same as `system_ini()` (one singleton per VM: `rawequal(gwe.configs.system(), system_ini())`) |
| `gwe.configs.open(path)` | virtual path | `ini_file` object | same as `ini_file(path)`: a new handle (read-only by default), the parsed text is shared through the cache |
| `gwe.configs.from_string(text)` | LTX text | `ini_file` object | same as `create_ini_file(text)`: an in-memory document, read-only |
| `gwe.configs.read(path, section, key)` | path, section, key | string or `nil` | the value of `key` (quotes kept, as `r_string`); missing section/key — `nil` |
| `gwe.configs.section(path, section)` | path, section | table `{key = value}` or `nil` | a copy of the section (`r_line` over every line); missing section — `nil` |
| `gwe.configs.sections(path)` | path | array of section names | file order |
| `gwe.configs.write(path, section, key, value)` | path, section, key, value | `true` | writes into the per-path handle (created on the first call, `set_readonly(false)`); reaches the disk only with `gwe.configs.save(path)` |
| `gwe.configs.save(path)` | path | `true` or `nil, message` | writes the handle to the target selected by `XrayCompat::ini_save_mode` |
| `gwe.configs.invalidate(path\|nil)` | path or `nil` | number of dropped documents | drops the parse cache of a path (or the whole cache) — after the configs changed on disk; live handles keep their uncommitted edits (`write → invalidate → save` writes the edits, a `create_ini_file` document is not lost) |

**Where writes go (`XrayCompat::ini_save_mode`, `LtxSaveMode`):** `GamedataConfigs` (default — `gamedata/configs`, as GW), `AppData` (the `appdata` overlay), `Both` (both; the path must be in the `configs/...` form). `appdata/...` paths always write the overlay. Reads always check the overlay first, then the game tree, so a write is visible immediately. The write targets are `gwe-assets` (`GamedataConfigsTarget` / `AppDataTarget` / `LtxSaveTarget`): atomic writes (temporary file + rename), an 8 MiB cap, rejection of `..`, absolute paths, drives, NUL and `$alias$`. Details and limitations — `docs/scripting.md` §6.2 (Russian).
## `gwe.script` — script record store (`db.storage` mirror)

Core of the `db` compatibility (plan 50 §3.5, hybrid C+D): the Lua record `db.storage[id]` stays a Lua table, while the `id -> record` index, the `id <-> entity` binding and the white-listed scalar mirror live in Rust (`gwe-sim::script_store::{ScriptStore, ScriptFields, MirrorField}`). The host attaches the store with `LuaApiConfig::with_script_store(Arc<dyn ScriptStoreHost>)`; without it the natives are safe (`false`/`nil`) and the records stay plain Lua tables. The `gwe.script` table is created only when the X-Ray shim is on (`XrayCompat { shim: true, .. }`); the `db` facade (`db.storage`, `db.actor`, `_gw_internal.npc_storage`) is described in `docs/scripting.md` (Russian).

`db.storage[id] = nil` releases the record immediately. Replacing a record or a nested table detaches its old proxies. Those proxies cannot write through a reused ID or into a restored world. After loading section 9, Lua reads the saved mirror, including absent fields and nested values such as `meet.gtfo`. Use `pairs(db.storage)` or `next(db.storage)` to iterate the map. Raw access bypasses the proxy.

| Function | Arguments | Returns | Notes |
|---|---|---|---|
| `gwe.script.store_acquire(id)` | object id (`u32`) | `true` when a record was created | creates the Rust index record; a repeated call answers `false` |
| `gwe.script.store_release(id)` | id | `true` when a record existed | releases the Rust record and drops `db.storage[id]` |
| `gwe.script.store_has(id)` | id | `boolean` | checks whether the record exists |
| `gwe.script.store_ids()` | — | ascending array of ids | deterministic order (`BTreeMap`) |
| `gwe.script.store_count()` | — | number of records | |
| `gwe.script.store_handle(id)` | id | number or `nil` | `generation << 32 \| id` |
| `gwe.script.store_entity(id)` | id | entity (number) or `nil` | `id -> entity` binding (`net_spawn`) |
| `gwe.script.store_release_entity(entity)` | entity (number) | removed id or `nil` | `net_destroy` / entity removal: releases the record and `db.storage[id]` |
| `gwe.script.store_clear()` | — | number removed | full cleanup (clears `db.storage` too) |
| `gwe.script.field_set(id, key, value)` | id, string key, scalar (`boolean`/number/string) or `nil` | `boolean` | white-list keys only; `nil` clears the field; a table/object answers `false` |
| `gwe.script.field_get(id, key)` | id, key | scalar or `nil` | |
| `gwe.script.field_keys()` | — | array of white-list keys | the same list is returned by `_gw_internal.npc_storage.keys()` |

Mirror white list (`MirrorField`): `db.actor` — `health`, `radiation`, `bleeding`, `power`, `satiety`, `psy_health`; record fields — `active_scheme`, `active_section`, `section_logic`, `gulag_name`, `stype`, `activation_time`, `enemy_id`, `danger_flag`, `heli_enemy_flag`, `death_by_id`, `script_combat_type`, `__update_lane`, `victim_surrender`, `corpse_already_selected`, `wounded_already_selected`, `rx_dont_shoot`, `plugin_note`, `panicked`, `heli_dead`, `state_target`, `state_mgr_skip_until`, `monster_kick`, `monster_enemy_release`, `monster_follow_mode`, `monster_follow_x/y/z`, `monster_follow_lvid/gvid/squad`, `ini_filename`, `show_health`, `need_sleep`, `check_sleep`, `surge_timer`, `hitted_by`, `old_aim_time`, `registred_camp`, `debug_state`; scheme subtables — `meet.{meet_set,gtfo,dtimer,commander_threat,commander_threat_active,contact_distance,use,__last_update}`, `danger.{danger_time,inertion,type,danger_result,script_danger_result,__danger_eval_expire,__script_danger_eval_expire,last_danger_type,last_danger_time,last_danger_object_id,last_eval_time,last_eval_result,last_script_candidate,last_script_danger_type,last_script_danger_time,last_script_danger_object_id,last_script_eval_time,last_script_eval_result}`, `help_wounded.{selected_id,help_wounded_enabled,scan_enabled}`, `gather_items.{selected_id,items_enabled,cstackprevent}`, `corpse_detection.{selected_corpse_id,analse_mode,enabled,cstackprevent}`, `kill_wounded.{selected_id,scan_enabled,vertex_id,timer}`, `turn_on_campfire.selected_id`, `overrides.{min_post_combat_time,max_post_combat_time}`, `smartcover.{cover_name,loophole_name}`, `combat.{enabled,script_combat_type}`, `wounded.{wound_state,wound_fight,wounded_set,not_for_help,enable_talk,__hp_gate,__psy_gate}`, `rx_ff.{__result,__enemy_id}`, `post_combat_wait.{timer,anim_active}`, `abuse.abused_until`, `camper.{radius,locked}`, `patrol.patrol_commander`, `animpoint.{am_i_reached,reach_distance,point_x,point_y,point_z,current_action,point_gen,started}`, `facer.{target_id,check_time,abtime}`, `fight_from_cover.fight_from_point`, `script_danger.{danger_time,danger_inertion,who_id,pos_x,pos_y,pos_z`. Exact kinds and defaults — `MirrorField::kind()` / `MirrorField::default_value()`; the full list and lifecycle — `docs/scripting.md`.

Rust: `LuaApi::script_store()` (the attached store), `LuaApi::script_store_push(id, key, value)` (write the mirror and push it into the Lua record), `LuaApi::script_store_drop(id)`, `LuaApi::script_store_sync()` (reconcile after `db.storage[id] = nil`); `gwe_sim::lua_bridge::LuaBridge::{script_field_set, script_release, script_remove_entity, sync_script_store}`; `gwe_sim::script_store::{ScriptStore, ScriptFields, MirrorField, SharedScriptStore, mirror_keys}` (snapshot — additive section 9 `Script` of the `WorldSim` snapshot).

For the actor record mirror fields `health` and `power`: a write through the proxy (`db.actor.health = v`, `db.actor.power = v`) is an increment (X-Ray `ChangeHealth`/`ChangePower`) applied to the confirmed state via `gwe.actor.change_hp`/`change_stamina`, and a read returns the confirmed fraction, not the cache; `radiation`/`bleeding`/`satiety`/`psy_health` are still mirror-only.

## Script loader and X-Ray compatibility

The `gwe-lua-api` Lua VM opens with a script file system (`gwe_script_lua::ScriptFs` over the `AssetRoot`, `scripts.rs`), so the `Standard` sandbox gets VFS versions of `package` / `require` / `dofile` / `loadfile` / `io`, and `_G` gets the lazy X-Ray index: the first read of a missing global `<name>` loads `gamedata/scripts/<name>.script` (or `.lua`) into a namespace table (`__index = _G`) and runs `<name>_initialize`. The migrated GW tree stores every script as `scripts/<name>/main.lua`; those names are classified by the optional layout manifest `scripts/gwe_layout.txt` (`global <name>` / `namespace <name>`, `#` starts a comment; without the manifest the flat layout stays the default): only a listed name loads from `<name>/main.lua` with X-Ray semantics, every other `main.lua` stays a GWE module (there is no "any `main.lua` is a namespace" fallback). `require("<name>")` of a listed name returns its namespace table (or the table the script returned — that is how the GW data modules load); nested `gw_ui/kit` folder modules stay ordinary modules; manifest problems and unknown lines land in `script_errors()`, and `invalidate_script_cache()` drops the namespace cache, the negative cache and the manifest after the VFS layers changed. Layout, limits, limitations and the smoke test — `docs/scripting.md` (Russian).

| What | Where | Notes |
|---|---|---|
| `package`, `require`, `dofile`, `loadfile` | `gwe-script-lua/src/{loader,loader_lua,fs}.rs` | `Standard`: VFS only (`scripts/<name>/main.lua`, `scripts/<name>.lua`, `scripts/<name>.script`, `scripts/<group>/<name>/main.lua`; `require("scripts.gw_ui.kit")` works too), `package.loaded` / `package.preload` / `package.path`, a clear error on a circular require; `Trusted`: stdlib plus a VFS searcher in `package.loaders`; `Strict`: no loader |
| `io` | `loader_lua.rs` (`IO_PRELUDE`) | `io.open/read/write/lines/close/flush/type`, `file:read("*a"/"*l"/"*L"/"*n"/N)`, `file:write`, `file:lines`, `file:seek`, `file:close`, `io.lines`, `io.input/output`, `io.stdout/stderr/stdin`; reads come from the VFS, writes go to `appdata/...` only (`<game>/appdata`), limits are 4 MiB per file and 16 MiB per VM; `io.popen` and `io.tmpfile` are unavailable |
| `LuaApi::load_script_namespace` / `load_global_script` / `require_script` / `script_errors` / `script_namespace_loaded` / `invalidate_script_cache` | `gwe-lua-api/src/scripts.rs` | X-Ray namespace loading (flat `<name>.script`/`.lua` or `<name>/main.lua` per the `scripts/gwe_layout.txt` manifest), `_g.script` into the globals, `require` (manifest names get X-Ray semantics, nested and ordinary modules stay as before), lazy load and manifest line errors, loader cache reset when the VFS layers change |
| `XrayCompat` (`LuaApiConfig::with_xray_compat`) | `gwe-lua-api/src/xray_compat.rs` | X-Ray shim: `log`/`error_log`/`command_line`/`get_console`, `time_global`/`time_global_async`, `class "name"`, `axr_main` (`RegisterScriptCallback` / `SendScriptCallback` / `UnregisterScriptCallback` registry), `db.actor` proxy, `level.name()`/`get_time_*`, `alife()` / `game.*` / `sound_object` stubs, `_g.script` auto-load |
| `ini_file`, `system_ini()`, `game_ini()`, `openxray_ini()`, `create_ini_file`, `reload_system_ini()`, `reload_faction_editor_config()` | `gwe-lua-api/src/{xray_ini,xray_ini_lua}.rs` | real LTX reads and writes (`gwe-assets`: `LtxEditor`/`LtxDocument`, `#include`, `[section]:base`); `system_ini()` is a per-VM singleton; writes follow `XrayCompat::ini_save_mode` (`LtxSaveMode::GamedataConfigs` by default, `AppData`, `Both`); a missing file is an empty document (new file creation), an existing but unreadable one is a Lua error `cannot read '<path>'` (reads, the first edit and `save_as` are not replaced with an empty document, and a read error never overwrites the target); `invalidate` drops only the parse cache; details — `docs/scripting.md` §6.2 (Russian) |
| `getFS()`, `FS`, `lfs`, `bit_or`/`bit_and`/`bit_xor`/`bit_not` | `gwe-lua-api/src/{xray_vfs,xray_fs_lua}.rs` | VFS facade: `update_path`, `exist`, `physical_path`, `file_copy`, `file_delete`, `file_list_open(_ex)`, `rescan_path`; `lfs` (`dir`/`attributes`/`currentdir`/`mkdir`/`touch`/`remove`/`rmdir`) over the same tree (`gamedata` + the `appdata` overlay); writes only to `appdata/...` and `gamedata/configs` (per mode) |
| `LuaEngine::spawn_vm_with_fs` / `spawn_host_with_fs`, `ScriptFs`, `MemoryFs` | `gwe-script-lua` | a VM with a script file system; `LuaHost::load_script_namespace` / `load_script_global` / `require_script` / `script_errors` / `invalidate_script_cache` |

## `gwe.save` — Lua state save/load hooks

Lua save/load hooks and binary IO layer (plan 44, stage 44C; `crates/gwe-lua-api/src/save/mod.rs`, `save/io.rs`, prelude `SAVE_PRELUDE`). Available in the GWE Lua machine; the Rust handle is `LuaApi::save() -> &LuaSave`. The machine never saves state on its own: the application save loader calls `on_save`/`on_load` (currently only through the Rust API `collect_save_sections` / `invoke_load_hooks`, not wired into `gwe-app` or `gwe-headless` yet; format and status — `docs/saves.md`, sections 6–8). The `gwe.save.version` field is the layer version (`1`).

### `gwe.save` hooks and utilities

| Lua | Meaning |
|---|---|
| `gwe.save.on_save(fn)` | registers `on_save(w)`: `fn` receives a writer; returns `true`; a non-function gives the error `gwe.save.on_save: expected a function, got <type>` |
| `gwe.save.on_load(fn)` | registers `on_load(r)`: `fn` receives a reader; returns `true`; a bad argument gives `gwe.save.on_load: expected a function, got <type>` |
| `gwe.save.slot()` | current slot name (string) or `nil` when the host has not set a slot (`LuaSave::set_slot`) |
| `gwe.save.is_loading()` | `true` while `on_load` hooks are running |
| `gwe.save.write(name, fn)` | inside `on_save`: writes a named raw block, `fn(w)` receives a writer; returns `true` |
| `gwe.save.read(name)` | inside `on_load`: binary string of the block with that name (hook or raw) or `nil` |

- Hooks are kept per VM in registration order and belong to the module active at registration time (including hooks registered from `mod.on_load`); hooks outside a module (for example from `eval`) belong to `global`.
- The hook name is the Lua block name in the `Lua` section: `mod_a`, `mod_a#2`, `mod_a#3`, ... for a module, `global`, `global#2`, ... outside one. The k-th `on_load` hook of a module gets a reader over the k-th saved block of the same name.
- A module must keep the same number of `on_save` and `on_load` hooks. An `on_load` hook with no saved block is not called and is reported in `LoadReport::missing_blocks`; a saved block no `on_load` hook claims is ignored, reported in `LoadReport::orphan_blocks` and logged as `WARN` (target `gwe_lua`).
- Hooks are isolated: every hook runs under `pcall`; a failure is logged as `WARN` (target `gwe_lua`) and collected in `SaveCollection::failures` / `LoadReport::failures`, the other hooks still run. A failed `on_save` hook stores nothing: its bytes and the raw blocks it wrote through `gwe.save.write` are dropped. A failed `on_load` hook leaves the module state as it was.
- When a successful `on_load` hook leaves bytes unread, a `WARN` is logged and the remainder is reported in `LoadReport::unconsumed { hook, remaining }` (not an error — an unread tail is allowed).
- Lifecycle: `LuaApi::unload_module` drops the module's hooks (`LuaSave::drop_module`); a hot reload (`LuaApi::reload_module_vfs`) is bracketed with `begin_module_reload` / `finish_module_reload`: on success the old version's hooks are replaced by the new ones (same block name, no duplicates), on a failed reload the new version's hooks are rolled back and the old hooks stay.
- `gwe.save.write(name, fn)`: `name` is a non-empty string unique among raw blocks (duplicate — ``gwe.save.write: duplicate raw block name `<name>` ``); `fn` is a function; an invalid block name — `gwe.save.write: <error>`; a block over the limit — ``gwe.save.write: block `<name>` is <N> bytes (limit <M>)``. Outside a save collection — the error `gwe.save.write: no save is in progress (call it from an on_save hook)`. An error inside `fn` fails the whole `on_save` hook.
- `gwe.save.read(name)`: `name` is a string (otherwise `gwe.save.read: name must be a string`); it looks the block up among the hook blocks and the raw blocks of the section (blocks of any module are visible); outside `invoke_load_hooks` or when the block is absent it returns `nil`. The returned string is binary (bytes mapped latin-1 across the Lua↔Rust boundary).

### Writer (`w`, in `on_save` / `gwe.save.write`)

`w:u8(v) w:i8(v) w:u16(v) w:i16(v) w:u32(v) w:i32(v) w:u64(v) w:i64(v) w:f32(v) w:f64(v) w:bool(v) w:string(s) w:bytes(b) w:vec2(x, y) w:vec3(x, y, z) w:table(t[, opts]) w:len() w:raw()`.

- Every `w:<method>(v)` writes little-endian and returns `nil`; `w:len()` returns the number of bytes written, `w:raw()` — a binary copy of the buffer.
- Integers are range checked: `u8` 0..255, `i8` -128..127, `u16` 0..65535, `i16` -32768..32767, `u32` 0..4294967295, `i32` -2147483648..2147483647; a violation raises a Lua error with the method name: `gwe.save: writer:u8: value 300 out of range 0..255`; a fractional number — `expected an integer, got 1.5`; a missing argument — `gwe.save: writer:<method>: missing argument`.
- `w:u64(v)` / `w:i64(v)` accept an integer number or a decimal string (`"18446744073709551615"`, `"-9223372036854775808"`): LuaJIT numbers are doubles, pass exact 64-bit values as strings; a negative number for `u64` and garbage in the string (`` `nope` is not a decimal u64``) are errors.
- `w:f32(v)` / `w:f64(v)` write raw IEEE-754 bits (NaN payload, `±inf`, `-0.0` are preserved) and accept a number (an integer too).
- `w:bool(v)` requires a `boolean` (`1`/`0` gives `expected a boolean, got number`).
- `w:string(s)` writes `u32` length + UTF-8; invalid UTF-8 is a conversion error (use `w:bytes` for arbitrary bytes).
- `w:bytes(b)` writes `u32` length + raw bytes: `\0` and any byte are allowed; across the Lua↔Rust boundary the string is latin-1 mapped (byte `b` ↔ code point `U+0000..U+00FF`).
- `w:vec2(x, y)` / `w:vec3(x, y, z)` write 2/3 `f64` values (all arguments are required).
- `w:table(t[, opts])` — pure data in the binary `gwe_save::value` format (see "Tables: `w:table` and `r:table`").
- Limits: the block size (`Limits::max_block_bytes`) is checked on every write — exceeding it gives the error `gwe.save: writer:<method>: block size limit <N> bytes exceeded (needs <M> bytes)`, the failed write is rolled back and the writer stays usable; the string limit (`max_string_bytes`) — the error `string is <N> bytes (limit <M>)`.

### Reader (`r`, in `on_load`)

`r:u8() r:i8() r:u16() r:i16() r:u32() r:i32() r:u64() r:i64() r:u64str() r:i64str() r:f32() r:f64() r:bool() r:string() r:bytes() r:vec2() r:vec3() r:table() r:remaining() r:eof()`.

- Every read is little-endian and bounds checked: reading past the end is the Lua error `gwe.save: reader:<method>: truncated save data while reading ...`, never a panic.
- `r:u64()` / `r:i64()` return a Lua number (double, exact up to 2^53); `r:u64str()` / `r:i64str()` return the exact decimal string (including for `u64::MAX` and `i64::MIN`).
- `r:string()` requires valid UTF-8 (otherwise a conversion error), `r:bytes()` returns arbitrary bytes (including `\0`, latin-1 across the boundary), `r:bool()` rejects bytes other than 0/1 (`boolean byte <N>`).
- `r:vec2()` / `r:vec3()` return multiple values: `x, y` / `x, y, z`.
- `r:table()` — a table in the `gwe_save::value` format; `r:remaining()` — bytes of the block not read yet, `r:eof()` — `true` when the block is fully consumed.

### Tables: `w:table` and `r:table`

- Only pure data is serialized: `boolean`, numbers, strings and tables; table keys may only be numbers, strings or `boolean`. `nil` is not stored in a Lua table (an absent key), there is no separate tag.
- Functions, userdata and threads are rejected with the error `gwe.save: cannot serialize <type> at <path>` (paths like `$.cb`, `$.nested.x`); a table used as a key — `cannot serialize table key of type table at <path>`; a key of another unsupported type — `cannot serialize table key of type <type> at <path>`; a non-table passed to `w:table` — `expected a table, got <type>`; `opts` neither a table nor `nil` — `options must be a table or nil, got <type>`.
- Metatables are not serialized: only the table's own keys are read (`next`/`rawget`), metamethods are not invoked, and the metatable itself never reaches the data.
- Key order is deterministic: numbers ascending first, then strings bytewise, then `boolean` (`false`, `true`). The bytes match the Rust encoder `gwe_save::value::TableGraph::encode` (checked by the test `save_lua.rs::table_codec_matches_rust_value_format_and_roundtrips`).
- int/float discriminant: an integral number in the `i64` range (including `-0.0` as a key) is written with the `INT` tag, every other number (fractions, `±inf`, outside `i64`, the value `-0.0`) — as `FLOAT` raw bits; keys are normalized the same way.
- Shared references and cycles: tables are numbered in first-visit order (`0, 1, 2, ...`); a table met again (a shared reference or a cycle) is written with the `REF` tag carrying its number and decodes to the same table. Cycles are allowed by default (`Limits::allow_cycles = true`); `w:table(t, { cycles = false })` rejects cycles (error `gwe.save: cannot serialize table: cycle detected at <path>`), while shared acyclic references still work through `REF`.
- Limits (`gwe_save::Limits::default`, set by the host via `LuaSave::set_limits`): table depth 64 (the root is depth 0), 1 000 000 entries in total per value, 100 000 tables, string 1 MiB, block/value 16 MiB. Writer errors: `gwe.save: table nesting depth limit 64 exceeded at <path>`, `gwe.save: table entry limit 1000000 exceeded at <path>`, `gwe.save: table count limit 100000 exceeded at <path>`; the reader applies the same checks — `gwe.save: reader:table: nesting depth limit ... exceeded`, `... entry limit ... exceeded`, `... table count limit ... exceeded`.
- Strict decoder: bad tag — `unknown value tag 0x..`, bad key tag — `tag 0x.. is not a valid table key`, a reference to a missing table — `dangling table reference <N>`, a non-table root — `expected a table value, got <type>`.

### Block format and container

- Hook k writes a `Lua`-section block named after the hook (block wrapper — `BLOCK_FORMAT_VERSION = 1`); `gwe.save.write(name, fn)` puts a block into the raw block list. The `Lua` section (`LUA_SECTION_VERSION = 1`) keeps two lists: `hooks` (one block per completed `on_save` hook, in hook order) and `raw`; up to 1024 blocks in each list, names unique within a list, a block ≤ 16 MiB (`max_block_bytes`), the whole section ≤ 64 MiB (`max_section_bytes`).
- The module writes its own data version as the first field inside the block (for example `w:u32(2)` in `on_save` and `r:u32()` in `on_load`); the core does no migrations.
- The blocks live in the `GWESAVE\0` v1 container (named sections, metadata, CRC32) — the container, slots and format are described in `docs/saves.md` (sections 6–7) and are not reachable from Lua.

### Example: module state

```lua
local mod = { quest = "q1", pos = { x = 1, y = 2 } }

gwe.save.on_save(function(w)
    w:u32(1) -- module data version
    w:table({ quest = mod.quest, pos = mod.pos })
    gwe.save.write("extra", function(w2)
        w2:string(mod.quest)
    end)
end)

gwe.save.on_load(function(r)
    local version = r:u32()
    local t = r:table()
    mod.quest, mod.pos = t.quest, t.pos
    local raw = gwe.save.read("extra") -- binary string or nil
end)

return mod
```

### `gwe.save` limitations

- Stage 44C: the layer works in the VM, but the engine never invokes the hooks on its own. `gwe-app` and `gwe-headless` have no `save`/`load` commands, `--save/--load` flags, slot menu, auto-save or F5/F9; calling `collect_save_sections` / `invoke_load_hooks` on save/load is the next integration step (stages 44A/44D/44E, `docs/saves.md` §7.4). Therefore `gwe.save.slot()` returns `nil` until the host calls `LuaSave::set_slot`.
- Everything needed for integration is the Rust API `LuaApi::save()`: `collect_save_sections()`, `SaveCollection::to_section(&limits)`, `invoke_load_hooks(&LuaSection)`, `set_slot`, `limits`/`set_limits`, `hook_counts`, `drop_module`, `begin_module_reload`/`finish_module_reload`.
- There is no automatic serialization of module globals or tables: only what the hooks wrote (and `gwe.save.write`) is saved.
- `gwe.save.write` only works inside `on_save` during a collection; `gwe.save.read` only during `invoke_load_hooks`, and by name it sees the blocks of all hooks plus the raw blocks of the section.
- Limits are set by the host (`Limits`) and cannot be changed from Lua. `w:table`/`r:table` is not a hot path: elements cross the Lua↔Rust boundary one by one (2000 records ≈ 160 KB — tens of ms, `docs/saves.md` §8).
- Hook errors never abort a save or load: they go to the log (`WARN`, target `gwe_lua`) and to the reports (`SaveCollection::failures`, `LoadReport::failures`, `missing_blocks`, `unconsumed`, `orphan_blocks`).

## Core: the `gwe` table, globals and userdata

The base part of the Lua API (`crates/gwe-lua-api/src/api.rs`, prelude `PRELUDE`; globals and userdata — `crates/gwe-script-lua/src/{init,types,vm}.rs`). `gwe` is a plain Lua table: the engine registers the natives when the VM opens, the remaining fields are added by the module preludes.

| Function / field | Arguments | Returns | Notes |
|---|---|---|---|
| `gwe.version` | — | `"v0"` | Lua API version; a string field, not a function |
| `gwe.log(...)` | any values | `nil` | writes a line to the engine log (target `gwe_lua`, info level); arguments are joined with a space; a table prints as `<table>`, `nil` as `nil`, userdata through its own `tostring` (for example `Vector(1, 2, 3)`) |
| `gwe.time()` | — | number | seconds since the Lua API was opened (host monotonic clock) |
| `gwe.tick()` | — | integer | the tick number the host set before draining: in headless this is the current simulation tick; the application (`--ui-lua`) never calls `set_tick`, so the value stays `0` there |
| `gwe.command(name, ...)` | command name, its arguments | `true` or `false` | queues a command for the host; `false` — the queue is full (65 536 commands by default) and the command was dropped. Command kinds are listed below |
| `gwe.loc(id[, fallback])` | localization string id, fallback value of any type | string or `fallback` | looks the id up in the X-Ray string table (`gamedata/configs/text/<lang>/*.xml`); an unknown id gives `fallback`, and without it the id itself (the X-Ray `translate` rule); a miss is logged once per id (at most 4096 different ids per session). A non-string id raises a Lua error `gwe.loc: expected a string id` |
| `gwe.loc_lang()` | — | string | language of the loaded string table: `rus` by default (`--ui-lang eng` in the application, `LuaApiConfig::lang` in Rust) |
| `gwe.loc_has(id)` | id | `bool` | whether the string table has an entry; a non-string argument gives `false` without an error |
| `gwe.entity(id)` | numeric id (`0..4294967295`) | `Entity` | snapshot of an entity from the host world view (`id`, `name`, `position`); an unknown id gives an `Entity` with an empty name and a zero position. A non-numeric, negative or fractional id raises a Lua error `gwe.entity: expected a numeric entity id`; an id above `4294967295` gives `Entity id must be an integer in 0..=4294967295` |
| `gwe.entity_pos(id)` | numeric id | `Vector` or `nil` | last known position of the entity; `nil` — the entity is not in the snapshot |
| `gwe.vector(x, y, z)` | three numbers (any may be omitted — it becomes `0`) | `Vector` | short form of `Vector.new(x, y, z)` |
| `gwe.on(event, fn)` | event name, function | `nil` | same as the global `on`: subscribe to adapter events (below) |
| `gwe.off(event[, fn])` | event name, function or `nil` | `nil` | same as the global `off` |
| `gwe._entity_info(id)` | numeric id | `{name, x, y, z}` or `nil` | internal: used by `gwe.entity` and `gwe.entity_pos`, not needed directly |

### `gwe.command` — commands to the world

Lua never writes the simulation directly: a command is queued and the host applies it on its own tick (`LuaApi::take_commands` / `LuaApi::tick`). In the UI host (`--ui-lua`) only `log` is applied, the other commands are dropped with a warning in the log (`gwe.command ignored by the UI host (no gameplay sim attached): ...`).

| Call | Arguments | What it does |
|---|---|---|
| `gwe.command("move_to", entity, x, y, z[, speed])` | entity, three coordinates, speed in m/s | walk to the point |
| `gwe.command("move_to", entity, vector[, speed])` | entity, `Vector` or a `{x, y, z}` table, speed | the same |
| `gwe.command("set_goal", entity, goal)` | entity, non-empty string | set the agent goal (a goal name from the mod/GOAP domain) |
| `gwe.command("log", message)` | string | a line in the host log (headless prints at most 2 lines per tick and 20 per run) |
| `gwe.command("set_timer", name, delay[, repeat])` | non-empty name, delay in seconds (`>= 0`), `repeat` — `bool` (`false` by default) | host timer; firing arrives as the `timer` event (see "Adapter events") |

`entity` is a numeric id or an `Entity` (its `id` field is used); `vector` is a `Vector` or a `{x, y, z}` table. Return value: `true` — the command was queued, `false` — the queue is full (the command is dropped).

Argument errors are Lua errors (catchable with `pcall`), not `false`:

```
gwe.command: expected a command name string
gwe.command: unknown command `bogus` (expected move_to, set_goal, log, set_timer)
gwe.command: expected an entity (Entity userdata or numeric id), got nil
gwe.command: expected a number for `move_to: y`
gwe.command: `move_to: speed` must be a finite number
move_to expects (entity, x, y, z [, speed]) or (entity, vector [, speed])
gwe.command: expected a string for `log: message`
set_goal: goal must not be empty
set_timer: name must not be empty
set_timer: delay must be >= 0 (seconds)
set_timer: repeat must be a boolean, got string
gwe.command: expected a Vector {x, y, z}
```

### `Vector` and `Entity` — userdata objects

`Vector` and `Entity` are adapter userdata types (`gwe-script-lua`), not tables: their fields and methods are fixed, new fields cannot be added.

`Vector` is a three-dimensional vector. Creation: `gwe.vector(x, y, z)`, the global `vector(...)` or `Vector.new(...)`:

| Call | Result |
|---|---|
| `Vector.new()` / `vector()` | zero vector |
| `Vector.new(v)` / `vector(v)` | a copy of a `Vector` or of a `{x, y, z}` table; otherwise the error `expected a Vector or a table {x, y, z}, got <type>` |
| `Vector.new(x, y, z)` / `vector(x, y, z)` | a vector from the components (numbers); any other argument count gives `Vector.new expects (), (vector) or (x, y, z), got <N> arguments` |

| `Vector` member | What it is |
|---|---|
| `x`, `y`, `z` | components, readable and writable (numbers) |
| `v:length()` | length |
| `v:squared_length()` | squared length |
| `v:normalize()` | unit vector (a zero vector stays zero) |
| `v:scale(k)` | multiply by a number |
| `v:dot(other)` | dot product |
| `v:cross(other)` | cross product |
| `v:distance(other)` | distance to a point |
| `v + w`, `v - w`, `v * k`, `-v`, `v == w` | operators; `tostring(v)` gives `Vector(1, 2, 3)` |

`Entity` is an entity snapshot (`gwe.entity(id)`) or a standalone entity (`Entity.new`):

| Call | Result |
|---|---|
| `Entity.new(id, name)` | zero position; `id` is an integer `0..4294967295`, `name` a string |
| `Entity.new(id, name, position)` | `position` is a `Vector` or a `{x, y, z}` table |
| `Entity.new(id, name, x, y, z)` | position from three numbers; any other argument count gives `Entity.new expects (id, name [, position or x, y, z])` (and `Entity.new expects 2, 3 or 5 arguments, got <N>`) |

| `Entity` member | What it is |
|---|---|
| `id` | numeric id (read-only) |
| `name` | name, readable and writable |
| `position` | `Vector`, readable and writable |
| `e:get_id()`, `e:get_name()`, `e:set_name(name)` | the same through methods |
| `e:get_position()`, `e:set_position(v)` | position through methods |
| `e:translate(dx, dy, dz)` | shift the position by a vector, return the new position (`Vector`) |
| `e:distance_to(other)` | distance to another `Entity` (by positions) |
| `tostring(e)` | `Entity#7 (stalker @ Vector(1, 2, 3))` |

An `Entity` from `gwe.entity(id)` is a **copy** of the world snapshot and is not bound to the simulation: `e.name = "x"` and `e:translate(...)` change the Lua object only. To make the engine act, issue a `gwe.command`.

### Adapter events (`gwe.on`, `on`, `gwe.off`, `off`)

Lua has two independent subscription mechanisms: `gwe.on` / the global `on` for adapter events (`gwe-script-lua`, one table with fixed fields), and `gwe.events.on` for the engine's named events with an arbitrary payload table (see "`gwe.events` — events"). `gwe.on` and `on` are the same function, and so are `gwe.off` and `off`.

| Function | Arguments | Returns | Notes |
|---|---|---|---|
| `on(name, fn)` / `gwe.on(name, fn)` | event name (non-empty string), function | `nil` | subscribes; `fn(ev)` runs for every event. An empty name raises the Lua error `on(): event name must not be empty` |
| `off(name[, fn])` / `gwe.off(name[, fn])` | name, function or `nil` | `nil` | without `fn` it drops the calling module's subscriptions to this event, with `fn` it drops one subscription to that function. Errors: `off(name[, fn]): name must be a string`, `off(name[, fn]): fn must be a function, got <type>` |

A handler receives one table: `name` — the event name as a string, `subject` — entity id (agent index, `0` when there is none), `int` — integer field (tick number), `number` — float field (damage), `text` — string field (goal name, timer name). Unused fields are `0`, `0.0`, `""`.

| Event | When it arrives | Fields |
|---|---|---|
| `sim_tick` | every N-th tick (`--lua-tick-interval` in headless, 60 by default; in the UI pass with `--sim`) | `int` — tick number |
| `goal_reached` | an agent reached its goal (simulation) | `subject` — entity id, `text` — goal name; the position goes into the world snapshot |
| `entity_moved` | an entity moved | `subject` — id; the new position is in the world snapshot |
| `damage` | an agent took damage (`--combat`) | `subject` — the victim, `number` — damage |
| `timer` | a timer armed by `gwe.command("set_timer", ...)` fired (headless host) | `int` — firing tick, `text` — timer name |

Limitations:

- A handler error does not abort the dispatch: it is isolated, counted in the drain statistics (`DrainStats::failed`) and kept as the VM's last error; the remaining handlers and the following events continue.
- A subscription belongs to the module whose code (chunk, `on_load`, `on_unload`) runs at subscription time; unloading or reloading the module drops its subscriptions and leaves other modules' alone.
- `--lua-events` excludes `death` and `scheme_switched`. See simulation events above.
- Positions are not part of the payload (the table has 5 fields only): read the fresh position with `gwe.entity_pos(ev.subject)`. The world snapshot is updated from `entity_moved` and `goal_reached` automatically unless the host disables `sync_world_view_from_events`.

### Example: adapter events, commands and entities

```lua
local mod = { ticks = 0 }

function mod.on_load()
  -- Adapter events: ev = { name, subject, int, number, text }
  gwe.on("sim_tick", function(ev)
    mod.ticks = mod.ticks + 1
    if mod.ticks == 1 then
      gwe.command("log", "core_demo: first sim_tick " .. tostring(ev.int))
      gwe.command("set_timer", "core_demo_beat", 5.0, true)   -- fires as the timer event
    end
    local pos = gwe.entity_pos(0)
    if pos then
      -- Vector math in Lua: offset by (3, 0, 3) and speed 3.5 m/s
      local target = gwe.vector(pos.x + 3, pos.y, pos.z + 3)
      gwe.command("move_to", 0, target, 3.5)
    end
  end)

  gwe.on("timer", function(ev)
    gwe.log("timer", ev.text, "tick", ev.int, "t=", string.format("%.2f", gwe.time()))
  end)

  gwe.on("damage", function(ev)
    gwe.log(string.format("damage: entity %d -%0.1f", ev.subject, ev.number))
  end)

  -- Entity snapshot and localization
  local ent = gwe.entity(0)
  gwe.log("entity", ent.id, ent.name, "pos_len=" .. ent:get_position():length(),
    "api=" .. gwe.version, "tick=" .. gwe.tick())
  gwe.log("loc:", gwe.loc("st_bread", "Bread"), "lang=" .. gwe.loc_lang(),
    "has=" .. tostring(gwe.loc_has("st_bread")))
end

function mod.on_unload()
  -- the engine would drop these on module unload anyway; explicit so we do not depend on it
  gwe.off("sim_tick")
  gwe.off("timer")
  gwe.off("damage")
end

return mod
```

Headless run: `gwe-headless --root <game folder> --level factory --lua core_demo --lua-events 200 --ticks 600 --agents 20`.

## `gwe.ui` — declarative screens

`gwe.ui.*` is the GWE UI binding (UI-4): a screen is a named **retained** tree built declaratively from Lua; layout and drawing are done by Rust (`gwe-ui`), and Lua never runs in the frame path. The tree is rebuilt only when the screen script runs (module load, hot reload, an explicit `gwe.ui.screen(name, build)` call); between rebuilds Lua changes the live tree through point setters (`gwe.ui.set_text(screen, id, ...)`). Source: `crates/gwe-lua-api/src/ui/{prelude,natives,props,mod}.rs`; demo — `samples/mods/ui_demo/main.lua`.

### Building a screen

| Function | Arguments | Returns | Notes |
|---|---|---|---|
| `gwe.ui.screen(name, build)` | screen name (non-empty string), build function `build(v)` | screen handle | builds the screen at once; if `build` fails the build is rolled back and the error is raised in Lua |
| `gwe.ui.screen(name, options)` | name, table `{layer = ...}` | screen handle | the `layer` field is just written into `handle.layer`; screen layers are not wired up yet |
| `gwe.ui.screen(name)` | name | screen handle | an empty handle, the screen is built later by `screen:build(fn)` |
| `screen:build(fn)` | build function | the same handle | rebuilds the whole screen; a non-function gives the error `gwe.ui: screen:build expects a function` |
| `screen:view([props, ]fn)` | props and/or function | the same handle | `screen:build(function(v) v:view(props, fn) end)` |
| `screen.name` | — | string | the screen name stored in the handle |
| `screen:unload()` | — | `bool` | same as `gwe.ui.unload(name)` |
| `gwe.ui.unload(name)` | screen name | `bool` | removes the screen and its callbacks; `true` — the screen existed; a non-string name gives the error `gwe.ui.unload: name must be a string` |
| `gwe.ui.advance(dt)` | seconds (number) | `bool` | advances the animations of every screen; `true` — something changed. In the application the host does this once per frame, from Lua it is available for tests |

Building is transactional: the call opens a transaction (`_screen_begin`), an error in the build function aborts it (`_screen_abort`) and is re-raised in Lua, a successful build is committed (`_screen_commit`). A second build on top of an open one gives the error `gwe.ui.screen: a screen build is already in progress`. There is no need to compare or serialize the handle — it only lives inside Lua.

### Nodes: the `v` builder

The build function receives the builder `v` (the tree root). Its node methods return the numeric node id; children are built only through the function argument of `view`, `scroll` and `modal`. Functions in props are intercepted by the prelude and never cross into the native layer.

| Method | What it builds | Notes |
|---|---|---|
| `v:view([props, ]fn)` | a container (flex/grid) | `fn(child)` receives the child builder |
| `v:text(a, b)` | text | a string `a` is the `text`, `b` is the props table; otherwise `a` is the props table (`text` and/or `runs`) |
| `v:button(a, b)` | button | a string `a` is the label (`text`) |
| `v:image(a, b)` | image | a string `a` is the `texture`; without `texture` the error ``gwe.ui.image: `texture` string prop is required`` |
| `v:spacer(props)` | spacer | — |
| `v:scroll([props, ]fn)` | scrollable area | `fn(child)` is the content |
| `v:modal([props, ]fn)` | modal overlay | `fn(child)` is the content |
| `v:virtual_list(props)` | virtualised list | only the visible rows are laid out and drawn |
| `v:slider(props)` | slider | — |
| `v:checkbox(props)` | checkbox | — |
| `v:tabs(props)` | tabs | — |
| `v:tooltip(props)` | tooltip | the `visible` prop drives the tooltip itself, the node itself stays visible |
| `v:edit_box(a, b)` | text box (`edit_box`) | a string `a` is the initial `text`, `b` is the props table; without a string `a` it is the props table (`text` and the rest) |
| `v:combo_box(props)` | drop-down list (`combo_box`) | — |
| `v:progress_bar(props)` | progress bar (`progress_bar`) | — |

Props are one table; a non-table gives the Lua error `gwe.ui: props must be a table, got <type>`. Colours: the string `"#rgb"`, `"#rrggbb"`, `"#rrggbbaa"` or a table `{r, g, b[, a]}` (components `0..1`), including the positional array `{r, g, b [, a]}`. Dimensions: a number (`dp`) or the string `"50%"`, `"100vw"`, `"50vh"`, `"12dp"`, `"auto"`.

Common node props (the same for every node type):

| Prop | What it is |
|---|---|
| `id` / `name` | stable node name (string); setters, getters and callbacks work by it. `name` wins |
| `width`, `height`, `min_width`, `max_width`, `min_height`, `max_height` | sizes (a number or a size string) |
| `direction` | `"row"` or `"column"` (alias `col`); `row = true` is the same as `direction = "row"` |
| `wrap`, `gap`, `grow`, `shrink`, `aspect_ratio` | line wrapping, gap, grow/shrink, aspect ratio |
| `align` / `align_items` | `start`, `center`, `end`, `stretch` |
| `justify` / `justify_content` | `start`, `center`, `end`, `space_between` |
| `display` | `flex` or `grid` |
| `grid_columns` / `columns`, `grid_rows` / `rows` | arrays of grid column and row sizes |
| `background` | background colour |
| `border`, `border_color` | `border` is a width, a colour or `{width, color}`; a width without a colour is an error |
| `radius` / `border_radius`, `padding` | corner radius; `padding` is a number or `{all}` / `{x, y}` / `{left, top, right, bottom}` |
| `font`, `font_family`, `font_size`, `font_weight` / `weight` | the font and its parameters |
| `color` / `text_color`, `text_align`, `text_wrap`, `ellipsis`, `max_lines` | text colour (`left`/`center`/`right`), wrapping (`wrap`/`nowrap`), ellipsis, line limit |
| `anchor`, `anchor_offset`, `offset_x`, `offset_y` | anchor: a name (`top_left`, `top_right`, `bottom_left`, `bottom_right`, `center`, `top`, `bottom`, `left`, `right`) or a `{h, v, x, y}` table, plus an offset |
| `when`, `when_style` | responsive variant and style: `when` is a table with one of `min_width`, `max_width`, `min_height`, `max_height`; `when_style` is a style table |
| `clip_children`, `visible`, `pointer_events`, `focusable` | child clipping, visibility, mouse input, focus |
| `texture_size`, `nine_slice`, `tint` | texture size (`w` or `width`, `h` or `height`); nine-slice is a number or a table with `left`, `top`, `right`, `bottom` (short `l`, `t`, `r`, `b`); `tint` is a tint colour |
| `states` | state table: keys `normal`, `hover`, `pressed`, `focus`, `disabled`, values are style tables (the same style keys: `background`, `border`, `padding`, `font_size`, `color`, etc.) |

Props of specific nodes:

| Node | Props |
|---|---|
| `text` | `text` (string), `runs` — an array of fragments: a string or a table with `text` (or `label`), `color` (or `text_color`), `size_scale` (or `scale`), `weight` (or `font_weight`); the node `text` is the concatenation of the fragment texts. `size_scale` must be above zero (clamped to `0.05..16`) |
| `image` | `texture` (required) |
| `button` | `text` or `label` (the caption) |
| `scroll` | `offset` (0), `offset_x` (0), `scrollbar` (`true`), `horizontal` (`false`) |
| `virtual_list` | `items` (string array), `row_height` (20), `offset`, `selected` (non-negative row index), `overscan`, `font_size` |
| `slider` | `min` (0), `max` (1), `value` (`min`), `step` (0) |
| `checkbox` | `label` or `text`, `checked` (`false`) |
| `tabs` | `tabs` (string array), `active` (0), `tab_height` |
| `modal` | `open` (`false`), `backdrop` (colour), `animated` (`bool`), `close_on_backdrop` (`bool`) |
| `tooltip` | `text` or `lines` (string array joined with `\n`), `visible` (`bool`), `delay` (number) |
| `edit_box` | `text` (string, `""`), `placeholder` (string, `""`), `max_chars` (non-negative integer, `0` — no limit), `allowed` (string of accepted characters; empty — any printable), `blink_period` (caret blink seconds, `1.0`; `0` — steady caret) |
| `combo_box` | `items` (string array), `selected` (0-based item index; `nil` or out of range — no selection), `row_height` (28), `max_visible_rows` (`8`; `0` — show every item), `font_size` (14) |
| `progress_bar` | `min` (0), `max` (1), `value` (`min`; clamped into `min..=max`), `thickness` (8), `label` (string, `""`), `fill` (colour; without it — the theme `primary`) |

### Callbacks

A callback is a function prop on a node that has an `id`/`name`:

| Prop | Signature | When |
|---|---|---|
| `on_click` | `fn(screen, id)` | a button was clicked |
| `on_change` | `fn(screen, id, value)` | the slider value or the `edit_box` text changed (`value` is the new string) |
| `on_checked` | `fn(screen, id, checked)` | the checkbox was toggled; when there is no `on_checked` of its own, `on_change` is called |
| `on_tab` | `fn(screen, id, index)` | the tab changed |
| `on_select` | `fn(screen, id, row)` | a list row or a `combo_box` item was selected (`row` is a 0-based index) |
| `on_dismiss` | `fn(screen, id)` | the modal was dismissed (Escape or a backdrop click) |
| `on_submit` | `fn(screen, id, text)` | `Enter` in a focused `edit_box` |
| `on_cancel` | `fn(screen, id)` | `Escape` in a focused `edit_box` (`value` is `nil`, like `on_click`) |
| `on_open` | `fn(screen, id, open)` | the `combo_box` popup opened (`true`) or closed (`false`) |

`screen` is the screen name as a string, `id` is the node name. A callback prop without an `id`/`name` raises the Lua error ``gwe.ui: callback `<key>` requires a node `id` or `name` ``; a function in an unknown prop raises ``gwe.ui: unknown callback prop `<key>` ``.

- Manual registration: `gwe.ui.on(screen, id, kind, fn)` → `true`; `kind` is `"click"`, `"change"`, `"checked"`, `"tab"`, `"select"`, `"dismiss"` (the `on_` prefix is accepted). Errors: `gwe.ui.on: expected (screen, node_id, kind, fn)`, ``gwe.ui.on: unknown callback kind `<kind>` ``.
- On the handle: `screen:on(kind, id, fn)` and the shorthands `screen:on_click(id, fn)`, `screen:on_change(id, fn)`, `screen:on_checked(id, fn)`, `screen:on_tab(id, fn)`, `screen:on_select(id, fn)`, `screen:on_dismiss(id, fn)`.
- The host invokes callbacks when the screen tree emits an action (`LuaUi::send_event`) — that is, from the application input handling, not from Lua. A callback error is caught by the host, logged as ``gwe.ui callback `on_click` failed: ...`` and counted in the statistics; the remaining actions continue.
- One node holds one callback per kind: registering again replaces the function.
- Form-field callbacks: `on_change(screen, id, text)`, `on_submit(screen, id, text)` and `on_cancel(screen, id)` on an `edit_box`; `on_select(screen, id, index)` and `on_open(screen, id, open)` on a `combo_box`; a `progress_bar` emits no events. `on_change`/`on_select` are listed above and behave the same on form fields.
- Callback kinds of `gwe.ui.on(screen, id, kind, fn)` and `screen:on(kind, id, fn)` are extended with `submit`, `cancel`, `open`; the shorthands are `screen:on_submit(id, fn)`, `screen:on_cancel(id, fn)`, `screen:on_open(id, fn)`.

### Live tree setters and getters

`screen` is the screen name, `id` is the node name. Setters return `true` when the value changed (a missing screen or node gives `false` without an error); getters return the value or `nil`.

| Function | Arguments | Returns |
|---|---|---|
| `gwe.ui.set_text(screen, id, text)` | string | `bool` |
| `gwe.ui.set_runs(screen, id, runs)` | fragment array (like the `runs` prop) | `bool` |
| `gwe.ui.set_value(screen, id, value)` | number (slider) | `bool` |
| `gwe.ui.set_checked(screen, id, checked)` | `bool` (checkbox) | `bool` |
| `gwe.ui.set_enabled(screen, id, enabled)` | `bool` | `bool` |
| `gwe.ui.set_visible(screen, id, visible)` | `bool` | `bool` |
| `gwe.ui.set_list_items(screen, id, items)` | string array (`virtual_list`) | `bool` |
| `gwe.ui.set_list_len(screen, id, len)` | non-negative integer (number of list rows) | `bool` |
| `gwe.ui.set_offset(screen, id, offset)` | number (scroll) | `bool` |
| `gwe.ui.set_offset_x(screen, id, offset)` | number (horizontal scroll) | `bool` |
| `gwe.ui.set_tabs_active(screen, id, active)` | non-negative integer (`tabs`) | `bool` |
| `gwe.ui.set_modal_open(screen, id, open)` | `bool` (`modal`) | `bool` |
| `gwe.ui.set_tooltip_visible(screen, id, visible)` | `bool` (`tooltip`) | `bool` |
| `gwe.ui.set_edit_text(screen, id, text)` | string (`edit_box`; truncated to `max_chars`, the caret is clamped into the text) | `bool` |
| `gwe.ui.edit_insert(screen, id, text)` | string (`edit_box`; inserted at the caret, characters filtered by `allowed` and `max_chars`) | `bool` |
| `gwe.ui.set_edit_cursor(screen, id, cursor)` | non-negative integer — byte offset into the text (`edit_box`) | `bool` |
| `gwe.ui.set_combo_items(screen, id, items)` | string array (`combo_box`) | `bool` |
| `gwe.ui.set_combo_selected(screen, id, index)` | 0-based integer or `nil` to clear the selection (`combo_box`) | `bool` |
| `gwe.ui.set_combo_open(screen, id, open)` | `bool` (`combo_box`) | `bool` |
| `gwe.ui.set_progress(screen, id, value)` | number (`progress_bar`; clamped into `min..=max`) | `bool` |
| `gwe.ui.get_text(screen, id)` | — | string or `nil` |
| `gwe.ui.get_value(screen, id)` | — | number or `nil` |
| `gwe.ui.get_checked(screen, id)` | — | `bool` or `nil` |
| `gwe.ui.get_enabled(screen, id)` | — | `bool` or `nil` (`false` — the `disabled` state) |
| `gwe.ui.get_visible(screen, id)` | — | `bool` or `nil` |
| `gwe.ui.get_offset(screen, id)` | — | number or `nil` |
| `gwe.ui.get_offset_x(screen, id)` | — | number or `nil` |
| `gwe.ui.get_tabs_active(screen, id)` | — | integer or `nil` |
| `gwe.ui.get_modal_open(screen, id)` | — | `bool` or `nil` |
| `gwe.ui.get_tooltip_visible(screen, id)` | — | `bool` or `nil` |
| `gwe.ui.get_edit_text(screen, id)` | — | string or `nil` |
| `gwe.ui.get_edit_cursor(screen, id)` | — | integer (byte offset) or `nil` |
| `gwe.ui.get_combo_selected(screen, id)` | — | integer (0-based) or `nil` |
| `gwe.ui.get_combo_selected_text(screen, id)` | — | string or `nil` |
| `gwe.ui.get_combo_open(screen, id)` | — | `bool` or `nil` |
| `gwe.ui.get_progress(screen, id)` | — | number or `nil` |

The same operations exist as handle methods (the screen name is filled in automatically): `screen:set_text(id, text)`, `screen:set_runs(id, runs)`, `screen:set_value(id, value)`, `screen:set_checked(id, checked)`, `screen:set_enabled(id, enabled)`, `screen:set_visible(id, visible)`, `screen:set_list_items(id, items)`, `screen:set_list_len(id, len)`, `screen:set_offset(id, offset)`, `screen:set_offset_x(id, offset)`, `screen:set_tabs_active(id, active)`, `screen:set_modal_open(id, open)`, `screen:set_tooltip_visible(id, visible)`, `screen:get_text(id)`, `screen:get_value(id)`, `screen:get_checked(id)`, `screen:get_enabled(id)`, `screen:get_visible(id)`, `screen:get_offset(id)`, `screen:get_offset_x(id)`, `screen:get_tabs_active(id)`, `screen:get_modal_open(id)`, `screen:get_tooltip_visible(id)`.

Handle methods for form fields (the screen name is filled in automatically): `screen:set_edit_text(id, text)`, `screen:edit_insert(id, text)`, `screen:set_edit_cursor(id, cursor)`, `screen:set_combo_items(id, items)`, `screen:set_combo_selected(id, index)`, `screen:set_combo_open(id, open)`, `screen:set_progress(id, value)`, `screen:get_edit_text(id)`, `screen:get_edit_cursor(id)`, `screen:get_combo_selected(id)`, `screen:get_combo_selected_text(id)`, `screen:get_combo_open(id)`, `screen:get_progress(id)`.

`get_text` still returns `nil` for an `edit_box` (it reads `text`/`button`/`checkbox`/`tooltip`) — the text of an edit box is read with `get_edit_text`.

Type errors are raised by the native layer:

```
gwe.ui: expected a string for `screen name`
gwe.ui: expected a string for `node id`
gwe.ui: expected a number for `offset`
gwe.ui: expected a boolean for `open`
gwe.ui: expected an integer for `active`
gwe.ui.set_tabs_active: `active` must be non-negative
gwe.ui.set_list_len: `len` must be non-negative
gwe.ui.set_runs: expected a runs array
gwe.ui.set_list_items: expected an items array
```

### Themes

| Function | Arguments | Returns | Notes |
|---|---|---|---|
| `gwe.ui.theme(tokens)` | tokens table | `true` | merges the tokens into the current theme; applied at once to every live screen and to the build in progress |
| `gwe.ui.theme(name, tokens)` | theme name, tokens table | `true` | the same plus stores the set under the name (for `gwe.ui.set_theme(name)`) |
| `gwe.ui.set_theme(name)` | name | `true` | applies a stored set; error ``gwe.ui.set_theme: unknown theme `<name>` `` |
| `gwe.ui.set_theme(tokens)` | tokens table | `true` | applies the set |

Tokens (all optional): colours — `background`, `surface`, `surface_alt`, `primary`, `primary_hover`, `primary_pressed`, `text`, `text_muted`, `border`, `accent`, `focus_ring`, `disabled_bg`, `disabled_text`; font — `font_family` (string), `font_size_small`, `font_size_body`, `font_size_title`; spacing — `spacing_xs`, `spacing_sm`, `spacing_md`, `spacing_lg`; radii — `radius_small`, `radius_medium`, `radius_large`. A nested `tokens = {...}` table is expanded. A non-table gives the error `gwe.ui.theme: expected a tokens table`.

### Hot reload and rollback

Screen hot reload is host-driven (Rust): `LuaUi::load_screen(name, "scripts/ui_demo/main.lua")` re-reads the script from the VFS and runs it; `LuaUi::reload_screen(name)` re-reads the script the screen was last built from; `LuaUi::unload_screen(name)` removes the screen. On a compile or runtime error the tree, node names and Lua callbacks are rolled back (`reload_errors` in the statistics). `LuaApi::reload_module_vfs` also snapshots the screens, so a failed module reload keeps the previous UI. There is no hot reload from Lua — only `gwe.ui.unload(name)`.

### Example: a screen with a button, a slider and a HUD

```lua
local mod = { clicks = 0 }

-- Theme tokens: applied at once and to future builds.
gwe.ui.theme({ primary = "#c6983e", font_size_body = 16, spacing_md = 12 })

gwe.ui.screen("ui_demo_example", function(v)
  v:view({
    direction = "column",
    gap = 8,
    padding = 16,
    width = "100%",
    height = "100%",
    background = "#0e1016b3",
  }, function(root)
    root:text({ id = "status_text", text = gwe.loc("ui_demo_title", "GWE UI demo"), font_size = 20 })

    root:button("Start", {
      id = "start_button",
      width = 120,
      height = 36,
      on_click = function(screen, id)
        mod.clicks = mod.clicks + 1
        gwe.ui.set_text(screen, "status_text", "Started x" .. mod.clicks)
      end,
    })

    root:slider({
      id = "volume_slider",
      min = 0, max = 100, value = 50, step = 5,
      width = 240, height = 24,
      on_change = function(screen, id, value)
        gwe.ui.set_text(screen, "status_text", "Volume " .. tostring(value))
      end,
    })

    root:checkbox({
      id = "hardcore_check",
      text = "Hardcore",
      checked = false,
      height = 24,
      on_change = function(screen, id, checked)
        gwe.ui.set_text(screen, "status_text", "Hardcore " .. tostring(checked))
      end,
    })
  end)
end)

-- A separate light screen: its text is updated from an event, the tree is never rebuilt.
gwe.ui.screen("hud", function(v)
  v:view({ direction = "column", padding = 16, width = "100%", height = "100%" }, function(root)
    root:text({ id = "hud_tick", text = "sim tick 0", font_size = 14, color = "#9ca3af" })
  end)
end)

function mod.on_load()
  gwe.on("sim_tick", function(ev)
    gwe.ui.set_text("hud", "hud_tick", "sim tick " .. tostring(ev.int))
  end)
end

return mod
```

Application run: `gwe.exe --root <game folder> --level factory --ui-lua ui_demo --ui-screen ui_demo_example` (`--ui-screen` is optional: without it the screen named after the module is drawn; `--ui-hud` adds the application HUD, `--ui-lang eng` selects the English string table for `gwe.loc`).

### `gwe.ui` limitations

- During `--ui-lua` startup the module works on copies of the actor, inventory, input bindings and settings. Reads see earlier writes. File writes and saving bindings (including changes that save automatically) are unavailable until the screen is verified. Failed registration discards the changes and event handlers. This applies only to initial loading.
- This VM runs with JIT disabled. Each call from the host has a budget of 20 million Lua instructions or 2 seconds, whichever comes first. A native call can run to completion. Once the budget expires, Lua cannot start another host mutation within that call.
- Before the first frame, the application merges render settings from the module, saved game and `--exec`. If a changed setting was already used to load resources or start the game, the log reports that it requires a restart.
- A screen comes only from a module script: `scripts/<module>/main.lua` calls `gwe.ui.screen(...)` on load; the application (`--ui-lua <module>`) requires the requested screen to exist, otherwise it reports an error listing the registered screens.
- `gwe.ui` only builds the tree: textures and fonts are supplied by the host from the application assets (`gamedata/textures`, `gamedata/fonts`), file paths are never read from Lua. Screen layers (`handle.layer`) and moving screens between layers are not wired up yet.
- Building is synchronous and runs on the VM thread at call time (module load, reload, an explicit `gwe.ui.screen`), never per frame; a build cannot be spread over frames — one transaction is open during a build, and a nested `gwe.ui.screen` from a callback or a build raises `a screen build is already in progress`.
- A node outside a build gives the error `gwe.ui: no screen build in progress (call gwe.ui.screen)`; a duplicate `id` in one screen gives ``gwe.ui: duplicate node id `<name>` in screen `<screen>` ``; an empty `id`/`name` gives ``gwe.ui: node `id`/`name` must not be empty``.
- A node's parent is the current position in the build (the root is `NodeId 0`); a node cannot be moved into another parent — the tree is rebuilt from scratch.
- Node texts are not localized automatically — pass `gwe.loc("id", "fallback")`; fonts come from `gamedata/fonts` (the set is chosen by the application).
- The application HUD, inventory overlay and dialog panel are drawn by Rust code, not through `gwe.ui`: they are not reachable from Lua, but they read the same `gwe.actor.*` / `gwe.inventory.*` / `gwe.dialogs.*` state. The `gwe-ui` strings themselves (`Choose`, `Close`, `[locked]`, `(final)`) are English — it has no localization.
- For debugging, the application console has the `lua <code>` command (it runs in the UI pass VM); the VM has no `print` — use `gwe.log(...)`, the command prints the return value itself.
- Form fields (`edit_box`, `combo_box`, `progress_bar`) are tree state only. Characters reach an `edit_box` through the host event `UiEvent::Text(TextInput::...)` (`Insert(char)`, `Backspace`, `Delete`, `Left`, `Right`, `Home`, `End`, `Clear`), fed by `LuaUi::send_event`; from Lua there are the setters `set_edit_text`, `edit_insert`, `set_edit_cursor`, and they never invoke callbacks. The application (`--ui-lua`) currently forwards only keys (`UiEvent::Key`) into the screen, not character input, so text cannot be typed into an `edit_box` in game yet: click focus, `Enter` (`on_submit`), `Escape` (`on_cancel`) and the Lua setters work.
- `gwe.ui.set_edit_cursor` returns `true` when the caret actually moved (the requested offset is clamped into the text length and snapped to a UTF-8 char boundary); repeating the same offset returns `false`. The caret position is a byte offset in UTF-8, not a character index.
- Indices in `selected`, `set_combo_selected`, `get_combo_selected` and the `row`/`index` payload of `on_select` are 0-based (0 = first item) even though Lua arrays are 1-based: item `selected + 1`.

## `gwe.net` — network

Lua bridge to the engine network session (wave 22C, protocol v4; transport, intents and authority — `docs/net.md` §11). The `gwe.net` table always exists: without an active session (`--host`/`--connect`) the functions are safe, return `false`/`nil`/`0`, and `rpc`/`rpc_to` return `nil, "no active network session"`.

### `gwe.net` surface

| Function / field | What it does |
|---|---|
| `is_server()` / `is_client()` | `true` on the host / on a connected client; `false` offline |
| `local_peer()` | local peer id (host — `0`, client — assigned `1..N`) or `nil` |
| `peers()` | array of `{id, name, ping, rtt}` tables (ping/rtt in ms, `0` before the first exchange) |
| `stats()` | counters table: `rpc_sent`, `rpc_recv`, `rpc_dropped`, `events_recv`, `events_dropped`, `rpc_sent_wire`, `rpc_send_failed` |
| `rpc(name, ...)` | client → host (or host → all clients) RPC; `true` when queued or `nil, err` |
| `rpc_to(peer, name, ...)` | RPC to one peer (client — server `0`; host — a client id); bad arguments give `nil, err` |
| `on_rpc(name, fn)` | subscribes `fn(sender, ...)`; returns the handler index |
| `off_rpc(name[, fn])` | removes one handler (by function) or all; returns `true`/`false` |
| `rpc_handlers(name)` | number of active handlers for the name |
| `MAX_ARGS=8`, `MAX_STRING_BYTES=256`, `MAX_NAME_BYTES=64` | public RPC argument/string/name limits |

RPC arguments: only string (UTF-8 ≤ 256 bytes), finite number (not NaN/∞) and boolean; up to 8 values; the name is `1..=64` bytes from `[A-Za-z0-9_.:-]`. Invalid values are rejected with a clear error text and queue nothing. Queues are bounded (64 outgoing, 128 incoming RPC, 256 events): overflow drops the oldest entry and is counted in `stats()`.

### Named network events

The host validates client intents (`Fire`, `Reload`, `Interact`, `Use`, `Pickup`) and broadcasts authoritative events; Lua receives them through `gwe.events.on(name, fn)` on both sides (on a client the event arrives after the replica was updated):

| Event | Fields |
|---|---|
| `net_damage` | `target`, `amount`, `source` |
| `net_death` | `target`, `killer`, `killer_object` |
| `net_item_picked` | `item`, `peer`, `section` |
| `net_sound` | `source`, `kind`, `x`, `y`, `z`, `radius` |
| `net_anim_event` | `object`, `clip`, `phase` |
| `net_intent_rejected` | `seq`, `peer`, `kind`, `code`, `reason` (local on the host and on the client that received `IntentReject`) |

### Example: `mp_demo`

The sample `samples/mods/mp_demo/main.lua` (copy it to `<root>/gamedata/scripts/mp_demo/main.lua`) shows a minimal network mod:

```lua
gwe.net.on_rpc("ping", function(sender, nonce)
    gwe.net.rpc_to(sender, "pong", nonce) -- echo
end)
gwe.net.on_rpc("chat", function(sender, text)
    gwe.events.emit("net_chat", { peer = sender, text = tostring(text) })
end)
gwe.events.on("net_damage", function(ev) mod.events.net_damage = mod.events.net_damage + 1 end)
if gwe.net.is_client() and tick % 120 == 0 then
    gwe.net.rpc("ping", tick)
end
```

The mod also registers the `mp_demo` screen (`gwe.ui.screen`), so it runs with `--ui-lua mp_demo --ui-hud`: the panel shows the event counters and the HUD badge (`NET {host|client} {connected|connecting} | peers N/M | ping X ms | drops K`) shows the session state. The `on_rpc`/`gwe.events.on` handlers belong to the module and are removed on unload/hot reload; offline the module does nothing and makes no outgoing calls.

### `gwe.net` limitations

- RPC is not routed between clients: a client sends only to the host (`rpc`/`rpc_to(0, ...)`), the host — to one client or to all at once.
- RPC payloads are strings/numbers/booleans only (up to 8 positional arguments); no tables, nested values or binary data.
- `peers()` on the host does not include the host itself (clients only); on a client — the server (`id=0`) and the other clients known from `PlayerStates`.
- `net_intent_rejected` is a local Lua notification, not a broadcast bus event; on rejection the host sends a targeted `IntentReject` to that client only.
- Named events travel on the reliable ordered channel; when queues overflow, `gwe.net.stats()` records the losses (`events_dropped`, `rpc_dropped`).

## What the Lua API does not have yet

This section lists what is **not registered** in the GWE Lua machine: those tables and functions do not exist, calling them gives `attempt to index a nil value`. The list keeps the plans apart from the real API.

| Missing | What exists instead | Status |
|---|---|---|
| `gwe.weather.*` (`clouds`, `set_clouds`) | `plans/38-clouds-and-weather.md` — a proposal only | planned; weather is configured through `gwe.cvars` (`r_clouds`, `r_cloud_shadow`, `r_cloud_density`, `r_cloud_opacity`, `r_rain`, `r_sky`, `r_weather`, `r_weather_hour`) |
| `gwe.configs.*` | `crates/gwe-lua-api/src/configs.rs` is the internal Rust handle `LazyConfigs` (one lazy `ConfigDb` parse for equipment and trade), not a Lua module | none: raw configs are not readable from Lua. Exposed instead: `gwe.items.*` (item registry), `gwe.actor.*` (equipment and upgrades), `gwe.trade.trader(id)` |
| `gwe.world.*` | `crates/gwe-lua-api/src/world.rs` — `WorldView` (the snapshot behind `gwe.entity` / `gwe.entity_pos`) | none: the world is reachable only through those two functions and the `entity_moved` / `goal_reached` events |
| `gwe.hud.*`, `gwe.app.*`, `gwe.console.*` | the HUD, inventory overlay, dialog panel and console are application Rust code | none; the HUD only reads the same `gwe.actor.*` / `gwe.inventory.*` state |
| `gwe.timer.*`, `timer_bus` | `gwe.command("set_timer", ...)` + the `timer` event | none: one timer, through a command |
| `RegisterScriptCallback`, X-Ray callbacks (`actor_binder:update`, `on_game_load`, `on_actor_first_update`, etc.), `addons.*`, `data_bus` | the xray-16 mod API (the `gw-site` wiki) | none: GWE has its own Lua layer. The subscription equivalent is `gwe.on` (adapter events) and `gwe.events.on` (engine named events) |
| `xr_logic`, `xr_effects`, `xr_conditions` (the X-Ray-compatible script tables) | the `gwe.logic` / `gwe.ai` layer | none; see "`gwe.logic`, `gwe.ai` — NPC schemes and selectors" |
| `gwe.command` in the UI host (`--ui-lua`) | `crates/gwe-app/src/ui_lua_app.rs` | only `log` works; `move_to`, `set_goal`, `set_timer` are dropped with a warning (the UI pass has no simulation) |
| screen hot reload from Lua | `crates/gwe-lua-api/src/ui/mod.rs` | none from Lua: `load_screen` / `reload_screen` / `unload_screen` are Rust API methods (`LuaUi`), Lua only has `gwe.ui.unload(name)` |
| saving/loading in the application: `save`/`load` commands, `--save/--load`, slot menu, auto-save, F5/F9, engine hook invocation | `crates/gwe-lua-api/src/save/mod.rs` (`LuaSave`), `docs/saves.md` §7.4 | `gwe.save.*` works from Lua (stage 44C), but the engine never calls the hooks on its own: `collect_save_sections` / `invoke_load_hooks` are Rust API `LuaApi::save()`, not wired into `gwe-app` / `gwe-headless` (stages 44A/44D/44E) |

Internal (underscore) names are not a contract: they are called by the engine and the preludes and are not needed by mods — `gwe._entity_info`, `gwe.events._subs` / `_dispatch` / `_drop_module`, `gwe.ai._drop_module` / `_invoke_selector`, `gwe.dialogs._drop_module`, `gwe.alife._state` / `_set`, `gwe.actor._*`, `gwe.inventory._*`, `gwe.logic._*`, `gwe.trade._*`, `gwe.cvars._*`, `gwe.input._*`, `gwe.classes._*`, `gwe.save._*`, `gwe.ui._callbacks` / `_callbacks_old` / `_themes` / `_Builder` / `_Screen` / `_screen_begin` / `_node_add` / `_screen_abort` / `_screen_commit` / `_apply_theme` / `_remove_screen` / `_dispatch` / `_rollback_callbacks` / `_forget_callbacks` / `_run_source`.

Call `gwe.quests.bind_story(story_id, home_level, entity_id, generation)` when the scenario creates a story character. Use the original level, ID and generation from the simulation event. Repeating the same binding returns `true`, a conflict returns `false`. The binding persists with the campaign, takes precedence over CSV and leaves the journal target intact. PDA checks the live instance across travel.
