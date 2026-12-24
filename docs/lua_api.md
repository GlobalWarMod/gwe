# GWE Lua API (движок GlobalWar Engine)

Документация Lua API движка **GWE (GlobalWar Engine, Rust)**. Ведётся только в этом репозитории;
вики мода на xray-16 (gw-site) сюда не входит и её разделам (ddons.*) соответствия нет.
Материал перенесён из gw-site (волны 13–19: gwe.input, gwe.items/gwe.inventory/gwe.actor/gwe.events,
gwe.classes, gwe.logic/gwe.ai, gwe.alife, gwe.trade, экипировка/апгрейды, gwe.dialogs).

Английская версия: [lua_api.en.md](lua_api.en.md).
## `gwe.input` — действия и привязки

`gwe` — таблица Lua API движка GWE (GlobalWar Engine, Rust; LuaJIT-виртуальная машина `gwe-lua-api`). `gwe.input.*` читает и меняет **живую** раскладку действий: переназначение из Lua сразу действует в приложении, а сама раскладка сохраняется в `<root>/appdata/controls.ltx`.

Действия — 22 именованных действия движка (`move_forward`, `move_back`, `move_left`, `move_right`, `jump`, `sprint`, `crouch`, `interact`, `use`, `aim`, `fire`, `reload`, `inventory`, `pause`, `ui_accept`, `ui_cancel`, `ui_up`, `ui_down`, `ui_left`, `ui_right`, `ui_tab`, `ui_back_tab`); имя действия не чувствительно к регистру, `_` и `-`. Контексты — `gameplay` (управление в игре) и `menu` (меню и UI): одно имя клавиши может быть занято разными действиями в разных контекстах (`Escape` — `pause` в игре, `ui_cancel` в меню). У действия в каждом контексте свой список слотов: `0` — основное, `1` — дополнительное, дальше — добавленные; у слота есть приоритет (больше — раньше, при равном — по порядку действий в движке).

| Функция | Аргументы | Возвращает | Примечания |
|---|---|---|---|
| `gwe.input.actions()` | — | массив `{name, context, ui}` | все действия движка; `context` — контекст по умолчанию, `ui = true` — UI-действие |
| `gwe.input.bindings(action[, context])` | имя действия; контекст (по умолчанию — контекст действия) | массив имён привязок по слотам | пустой массив — действие не привязано. Имена — как в `controls.ltx`: `KeyW`, `Space`, `ShiftLeft`, `ArrowUp`, `Digit3`, `Mouse0` (левая), `Mouse1` (правая), `WheelUp`, `WheelDown`; модификаторы пишутся `Shift+`, `Ctrl+`, `Alt+` (`Shift+Tab`) |
| `gwe.input.entries([context])` | контекст (по умолчанию — живой, `gwe.input.context()`) | массив `{action, slot, priority, binding, context}` | все привязки контекста по порядку действий и слотов |
| `gwe.input.rebind(action, slot, binding[, context])` | действие, номер слота (целое `0..4294967295`), имя привязки, контекст (по умолчанию — контекст действия) | `true, {conflicts = {…}}` или `nil, err` | заменяет привязку слота (слот за концом списка — добавляет в конец с приоритетом основного слота); файл сохраняется до замены живой раскладки. `conflicts` — другие действия этого контекста на тот же ввод (само действие исключено); конфликт — не ошибка |
| `gwe.input.unbind(action, slot[, context])` | действие, слот, контекст | `true` или `nil, err` | снимает привязку слота, следующие слоты сдвигаются вверх; пустой слот — тоже `true` (менять нечего) |
| `gwe.input.unbind_all(action[, context])` | действие, контекст | `true` или `nil, err` | снимает все слоты действия в контексте |
| `gwe.input.reset([context])` | контекст (без аргумента — оба контекста) | `true` или `nil, err` | восстанавливает встроенную раскладку по умолчанию и сохраняет файл |
| `gwe.input.conflicts(binding[, context])` | имя привязки, контекст (по умолчанию — живой) | массив имён действий | кто занимает привязку в контексте, включая своё действие; порядок — по приоритету |
| `gwe.input.save()` | — | `bool` | записать текущую раскладку в `<root>/appdata/controls.ltx`; `false` — файл не записан (причина в логе `gwe.input.save: ...`) |
| `gwe.input.context()` | — | `"gameplay"` или `"menu"` | живой контекст приложения: `gameplay` — игра идёт и курсор захвачен, иначе `menu` |
| `gwe.input.capture_key(callback)` | функция или `nil` | `true` | включает захват: следующее нажатие клавиши или кнопки мыши (не повтор) проглатывается приложением и приходит в `callback(имя)` — `"KeyJ"`, `"Mouse0"`; действия и меню в это время не срабатывают. `nil` — захват без обработчика |
| `gwe.input.cancel_capture()` | — | `bool` | снять захват; `true` — захват был |
| `gwe.input.is_capturing()` | — | `bool` | идёт ли захват сейчас |

Встроенная раскладка (`gwe.input.reset()`): `gameplay` — `W`/`S`/`A`/`D` и стрелки — `move_*`, `Space` — `jump`, `ShiftLeft`/`ShiftRight` — `sprint`, `ControlLeft`/`KeyC` — `crouch`, `KeyE` — `interact` (приоритет 10) и `use` (0), `Mouse1` — `aim`, `Mouse0` — `fire`, `KeyR` — `reload`, `KeyI`/`Tab` — `inventory`, `Escape` — `pause`; `menu` — `Enter`/`NumpadEnter` — `ui_accept`, `Escape` — `ui_cancel` (10) и `pause` (0), стрелки и `W`/`S`/`A`/`D` — `ui_up`/`ui_down`/`ui_left`/`ui_right`, `Tab` — `ui_tab`, `Shift+Tab` — `ui_back_tab`.

### Пример: экран управления

```lua
local mod = {}
local capturing = nil   -- { action, slot, context }

-- Клик по слоту: ждём следующее нажатие и меняем привязку.
local function begin_capture(action, slot, context)
  capturing = { action = action, slot = slot, context = context }
  -- следующее нажатие клавиши/мыши придёт в callback именем "KeyJ" / "Mouse0"
  gwe.input.capture_key(function(binding)
    local target = capturing
    capturing = nil
    if not target then
      return
    end
    local ok, extra = gwe.input.rebind(target.action, target.slot, binding, target.context)
    if ok then
      -- конфликт — не ошибка: показываем занятые действия
      local conflicts = extra.conflicts or {}
      gwe.log("controls: bound " .. target.action .. " -> " .. binding
        .. " (conflicts: " .. table.concat(conflicts, ", ") .. ")")
    else
      gwe.log("controls: rebind failed: " .. tostring(extra))
    end
  end)
end

-- Подпись слота: gwe.input.bindings(action, context)[slot + 1]
local jump_keys = gwe.input.bindings("jump", "gameplay")      -- { "Space" }
local clashes = gwe.input.conflicts("KeyE", "gameplay")       -- { "interact", "use" }
local live = gwe.input.context()                              -- "menu", пока идёт меню
-- begin_capture("jump", 0, "gameplay")

function mod.on_unload()
  if gwe.input.is_capturing() then
    gwe.input.cancel_capture()
  end
end

return mod
```

### Ограничения `gwe.input`

- Раскладка живёт в `<root>/appdata/controls.ltx`: секции `[gameplay]` и `[menu]`, строки `действие|слот|приоритет|привязка` (например `jump|0|0|Space`). `rebind`, `unbind`, `unbind_all` и `reset` сохраняют файл сами; если запись не удалась — `nil, err` (текст вида `save <путь>: ...`), а живая раскладка не меняется. Неверное имя привязки в `rebind` — тоже `nil, err`, файл и раскладка не трогаются.
- Конфликт привязки не отклоняется: `rebind` возвращает `true` и список `conflicts`, а `conflicts(binding)` показывает занятость.
- Ошибка Lua (а не `nil, err`): неизвестное действие (`gwe.input: unknown action ...`), неизвестный контекст (`gwe.input: unknown context ...`), аргумент не того типа (в том числе нецелый или отрицательный `slot`), неверное имя привязки в `conflicts`, `callback` в `capture_key` не функция и не `nil`.
- Захват один: повторный `capture_key` заменяет обработчик. Пока идёт захват, действия и меню не срабатывают, а колесо и движение мыши в UI не уходят; завершающее нажатие доставляется в `callback` и снимает захват.
- `context()`, `entries()` и `conflicts()` без контекста работают с живым контекстом приложения (`gameplay`, пока игра идёт и курсор захвачен; иначе `menu`).

## `gwe.items`, `gwe.inventory`, `gwe.actor`, `gwe.events` — предметы, инвентарь, состояние игрока и события

Живое состояние игрока в GWE: реестр определений предметов (`gwe.items.*`), инвентарь и кошелёк (`gwe.inventory.*`), здоровье, стамина и патроны актора (`gwe.actor.*`) и именованные события (`gwe.events.*`). Lua читает и меняет то же состояние, что и приложение, — изменения сразу видны игре; кошелёк один на `gwe.inventory` и `gwe.actor`.

### `gwe.items` — реестр предметов

Определения движок собирает из конфигов (`configs/system.ltx`, `weapons/*.ltx`, `misc/items/*.ltx`, `misc/outfit/*.ltx`); секции и поиск без учёта регистра.

| Функция | Аргументы | Возвращает | Примечания |
|---|---|---|---|
| `gwe.items.list()` | — | массив имён секций | все определения реестра, имена в нижнем регистре |
| `gwe.items.get(section)` | строка-секция | таблица или `nil` | `{section, name, weight, cost, kind, class, visual, weapon, outfit}`: `name` — значение `inv_name` (id строки локализации), `weight` — масса в кг, `cost` — цена, `kind` — `"item"`, `"weapon"`, `"ammo"` или `"outfit"` (у прочих — сырой класс), `class` — класс секции (`AMMO`, `WP_PM`, …), `visual` — модель или `nil`. `weapon = {hit_power, rpm, mag_size, fire_modes, ammo_class}` и `outfit = {max_weight}` — только у оружия и костюма, иначе `nil` (не заданное в конфиге поле — `nil`). Нестроковый аргумент — ошибка Lua |

### `gwe.inventory` — инвентарь и кошелёк

| Функция | Аргументы | Возвращает | Примечания |
|---|---|---|---|
| `gwe.inventory.list()` | — | массив `{section, count}` | стопки в порядке добавления |
| `gwe.inventory.count(section)` | секция | число | размер стопки; `0`, если предмета нет (нестроковый аргумент — тоже `0`) |
| `gwe.inventory.weight()` | — | число | суммарная масса в кг по реестру (неизвестные секции — 0) |
| `gwe.inventory.money()` | — | целое | баланс кошелька |
| `gwe.inventory.add(section, n)` | секция, количество | `true` или `nil, err` | `n` — целое больше нуля; добавляет стопку или увеличивает её |
| `gwe.inventory.remove(section, n)` | секция, количество | `true` или `nil, err` | `nil, err` — предмета меньше, чем `n`, или секции нет в инвентаре |
| `gwe.inventory.add_money(n)` | число | новый баланс или `nil, err` | отрицательное уменьшает (баланс не ниже нуля); при успехе — событие `money_changed {money}` |
| `gwe.inventory.spend_money(n)` | число | `true` или `nil, err` | `nil, err` — денег меньше, чем `n` (или `n` отрицательное); при успехе — `money_changed {money}` |
| `gwe.inventory.set_money(n)` | число | новый баланс или `nil, err` | ставит баланс напрямую (отрицательное — 0); при успехе — `money_changed {money}` |

### `gwe.actor` — состояние игрока

| Функция | Аргументы | Возвращает | Примечания |
|---|---|---|---|
| `gwe.actor.state()` | — | `{hp, max_hp, stamina, max_stamina, ammo, max_ammo, money}` плюс поля экипировки (`armor`, `hit_fraction_actor`, `protection`, `weight`, `max_weight`, `weight_bonus`, `artefact_count`, `upgrades_applied`, `equipped`) | `money` — баланс общего кошелька (`gwe.inventory.money()`); поля экипировки — см. «Экипировка, апгрейды и статы» ниже |
| `gwe.actor.apply_damage(n)` | число | `{damage, hp, max_hp}` | вычитает здоровье (не ниже 0), `damage` — сколько снято; событие `player_damaged` — только если `damage > 0` |
| `gwe.actor.heal(n)` | число | новое здоровье | не выше `max_hp`, отрицательное игнорируется |
| `gwe.actor.set_hp(hp)` | число | установленное здоровье | ограничивается `0..max_hp` |
| `gwe.actor.set_stamina(s)` | число | установленная стамина | ограничивается `0..max_stamina` |
| `gwe.actor.set_ammo(n)` | целое ≥ 0 | установленные патроны | ограничивается `max_ammo`; нецелое или отрицательное — ошибка Lua |
| `gwe.actor.reload_ammo()` | — | патроны | `ammo = max_ammo` |
| `gwe.actor.set_money(n)` | число | новый баланс или `nil, err` | пишет в общий кошелёк и шлёт `money_changed {money}` |

Нечисловой аргумент у `apply_damage`, `heal`, `set_hp`, `set_stamina` и нецелый/отрицательный у `set_ammo` — ошибка Lua (`gwe.actor.<функция>: expected ...`).

### Экипировка, апгрейды и статы (`gwe.actor.*`)

Слоты, надетые предметы, апгрейды и производные характеристики ведёт слой экипировки (`gwe-items::EquipmentState`): слоты предметов и каталог апгрейдов строятся из конфигов (`configs/misc/outfit/**`, `misc/outfit_upgrades/**`, `misc/upgrade_infos/**`) при открытии Lua API. Надетые предметы уходят из общего инвентаря: `equip` вынимает один предмет, `unequip` возвращает его обратно.

| Функция | Аргументы | Возвращает | Примечания |
|---|---|---|---|
| `gwe.actor.equip(item)` | секция предмета | `{ok, slot, slot_name, item, replaced}` или `nil, err` | надевает один предмет в его слот движка; предмет, который стоял в том же слоте, возвращается в инвентарь (`replaced` — его секция или `nil`) |
| `gwe.actor.unequip(slot_or_item)` | номер слота (целое `0..255`) или секция предмета | `{ok, slot, slot_name, section}` или `nil, err` | снимает предмет и кладёт его в инвентарь |
| `gwe.actor.equipped()` | — | массив `{slot, slot_name, item}` | надетые предметы по возрастанию номера слота |
| `gwe.actor.equipment_stats()` | — | `{ok, armor, hit_fraction_actor, protection, weight, max_weight, weight_bonus, artefact_count, power_loss, control_inertion_factor, upgrades_applied, modifiers, equipped}` | производные характеристики надетого набора (поля — в таблице ниже) |
| `gwe.actor.apply_upgrade(item, upgrade)` | секция предмета, секция узла апгрейда | `{ok, item, upgrade, target, cost, value, money, upgrades_applied}` или `nil, err` | ставит узел апгрейда (предмет надет или лежит в инвентаре), списывает `cost` из общего кошелька и при успехе шлёт `money_changed {money}` |
| `gwe.actor.upgrades(item)` | секция предмета | массив секций узлов | какие узлы уже стоят на предмете |
| `gwe.actor.available_upgrades(item)` | секция предмета | массив `{section, target, cost, value, property, name, description, icon, known, has_script_hooks}` | узлы, которые можно поставить сейчас: из открытых групп предмета, ещё не установленные, с секцией эффекта (`target`) |

Поля таблицы `gwe.actor.equipment_stats()`:

| Поле | Что это |
|---|---|
| `armor` | рейтинг брони `1 - hit_fraction_actor` (`0.0` без брони) |
| `hit_fraction_actor` | доля проходящего урона `0..1` (`1.0` — снижения нет) |
| `protection` | `{burn, shock, radiation, chemical_burn, telepatic, strike, explosion, wound, fire_wound, hit_fraction_actor}` — значения надетых костюмов плюс дельты апгрейдов |
| `weight` | масса надетых предметов, кг (с учётом дельт `inv_weight`) |
| `max_weight` | лимит переносимого веса `50 + weight_bonus`, кг |
| `weight_bonus` | прибавка от костюма (`additional_inventory_weight2`) и апгрейдов, кг |
| `artefact_count` | слоты артефактов костюма плюс апгрейды |
| `power_loss`, `control_inertion_factor` | характеристики надетого костюма (максимум по надетым) |
| `upgrades_applied` | сколько апгрейдов стоит на надетых предметах |
| `modifiers` | `{ [ключ дельты] = сумма }` — сырые числовые дельты всех надетых апгрейдов |
| `equipped` | массив `{slot, slot_name, item}` (то же, что `gwe.actor.equipped()`) |

`gwe.actor.state()` дополнительно отдаёт поля надетого набора: `armor`, `hit_fraction_actor`, `protection`, `weight`, `max_weight`, `weight_bonus`, `artefact_count`, `upgrades_applied` и `equipped`; прежние поля (`hp`, `max_hp`, `stamina`, `max_stamina`, `ammo`, `max_ammo`, `money`) не изменились.

Слоты движка (номер слота и `slot_name`): `0` `none` (нет слота), `1` `knife`, `2` `pistol`, `3` `rifle`, `4` `grenade`, `5` `binocular`, `6` `bolt`, `7` `outfit`, `8` `pda`, `9` `detector`, `10` `torch`, `11` `artefact`, `12` `helmet`, `13` `backpack`. Номер берётся из ключа `slot` секции конфига по нумерации SoC: слот движка = `slot + 1`, допустимы `1..13`. Значение `slot = 13` у еды и аптечек — метка быстрого использования (даёт `14`, вне диапазона), а не слот.

Группы апгрейдов: предмет поддерживает группы из своего `upgrades = up_gr_*`; установленный узел открывает группы из его `effects = up_gr_*`; узел доступен, если он входит в `elements` любой открытой группы. `available_upgrades` и `apply_upgrade` проверяют одну и ту же цепочку.

#### Пример: надеть костюм и поставить апгрейд

```lua
local mod = {}

function mod.on_load()
  -- Надеть костюм из инвентаря: предмет уйдёт из инвентаря в слот 7 (outfit).
  local res, err = gwe.actor.equip("stalker_outfit")
  if not res then
    gwe.log("equip failed: " .. tostring(err))
    return
  end
  gwe.log(string.format("equipped %s -> slot %d (%s), replaced=%s",
    res.item, res.slot, res.slot_name, tostring(res.replaced)))

  -- Производные характеристики надетого набора.
  local stats = gwe.actor.equipment_stats()
  gwe.log(string.format("armor=%.2f hit_fraction=%.2f max_weight=%.1f equipped=%d",
    stats.armor, stats.hit_fraction_actor, stats.max_weight, #stats.equipped))

  -- Что можно поставить на этот костюм и сколько это стоит.
  for _, up in ipairs(gwe.actor.available_upgrades("stalker_outfit")) do
    gwe.log(string.format("upgrade %s cost=%d value=%.0f known=%s hooks=%s",
      up.section, up.cost, up.value, tostring(up.known), tostring(up.has_script_hooks)))
  end

  -- Поставить узел: стоимость спишется из общего кошелька (money_changed).
  local receipt, up_err = gwe.actor.apply_upgrade("stalker_outfit", "up_firsta_stalker_outfit")
  if receipt then
    gwe.log(string.format("applied %s -> %s: cost=%d money=%d upgrades=%d",
      receipt.upgrade, tostring(receipt.target), receipt.cost, receipt.money,
      receipt.upgrades_applied))
  else
    gwe.log("apply_upgrade failed: " .. tostring(up_err))
  end

  -- Состояние игрока теперь включает поля экипировки.
  local state = gwe.actor.state()
  gwe.log(string.format("state: armor=%.2f weight=%.1f/%.1f fire_wound=%.2f upgrades=%d",
    state.armor, state.weight, state.max_weight, state.protection.fire_wound,
    state.upgrades_applied))

  -- Снять всё надетое обратно в инвентарь.
  for _, item in ipairs(gwe.actor.equipped()) do
    gwe.actor.unequip(item.slot)
  end
end

return mod
```

#### Ограничения экипировки и апгрейдов

- Нестроковый или пустой аргумент — ошибка Lua из прелюдии (`gwe.actor.equip: item must be a non-empty string`, `gwe.actor.unequip: expected a slot id or an item section`, `gwe.actor.apply_upgrade: upgrade must be a non-empty string`); номер слота в `unequip` должен быть целым `0..255`. Доменные отказы — `nil, err` с текстом движка: `item '<секция>' is not in the inventory`, `item '<секция>' has no slot`, `slot <N> (<имя>) is empty`, `item '<секция>' is not equipped`, `item '<секция>' is neither equipped nor in the inventory`, `unknown upgrade '<секция>'`, `item '<секция>' does not support upgrade '<узел>'`, `upgrade '<узел>' is not unlocked on item '<секция>'`, `upgrade '<узел>' is already installed on '<секция>'`, `not enough money: need <N>, have <M>`.
- Все изменяющие вызовы транзакционны: при отказе инвентарь, кошелёк и состояние экипировки остаются прежними; `apply_upgrade` с нулевой стоимостью баланс не трогает, но событие `money_changed` после успеха шлёт.
- Статы считаются только по надетым предметам: апгрейды, поставленные на предмет в инвентаре, помнятся за ним (`gwe.actor.upgrades(item)`), но в `equipment_stats()` и `actor.state()` не попадают, пока предмет не надет.
- Защита, броня, `power_loss` и `control_inertion_factor` берутся из костюмов базы экипировки (`configs/misc/outfit/*`): у первого найденного — как есть, у остальных защиты складываются, а `hit_fraction_actor` берётся минимальный; масса надетых предметов, которых нет в базе экипировки, — из реестра `gwe.items`.
- Скриптовые фанкторы апгрейдов (`precondition_functor`, `effect_functor`, `prereq_functor`, `*_parameter`) не вычисляются — узел лишь помечается полем `has_script_hooks`; таблицы доступности у техников (`misc/upgrade_infos/**`) в Lua не отдаются, и никаких проверок «нужен техник/инструмент» слой не делает.
- Демо `inventory_demo` (`--ui-lua inventory_demo --ui-hud --hud-inventory`) наполняет инвентарь, надевает первый костюм через `gwe.actor.equip` (вызов защищён проверкой `if gwe.actor.equip`) и пишет число надетых слотов. HUD включает `--ui-hud` и читает то же состояние `gwe.actor.*` / `gwe.inventory.*` (здоровье, стамину, патроны, деньги, стопки инвентаря); `--ui-hud` работает только вместе с `--ui-lua`, `--hud-inventory` — только с `--ui-hud`.

### `gwe.events` — события

| Функция | Аргументы | Возвращает | Примечания |
|---|---|---|---|
| `gwe.events.on(name, fn)` | имя события, функция | номер подписки (`1..`) | `fn(поля)` вызывается на каждую рассылку; имя не строка/пустое или `fn` не функция — ошибка Lua |
| `gwe.events.off(name[, fn])` | имя, функция или `nil` | `bool` | с `fn` снимает одну подписку на эту функцию; без `fn` — только подписки вызывающего модуля (вне модуля — подписки без владельца); `false` — снимать было нечего |
| `gwe.events.emit(name, payload)` | имя, таблица или `nil` | число вызванных обработчиков | своё событие; `payload` уходит обработчикам как есть (`{}` при `nil`); пустое/нестроковое имя или `payload` не таблица — ошибка Lua |
| `gwe.events.handlers(name)` | имя | число | сколько сейчас подписок на событие |

**События движка** (рассылает приложение; поля приходят таблицей):

| Событие | Когда | Поля |
|---|---|---|
| `item_picked` | предмет из `level.spawn` подобран в мире (действие `interact`, по умолчанию `E`) | `section`, `count` — подобранная стопка; `money` — баланс после подбора; `weight` — масса инвентаря после подбора, кг; `taken` — сколько предметов подобрано; `total` — всего предметов на уровне |
| `player_damaged` | после `gwe.actor.apply_damage`, если снято больше нуля | `damage` — снятое здоровье, `hp`, `max_hp` |
| `money_changed` | `gwe.inventory.add_money` / `spend_money` / `set_money`, `gwe.actor.set_money` или изменение кошелька приложением | `money` — новый баланс |

Обработчик, упавший с ошибкой Lua, изолируется (`pcall`): ошибка пишется в лог через `gwe.log` (`gwe.events: handler for '<имя>' failed: ...`), остальные обработчики вызываются. Во время рассылки можно подписываться и отписываться — обработчики берутся из снимка списка.

Ограничения:

- Подписки привязаны к модулю: владелец — модуль, чей код (чанк, `on_load`, `on_unload`) выполняется в момент `gwe.events.on`. При выгрузке или перезагрузке модуля движок снимает его подписки, не затрагивая чужие; `gwe.events.off(name)` без функции снимает только подписки вызывающего модуля.
- События синхронные: `emit` и события из Lua (`money_changed`, `player_damaged`) рассылаются сразу в момент вызова, `item_picked` приходит из кадра приложения.

### Именованные события движка

Кроме событий приложения из таблицы выше (`item_picked`, `player_damaged`, `money_changed`), движок рассылает через `gwe.events.on(name, fn)` именованные события симуляции. Поля приходят таблицей, подписка и отписка — те же (владелец-модуль, изоляция ошибок `pcall`).

| Событие | Когда | Поля |
|---|---|---|
| `hit` | выстрел попал (успешный бросок попадания, `--combat`) | `attacker`, `victim` — индексы агентов; `damage` — нанесённый урон |
| `actor_damaged` | попадание по агенту-заместителю актора — только агент `0` (`--combat`); на то же попадание приходит и `hit` | `entity`, `attacker`, `damage`, `hp` — здоровье после попадания |
| `death` | агент погиб (`hp <= 0`, `--combat`) | `entity` — погибший, `killer` — стрелявший |
| `hear` | выстрел как шумовое событие (`--combat`, до 8 обработанных за тик) | `source` — стрелявший, `radius` — радиус слышимости (60 м), `x`, `y`, `z` — позиция стрелка |
| `squad_alert` | член отряда ранен или убит (`--combat`); шлётся, только если оповещён хотя бы один союзник (живой, без цели, в радиусе 40 м) | `squad` — id отряда ALife или `0`; `members` — сколько союзников оповещено; `x`, `y`, `z` — позиция жертвы |
| `trade_started` | зарезервировано на волну 19: вариант и имя события есть, но симуляция его пока не шлёт | `trader`, `actor` |
| `scheme_switched` | агент сменил схему/секцию логики (по правилу секции или командой `gwe.logic.set_scheme` / `switch_section`) | `entity` — индекс агента, `scheme` — имя схемы, `section` — имя секции строкой |

Ограничения:

- `hit`, `actor_damaged`, `death`, `hear` и `squad_alert` эмитятся боевой частью симуляции (`--combat`); `scheme_switched` приходит из слоя логики и без `--combat`.
- Бюджет событий на тик общий — `--lua-events` (по умолчанию 200): лишние именованные события отбрасываются и считаются в троттлинге. Дополнительно `scheme_switched` — не более 16 событий на тик; `hear` и `squad_alert` — не более 8 обработанных за тик каждый.
- В `actor_damaged` поле `entity` всегда `0`; остальные агенты видны в `hit` и `death`.

### Пример: HUD на событиях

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

-- Запрос состояния и действия из Lua.
local state = gwe.actor.state()             -- { hp, max_hp, stamina, max_stamina, ammo, max_ammo, money }
local def = gwe.items.get("bread")          -- name = "st_bread", kind = "item", weight = 0.3
if def then
  gwe.inventory.add("bread", 2)             -- true или nil, err
end
if gwe.actor.state().money >= 500 then
  gwe.inventory.spend_money(500)            -- шлёт money_changed { money }
end

function mod.on_unload()
  -- то же снял бы движок при выгрузке модуля; явно — чтобы не зависеть от него
  gwe.events.off("item_picked")
  gwe.events.off("player_damaged")
  gwe.events.off("money_changed")
end

return mod
```

## `gwe.classes` — классы X-Ray, `cse_*` и `se_*`

`gwe.classes.*` — серверные классы X-Ray в Lua: синтаксис `class "имя"(родитель)`, глобальные прототипы `cse_*`, диспетчер «серверный класс → Lua-класс» и фабрика объектов из `all.spawn` / `level.spawn`. Код пишется в стиле X-Ray `.script`: `class "se_actor"(cse_alife_creature_actor)`, `function se_actor:__init(section) super(section) ... end`.

### Синтаксис классов X-Ray

Исходник модуля перед передачей в VM проходит трансформацию `transform_class_syntax`: `class "Имя"(родитель)` становится `class("Имя", родитель)`, `class "Имя"` — `class("Имя")`. Трансформация применяется при загрузке и перезагрузке модуля из VFS (`load_module_vfs` / `reload_module_vfs`); сырой Lua через `eval` не трансформируется.

| Форма | Что делает |
|---|---|
| `class "Имя"(родитель)` | объявляет класс с родителем-классом; таблица класса экспортируется глобалом `Имя` |
| `class "Имя"` | корневой класс без родителя |
| `class(родитель)` / `class()` | старая анонимная обёртка (`cls.new(...)`, `self:init(...)`) — для совместимости |
| `super(...)` | вызывает метод родителя с тем же именем для текущего `self` |
| `isinstance(obj, target)` | `true`, если `obj` — экземпляр класса `target` (таблица класса или имя строкой) или его наследника |
| `get_class(obj)` | имя класса экземпляра строкой или `nil`; отдельного метода `obj:get_class()` нет |

Пример:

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

### Прототипы `cse_*` и `se_*`

Глобальные таблицы `cse_*` строятся один раз из реестра `gwe-classes` (69 классов xray-16). Каждый `cse_*` — таблица класса с `__index` по цепочке родителя (`cse_alife_human_stalker` → `cse_alife_human_abstract` → … → `cse_abstract`). У корневых классов есть методы по умолчанию, наследуемые всей цепочкой:

| Метод | Что делает |
|---|---|
| `__init(self, section)` | записывает `_section_name = section` (если передан) и `_initialized = true` |
| `on_register(self)` | ставит `_registered = true` |
| `on_unregister(self)` | ставит `_registered = false` |
| `update(self)` | пустой |
| `name(self)` | возвращает `self.m_name` |
| `clsid(self)` | возвращает `self.class_id`, а если его нет — `self.clsid` |
| `position(self)` | возвращает `self.position` |
| `spawn_ini(self)` | возвращает `nil` |
| `section_name(self)` | возвращает `self._section_name` |

Экземпляры (из фабрики, `create`, `instantiate`) получают поля: `id`, `spawn_id`, `parent`, `_section_name`, `class_name`, `platform_class` (то же значение), `class_id`, `clsid`, `version`, `script_class`, `m_name`, `position`, `angle`, `respawn_time`, `flags`. `position` и `angle` — таблицы `{x, y, z}` с `__call`: работают и `obj.position`, и `obj:position()` (одна и та же таблица). Вызов в X-Ray-стиле `cse_alife_item.on_register(self)` и `self:on_register()` равноценны. Категории реестра (`gwe.classes.registry()[i].category`): `abstract`, `alife_object`, `dynamic_object`, `item`, `weapon`, `ammo`, `outfit`, `creature`, `actor`, `monster`, `zone`, `anomaly`, `smart_cover`, `vehicle`, `helicopter`, `squad`, `trader`, `restrictor`, `other`.

`se_*` — это **script-классы**, которые объявляет мод (`class "se_actor"(…)`). У реестра есть значение по умолчанию для серверного класса (`gwe.classes.registry()[i].script_class`): например, `cse_alife_creature_actor` → `se_actor`, `cse_alife_human_stalker` → `se_stalker`, `cse_alife_item` → `se_item`, `cse_alife_item_weapon` → `se_weapon`, `cse_anomalous_zone` → `se_zone_anom`, `cse_alife_space_restrictor` → `se_restrictor`, `cse_alife_smart_zone` → `se_smart_terrain`, `cse_alife_monster_base` → `se_monster`, `cse_alife_online_offline_group` → `se_squad`, `cse_smart_cover` → `se_smart_cover`. Полный список значений по умолчанию (порты классов GlobalWar): `se_car`, `se_actor`, `se_heli`, `se_stalker`, `se_invbox`, `se_item` (и `se_eatable`, `CSE_NewAttachableItem`), `se_ammo`, `se_artefact`, `se_item_bolt`, `se_outfit`, `se_detector`, `se_explosive`, `se_grenade`, `se_helmet`, `se_pda`, `se_item_torch`, `se_weapon`, `se_weapon_automatic_shotgun`, `se_weapon_magazined`, `se_weapon_magazined_w_gl`, `se_weapon_shotgun`, `se_level_changer`, `se_monster`, `se_mgun`, `se_lamp`, `se_physic` (и `se_layout_decor`), `se_squad` (и `sim_squad_scripted`), `se_smart_terrain`, `se_restrictor`, `se_trader`, `se_zone_anom`, `se_smart_cover`, `se_zone_torrid`, `se_zone_visual`. Это лишь значения по умолчанию: реальный Lua-класс выбирает диспетчер (`gwe.classes.register` и правила секций). 8-символьные тексты CLSID из `class = ...` (включая GlobalWar-алиасы `AI_STL_S`, `AI_TRD_S`, `S_ACTOR`, `SM_*`, `SMRTTRRN`, `ZS_*`, `WP_*`, …) разрешаются в класс реестра — по ним работают и `register`, и `resolve`.

### Диспетчер и фабрика `gwe.classes.*`

| Функция | Аргументы | Возвращает | Примечания |
|---|---|---|---|
| `gwe.classes.register(key, script_class)` | имя класса, 8-символьный текст CLSID или целое число | `true` или `nil, err` | привязывает серверный класс к Lua-классу; повторная регистрация того же ключа заменяет script-класс (счётчик не растёт). `nil, err` — пустой/нестроковый ключ, нецелое число, пустое имя класса |
| `gwe.classes.set_section_class(section, class_name)` | секция, имя класса или `false` | `true` или `nil, err` | явное правило «секция → класс» (сравнение без учёта регистра); `false` снимает правило |
| `gwe.classes.set_section_prefix(prefix, class_name)` | префикс, имя класса или `false` | `true` или `nil, err` | правило для всех секций с префиксом; побеждает самый длинный совпавший префикс, точное правило секции всегда приоритетнее; `false` снимает правило |
| `gwe.classes.spawn_all([opts])` | таблица `{all, level, path, limit}` или `nil` | таблица статистики или `nil, err` | фабрика по `all.spawn` / `level.spawn`; см. поля ниже |
| `gwe.classes.create(class_or_clsid, fields)` | имя/CLSID (строка или число), поля-таблица или `nil` | объект или `nil, err` | для одного объекта: резолвит script-класс через диспетчер, вызывает `__init(section)` и `on_register()` |
| `gwe.classes.instantiate(class_or_name, fields)` | таблица класса или имя строкой, поля-таблица | объект или `nil, err` | без диспетчера и `on_register()`: только `__init(section)`; неизвестный класс — `nil, err` |
| `gwe.classes.resolve(key)` | имя/CLSID | имя script-класса или `nil` | не бросает ошибок: неверный аргумент — `nil` |
| `gwe.classes.registered()` | — | массив `{key, script_class}` | в порядке регистрации (1-based) |
| `gwe.classes.count()` | — | число | число регистраций |
| `gwe.classes.registry()` | — | массив `{name, parent, clsid, script_class, category, clsid_texts}` | копия списка реестра `gwe-classes` (69 классов); `clsid_texts` — 1-based массив текстов CLSID класса |
| `gwe.classes.registry_count()` | — | число | размер реестра |
| `gwe.classes.is_a(class_name, base_name)` | два имени-строки | `bool` или `nil, err` | по полному C++ графу наследования (включая вторичные базы); `is_a(x, x)` — `true`; нестроковый аргумент — `nil, err` |

Опции `spawn_all`: `all` (`true` — `spawns/all.spawn`), `level` (`levels/<level>/level.spawn`), `path` (путь к файлу; формат по имени: `level.spawn` — level, иначе all), `limit` (неотрицательное целое: больше нуля — взять только первые N объектов, `0` — без ограничения). Без `level` и `path` читается `all.spawn`. Файл ищется как `<root>/spawns/...` и как `<root>/gamedata/spawns/...` (корнем может быть и сама папка `gamedata`). Неверный тип опций (не таблица, не булев `all`, отрицательный/нецелый `limit`) — `nil, err`; нет файла — `nil, err`.

Порядок разрешения класса объекта по секции:

1. правило Lua — точное `set_section_class`, иначе самый длинный совпавший `set_section_prefix` (без учёта регистра);
2. база конфигов `gwe-configs`: `class = <текст>` секции (с учётом наследования LTX) → класс реестра `gwe-classes` и числовой `class_id` (FNV-хеш текста);
3. ключ класса → script-класс: `register` (по имени, CLSID-тексту или числу), затем `script_class` по умолчанию реестра, затем Lua-класс с тем же именем.

Конфиги загружаются лениво при первом `spawn_all`; корень без `configs/` даёт пустую базу, и шаг 2 пропускается.

Поля таблицы статистики `spawn_all`:

| Поле | Что это |
|---|---|
| `source` | путь к прочитанному файлу |
| `source_format` | `"all"` или `"level"` |
| `source_total` | объектов в файле всего |
| `total` | сколько объектов обработано (с учётом `limit`) |
| `spawned` | создано объектов |
| `skipped` | пропущено (класс без Lua-класса или ошибка `__init` / `on_register`) |
| `errors` | сколько пропущено из-за ошибки Lua в `__init` / `on_register` |
| `by_class` | `{ [имя script-класса] = число }` созданных |
| `skipped_by_class` | `{ [класс или секция] = число }`: при отсутствии класса — сопоставленный класс/секция, при ошибке — имя script-класса |
| `skipped_by_section` | `{ [секция] = число }` |
| `warnings` | массив предупреждений читателя spawn |
| `error_messages` | до 8 текстов ошибок Lua |
| `objects` | массив созданных экземпляров (1-based); последние результаты фабрика также кладёт в `gwe.classes.objects` и `gwe.classes.last_stats` |

### Пример: диспетчер и `spawn_all`

```lua
local mod = {}

function mod.on_load()
  -- серверный класс (или CLSID-текст/число) -> наш Lua-класс
  gwe.classes.register("cse_alife_creature_actor", "se_actor")
  gwe.classes.register("cse_alife_human_stalker", "se_stalker")
  gwe.classes.register("cse_alife_item", "se_item")
  gwe.classes.register("cse_anomalous_zone", "se_zone_anom")
  -- секции без класса в конфигах — явными правилами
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

Демо `classes_demo` портирует 7 классов (`se_actor`, `se_stalker`, `se_item`, `se_zone_anom`, `se_restrictor`, `se_monster`, `se_smart_terrain`), регистрирует 10 пар «серверный класс → script-класс» (в т. ч. `cse_alife_trader` → `se_stalker`, `cse_alife_item_weapon` и `cse_alife_item_ammo` → `se_item`) и правила секций `actor`, `m_trader`, `anomal_zone`, `space_restrictor` плюс префиксы `zone_`, `fireball_`.

### Ограничения `gwe.classes`

- Трансформация `class "..."` — байтовый сканер, а не парсер Lua: комментарии (`--`, `--[[ … ]]`, `--[==[ … ]==]`) и строки не трогаются; `class` после `.` или `:` не переписывается (`foo.class "x"()` остаётся как есть); родитель — один идентификатор `[A-Za-z0-9_.:]`, выражения вроде `class "x"(a or b)` не поддерживаются и дают обычную синтаксическую ошибку Lua. Число строк сохраняется, так что позиции ошибок совпадают с исходником.
- `super(...)` работает только внутри метода класса (вне метода — ошибка `super() called outside of a class method`); если у родителя нет метода с тем же именем — ошибка `parent of class '...' has no method '...'`. Обёртка метода стоит один `pcall` на вызов и теряет внутренние кадры трассировки; метод, назначенный через `rawset`, не оборачивается, и `super` внутри него недоступен.
- Повторное объявление `class "Имя"(parent)` (hot-reload модуля) с тем же родителем очищает таблицу класса и методы на месте (не переобъявленные методы исчезают, живые экземпляры видят новые); с другим родителем — ошибка `class '...' is already defined with another parent`.
- `spawn_all` синхронный: файл, граф спавна и (при необходимости) конфиги читаются в момент вызова на потоке VM. Это разовая операция, а не путь на каждый кадр; ~96-МБ граф уровня игры пропускается.
- Классы без зарегистрированного Lua-класса не создаются и попадают в `skipped`. Пример `classes_demo` на реальном `all.spawn` (22 081 объект): `spawned 8036 / skipped 14045` (`se_zone_anom=5446`, `se_restrictor=1241`, `se_smart_terrain=569`, `se_item=777`, `se_stalker=2`, `se_actor=1`), `errors=0` — пропущены классы, для которых в демо не портирован `se_*` или нет алиаса класса.
- `create` и `instantiate` различаются: `create` резолвит script-класс через диспетчер и вызывает `__init(section)` + `on_register()`, `instantiate` вызывает только `__init(section)` (без диспетчера и `on_register`). Ошибка Lua в инициализации не скрывается: объект не попадает в `objects`, `errors` и `skipped` растут, а `create`/`instantiate` возвращают `nil, err`.
- `obj:clsid()` возвращает `class_id` — числовой хеш 8-символьного текста `class = ...` из конфига (или `clsid` из полей), а не 64-битный `CLASS_ID` X-Ray. `isinstance` и `get_class` понимают только объекты, созданные фабрикой / `create` / `instantiate`; на произвольных таблицах `get_class` даёт `nil`.

## `gwe.logic`, `gwe.ai` — схемы поведения и селекторы

`gwe.logic.*` и `gwe.ai.*` — слой логики NPC: активная схема и секция агента, команды переключения, статистика и собственные селекторы-предикаты на Lua. Модель — X-Ray: секции LTX семейств схем `walker`, `camper` (включая `animpoint`), `patrol`, `sleeper`, `combat`, `meet`, `follow`, `mob_home`; правила секции (`on_actor_dist_le/ge`, `on_timer`, `on_hit`, `on_actor_damaged`, `on_signal`, `on_info`, `active`), обёртки `logic@...`. Симуляция сама ведёт переключения по правилам (детерминированно, по бюджету), Lua может читать состояние, ставить команды и добавлять свои селекторы и правила.

### Схемы, секции и селекторы

| Схема | Секция по умолчанию | Синонимы имени |
|---|---|---|
| `walker` | `walker@default` | `walk` |
| `camper` | `camper@guard` | `camp`, `animpoint` |
| `patrol` | `patrol@route` | — |
| `sleeper` | `sleeper@wounded` | `sleep` |
| `combat` | `combat@engage` | `combat_camper` |
| `meet` | `meet@default` | — |
| `follow` | `follow@leader` | — |
| `mob_home` | `mob_home@zone` | `mobhome`, `home` |

Встроенные селекторы правил: `Always` (безусловный), `DistanceLe(m)` и `DistanceGe(m)` (горизонтальная дистанция до текущей цели пути; если агент не идёт — бесконечность, и дистанционные правила не срабатывают), `HpPctBelow(pct)` (строго меньше, 0..100), `DamagedRecent` (урон за последние 90 тиков), `HeardRecent` (стимул за последние 120 тиков; в симуляции — замеченный враг), `EnemySeen` (есть тревога/бой или текущая цель), `TimerElapsed(secs)` (время с активации секции, сек). Правила секции проверяются по порядку объявления: срабатывает первое подходящее с другой целью; переход на ту же секцию — no-op.

Встроенная таблица (когда LTX логики не загружены) даёт цикл: `walker@default` → (hp < 40 %) `sleeper@wounded`, (дистанция до цели ≤ 2 м) `camper@guard`, (2.5 с) `walker@patrol`; `camper@guard` и `walker@patrol` → (hp < 40 %) `sleeper@wounded`; `camper@guard` → (4 с) `walker@patrol`; `walker@patrol` → (10 с) `walker@default`; `sleeper@wounded` → (8 с) `walker@default`; `camper@rest` → (6 с) `walker@default`; `meet@default` → (5 с) `walker@default`; `patrol@route`, `follow@leader` и `mob_home@zone` → (30 с), `combat@engage` → (10 с) `walker@default`. Блоки `logic@...` и секции LTX семейств читаются из конфигов `gwe-configs` (`logic@` — обёртка, её правила берутся из `active`); в LTX поддерживаются `on_actor_dist_le*`, `on_actor_dist_ge*`, `on_timer` / `on_game_timer`, `on_hit` / `on_actor_damaged` (→ `DamagedRecent`), `on_signal` (→ `HeardRecent`), `on_info` (ветки `{условие} цель`). Параметры секций (`path_walk`, `path_look`, `use_camp`, `def_state_standing`, `def_state_moving*`, `sound_idle`, `radius`, `meet_distance`, `close_distance`, `far_distance`, `combat_range`, `sniper` / `sniper_mode`, `shoot`, `wakeable`, `move_type`, `formation`, `commander`, `active`, `prior`) хранятся в таблице секций; несразрешённые цели правил и пропущенные секции не ломают таблицу.

### `gwe.logic` — состояние и команды

| Функция | Аргументы | Возвращает | Примечания |
|---|---|---|---|
| `gwe.logic.get_logic(id)` | неотрицательное целое (индекс агента) | `{id, scheme, section, switches}` или `nil` | `scheme` — имя схемы строкой; `section` — **числовой** индекс секции (не имя!); `switches` — переключений у агента. Неверный `id` — `nil` без ошибки |
| `gwe.logic.list()` | — | массив таблиц `{id, scheme, section, switches}` | по всем агентам последнего опубликованного снимка (1-based) |
| `gwe.logic.stats()` | — | `{tick, switches, arrivals, evaluated, agents, sections, selectors, rules}` | `tick` — тик снимка; `switches` — всего переключений схем; `arrivals` — достижений целей; `evaluated` — оценок агентов фазой селекторов (накопительно); `agents` — число агентов; `sections` — 1-based массив имён секций (`sections[section + 1]` — имя секции из `get_logic`); `selectors` и `rules` — сколько зарегистрировано Lua-селекторов и правил |
| `gwe.logic.set_scheme(id, scheme[, section])` | id агента, имя схемы, имя секции или `nil` | `bool` | ставит команду в очередь, хост применяет её на ближайшем тике; `false` — очередь переполнена (4096). `scheme` — непустая строка, иначе ошибка Lua; без `section` берётся секция схемы по умолчанию |
| `gwe.logic.switch_section(id, section)` | id агента, имя секции | `bool` | то же для конкретной секции (`camper@guard`); пустая/нестроковая секция — ошибка Lua |

`id` в `set_scheme` / `switch_section` — неотрицательное целое (или объект с числовым полем `.id`); иначе ошибка Lua `expected a non-negative integer entity id`. Неизвестные схемы, секции и id вне диапазона агентов хост молча пропускает.

### `gwe.ai` — свои селекторы и правила

| Функция | Аргументы | Возвращает | Примечания |
|---|---|---|---|
| `gwe.ai.register_selector(name, fn)` | имя (непустая строка), функция-предикат | `bool` | `fn(input) -> bool`; `true` — селектор зарегистрирован или обновлён; `false` — пустое имя или исчерпан лимит (64); нестроковое имя/не функция — ошибка Lua |
| `gwe.ai.bind_selector(from_section, selector, to_section)` | имя секции, имя селектора, имя секции | `bool` | правило: пока агент на `from_section`, при истинном `selector` перейти в `to_section`. `false` — селектор не зарегистрирован, в именах секций нет `@`, пустая строка или лимит (256); повтор правила не добавляет его; нестроковые аргументы — ошибка Lua |

В `fn(input)` приходит таблица: `id` — индекс агента, `tick`, `hp_pct` (0..100), `dist_to_goal` (горизонтальная дистанция до цели, м; у стоящего агента — бесконечность), `scheme` (имя схемы строкой), `section` (числовой индекс секции), `enemy_seen` (bool), `damaged` (bool — урон за последние 90 тиков). Истинным считается `true` или любое не-`false`/не-`nil` значение; ошибка Lua в предикате трактуется как `false`.

### Пример: селектор `low_health` и `scheme_switched`

```lua
local mod = { switches = 0 }

local function low_health(input)
  if type(input) ~= "table" then
    return false
  end
  return input.hp_pct ~= nil and input.hp_pct < 35
end

function mod.on_load()
  -- свой Lua-селектор и правило перехода: walker@default -> sleeper@wounded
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
      -- переключить агента 0 в схему sleeper (секция по умолчанию — sleeper@wounded)
      gwe.logic.set_scheme(0, "sleeper")
    end
  end)
end

return mod
```

### Ограничения `gwe.logic` и `gwe.ai`

- Lua работает на потоке VM, симуляция — на потоке хоста. `set_scheme` и `switch_section` только ставят команду в очередь (FIFO, не более 4096); хост применяет её на ближайшем тике и пропускает неизвестные схему/секцию/id. `get_logic`, `list` и `stats` читают последний опубликованный снимок (он обновляется раз в 8 тиков), поэтому могут отставать от текущего состояния.
- Селекторы и правила читаются хостом по счётчику версий; лимиты — 64 селектора и 256 правил. `bind_selector` требует, чтобы селектор был уже зарегистрирован и оба имени секций содержали `@`; существование секций в таблице логики не проверяется — правило на несуществующую секцию просто не сработает.
- Lua-правила проверяются только если встроенные правила секции не дали перехода. Предикат вызывается в бюджетной фазе селекторов: не более 64 вызовов на тик, результат кешируется на 32 тика на агента/селектор; без зарегистрированных селекторов фаза в Lua не заходит.
- `scheme_switched` шлётся на каждое переключение секции (по правилу или командой Lua), но не более 16 событий на тик; `entity` — индекс агента, `scheme` — имя схемы, `section` — имя секции строкой. Остальные переключения тика сверх бюджета событий не попадают.

## `gwe.alife` — отряды, террейны и офлайн-джобы

`gwe.alife.*` — сводка офлайн-мира ALife (отряды, онлайн/офлайн, смарт-террейны, производные джобы). Функции доступны всегда при открытом Lua-мосте (прелюдия ставится при открытии VM), в том числе без `--combat`: синхронизация выполняется в каждом Lua-тике (`run_lua_step`) и публикует снимок, только если он изменился. Без `--alife` офлайн-мир не строится — функции есть, но возвращают нули.

### `gwe.alife.squads()` и `gwe.alife.terrain_count()`

| Функция | Возвращает | Примечания |
|---|---|---|
| `gwe.alife.squads()` | таблицу | `total`, `online`, `offline` — отряды; `agents_online`, `agents_offline` — бойцы; `terrains`, `terrains_real`, `terrains_synthetic` — смарт-террейны; `purposes = {trade, rest, outpost, generic}`; `jobs = {idle, guard, patrol, sleep, trade}` — отряды по производным джобам |
| `gwe.alife.terrain_count()` | число | число зарегистрированных смарт-террейнов (то же, что `terrains`) |

Офлайн-мир включается `--alife`: число отрядов — `--alife-squads` (по умолчанию 200), шаг — раз в `--alife-rate` тиков (по умолчанию 60, то есть 1 Гц). Смарт-террейны берутся из данных уровня, при нехватке мест добавляются синтетические (`terrains_real` / `terrains_synthetic`); онлайн-пузырь радиусом 120 м вокруг центра агентов переводит отряды online/offline. Джобы отрядов: `idle`, `guard`, `patrol`, `sleep`, `trade`.

### Пример: сводка офлайн-мира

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

### Ограничения `gwe.alife`

- Сводка только для чтения: функции ничего не меняют в мире, а `squads()` каждый раз собирает новую таблицу из последнего снимка.
- Без `--alife` (или до первого шага ALife) все поля нулевые: `total = 0`, `terrains = 0`, `terrain_count() = 0`.
- Снимок обновляется в каждом Lua-тике даже без `--combat`, но сам офлайн-мир шагает раз в `--alife-rate` тиков, поэтому значения меняются с этой частотой.
- Джобы и назначения террейнов — производные оценки симуляции (по состоянию отряда и типу террейна), а не сохранённые данные сейва; между запусками с одним `--alife` и тем же seed они детерминированы.

## `gwe.trade` — торговля

`gwe.trade.*` — торговля актора с торговцами: список торговцев, цены, покупка и продажа, склад торговца и лимит переносимого веса. Торговцы читаются из конфигов при открытии Lua API (`configs/misc/trade/**`: `trader.ltx`, `trade_*.ltx`, профили `[buy_*]` / `[sell_*]`, `discounts.ltx`); без каталога `configs/` рынок пуст, и его можно наполнить из Lua через `register_trader`. Инвентарь, кошелёк и реестр предметов — те же, что у `gwe.inventory.*` и `gwe.items.*`. Семантика повторяет движковую (`xray-16/src/xrGame/trade2.cpp`): `buy` — актор покупает у торговца, `sell` — актор продаёт торговцу.

| Функция | Аргументы | Возвращает | Примечания |
|---|---|---|---|
| `gwe.trade.list_traders()` | — | массив id | id торговцев (строки, по алфавиту) |
| `gwe.trade.trader(id)` | id | таблица или `nil` | описание торговца (поля — в таблице ниже); нестроковый id — ошибка Lua |
| `gwe.trade.price(trader, item[, count[, side]])` | id торговца, секция предмета, количество (целое ≥ 1, по умолчанию 1), `"buy"` (по умолчанию) или `"sell"` | `{ok, trader, item, count, unit, total, side}` или `nil, err` | расчётная цена при состоянии предмета `1.0`: `unit` — за штуку, `total` — за `count`; регистр в `side` важен |
| `gwe.trade.buy(trader, item, count)` | id, секция, количество | чек или `nil, err` | покупка: предмет должен быть в `[sell_*]`-списке торговца и в наличии |
| `gwe.trade.sell(trader, item, count)` | id, секция, количество | чек или `nil, err` | продажа торговцу: предмет из `[buy_*]`-списка, состояние считается `1.0` |
| `gwe.trade.stock(trader, item)` | id, секция | число | остаток предмета у торговца; `0`, если его нет |
| `gwe.trade.max_weight()` | — | число | лимит переносимого веса, кг (по умолчанию `50`) |
| `gwe.trade.set_max_weight(kg)` | число | установленный лимит | ограничивается снизу нулём; нечисловое — ошибка Lua |
| `gwe.trade.register_trader(def)` | таблица | `true` или `nil, err` | синтетический торговец (заменяет одноимённого) вместе со складом |

Чек успешной покупки или продажи: `{ok, trader, item, count, unit_price, total, money, stock, weight}` — `unit_price` за штуку, `total` списано (покупка) или получено (продажа), `money` — баланс после сделки, `stock` — остаток предмета у торговца после сделки, `weight` — масса инвентаря после сделки, кг. Успешная сделка шлёт `money_changed {money}`.

Поля таблицы `gwe.trade.trader(id)`:

| Поле | Что это |
|---|---|
| `id`, `file` | id торговца (имя секции `[trader]` в нижнем регистре) и путь файла конфига относительно `configs/` |
| `buy_condition`, `sell_condition`, `buy_supplies`, `price_profile` | имена секций и значений из конфига (`nil`, если в конфиге их нет) |
| `condition_factor` | `buy_item_condition_factor`: минимальное состояние, при котором торговец принимает предмет (`0.3` в базовых конфигах) |
| `discounts` | массив имён секций скидок из списка `discounts` (префиксы `{= ...}` срезаны) |
| `discount_section`, `discount_buy`, `discount_sell` | выбранная безусловная секция скидки и её множители `buy` / `sell` (`1.0`, если скидки нет) |
| `buy`, `sell` | `{ [секция предмета] = ценовой коэффициент }` — белые списки `[buy_*]` (торговец покупает у актора) и `[sell_*]` (торговец продаёт актору) |
| `goods` | ассортимент `[supplies_*]`: массив `{section, count, probability, price, sell_price, stock}`, где `price` — цена покупки актором, `sell_price` — цена продажи актором при состоянии `1.0` |
| `stock` | массив `{section, count}` текущего склада |
| `max_weight` | текущий лимит переносимого веса, кг |

`register_trader(def)` принимает `{id, buy, sell, goods, condition_factor, discount_buy, discount_sell}`: `buy` и `sell` — `{секция = коэффициент}`, `goods` — `{секция = количество}`; обязателен только `id`, остальное по умолчанию — пустые списки, `condition_factor = 0.3`, `discount_buy = discount_sell = 1.0`. Склад нового торговца сеется из `goods`.

Цена считается как `cost * condition_factor(condition) * factor * discount`, где `condition_factor(condition) = (condition * 0.9 + 0.1) ^ 0.75` (при `1.0` — `1.0`), `factor` — коэффициент из белого списка торговца, `discount` — `discount_buy` для покупки и `discount_sell` для продажи; результат отбрасывается к целому и зажимается в `1..1_000_000`.

Порядок проверок `buy`: количество, торговец, определение предмета в реестре, белый список `sell`, наличие на складе, хватает ли денег, лимит веса (масса инвентаря плюс масса покупки не выше `max_weight`). Порядок проверок `sell`: количество, торговец, определение, сколько предметов есть в инвентаре, белый список `buy`, состояние не ниже `condition_factor`. Успех применяется целиком: покупка списывает деньги, кладёт предмет и уменьшает склад; продажа снимает предметы, начисляет деньги и увеличивает склад.

**Ошибки.** Доменные отказы возвращаются как `nil, err` с текстом движка, неудачный вызов не меняет ни инвентарь, ни кошелёк, ни склад торговца: `unknown trader '<id>'`, `unknown item '<секция>'`, `trader '<id>' does not sell '<секция>'`, `trader '<id>' does not buy '<секция>'`, `trader '<id>' has <N> of '<секция>', wanted <M>`, `not enough '<секция>': have <N>, wanted <M>`, `not enough money: need <N>, have <M>`, `too heavy: <W> kg > <M> kg`, `item condition <c> is below the accepted <m>`, `count must be positive`. Ошибки аргументов поднимает прелюдия через `error(...)`: `gwe.trade.buy: trader must be a non-empty string`, `gwe.trade.buy: count must be a positive integer`, `gwe.trade.price: count must be a positive integer`, `gwe.trade.price: side must be "buy" or "sell"`, `gwe.trade.trader: id must be a string`, `gwe.trade.set_max_weight: kg must be a number`, `gwe.trade.register_trader: expected a table`, `gwe.trade.register_trader: <buy|sell|goods> must be a table`; кривые ключи и значения в `buy`/`sell`/`goods` тоже дают ошибку Lua (`... keys must be item sections`, `... must be a number`, `... must be a non-negative integer`).

### Пример: торговля (trade_demo)

```lua
local mod = {}

function mod.trade()
  -- 1. Торговцы из конфигов.
  local traders = gwe.trade.list_traders()          -- { "trade_barman", ... }
  local barman = gwe.trade.trader("trade_barman")   -- { id, goods = {...}, stock = {...}, ... }

  -- 2. Цена: покупка и продажа.
  local price = assert(gwe.trade.price("trade_barman", "bread", 3))
  gwe.log(string.format("bread x3: unit=%d total=%d side=%s",
    price.unit, price.total, price.side))

  -- 3. Свой торговец (headless-запуск, тесты, добавка к конфигам).
  assert(gwe.trade.register_trader({
    id = "trade_demo_shop",
    buy = { bread = 0.5, medkit = 0.5 },   -- торговец покупает у актора
    sell = { bread = 1.0, medkit = 1.0 },  -- торговец продаёт актору
    goods = { bread = 5, medkit = 2 },     -- начальный склад
    condition_factor = 0.3,
    discount_buy = 1.0,
    discount_sell = 0.9,
  }))

  -- 4. Сделка: чек или nil, err; неудача ничего не меняет.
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

  -- 5. Отказы: склад, список торговца, неизвестный торговец, лимит веса.
  gwe.trade.buy("trade_demo_shop", "bread", 99)        -- out of stock
  gwe.trade.buy("trade_demo_shop", "wpn_pm_bas", 1)    -- not sold by this trader
  gwe.trade.buy("no_such_trader", "bread", 1)          -- unknown trader
  gwe.trade.set_max_weight(0.1)
  local heavy, heavy_err = gwe.trade.buy("trade_demo_shop", "bread", 1)  -- too heavy
  gwe.trade.set_max_weight(50)

  -- 6. Ошибка аргумента — ошибка Lua (ловится pcall).
  local ok, call_err = pcall(gwe.trade.buy, "trade_demo_shop", "bread", 0)
  gwe.log("count=0 -> " .. tostring(ok) .. " / " .. tostring(call_err))
end

return mod
```

### Ограничения `gwe.trade`

- Скриптовые фанкторы скидок (`{= heavy_pockets_functor_5} discount_...`) из Rust не вычисляются: из списка `discounts` берётся безусловная запись (первая без префикса `{=`, обычно `discount_0`), её множители `buy` / `sell` и идут в цену. Условные скидки (ранг, группировка, репутация) не учитываются; если безусловной записи нет — множители `1.0`.
- `probability` из `[supplies_*]` справочная: рынок сразу ставит весь `count` (детерминированно, без бросков).
- Продажа из Lua всегда считается по состоянию `1.0` (движковый `sell_with_condition` в Lua не открыт), при этом `condition_factor` торговца проверяется: продать предмет с худшим состоянием через Lua нельзя.
- Лимит веса `gwe.trade.max_weight()` — отдельный от `actor.state().max_weight` (экипировка): `buy` сравнивает массу инвентаря (`gwe.inventory.weight()`) с `gwe.trade.max_weight()`.
- Конфиги читаются при открытии Lua API (не лениво); без каталога `configs/` рынок пуст и `list_traders()` возвращает пустой массив.
- Прямого API склада (`set_stock` / `restock`) из Lua нет: склад меняют покупки, продажи и `register_trader`; повторная регистрация того же id заменяет торговца и заново сеет склад из `goods`.
- Состояние рынка живёт в памяти запуска: проданные и купленные предметы меняют склад до конца запуска, к конфигам он не возвращается.
- Событие `trade_started` пока не рассылается (см. «Именованные события движка»).
- Сделки сериализованы мьютексом (Lua и хост могут торговать из разных потоков); порядок блокировок — рынок, затем инвентарь. Запуск демо в headless: `gwe-headless --root <папка игры> --level factory --lua trade_demo --lua-events 200 --ticks 600 --agents 20`.

## `gwe.dialogs` — диалоги X-Ray

`gwe.dialogs.*` — графы диалогов X-Ray: каталог из XML (`configs/gameplay/dialogs*.xml`, `character_dialogs*.xml`, профили NPC `character_desc*.xml`), сессия диалога (текущая фраза, ответы, условия, действия), info-флаги актёра и хуки-предикаты и действия на Lua. Реальные данные GW: 87 XML-файлов, 841 диалог, 4445 фраз. База грузится лениво, при первом обращении к `gwe.dialogs.*` (57–62 мс — дольше, чем открытие API, поэтому не при `LuaApi::open`); измеренное время отдаёт `info().load_ms`. Отсутствующий или битый каталог даёт пустую базу с диагностиками, без падения.

| Функция | Аргументы | Возвращает | Примечания |
|---|---|---|---|
| `gwe.dialogs.list()` | — | массив id | все диалоги базы, по алфавиту |
| `gwe.dialogs.has(id)` | id | `bool` | есть ли диалог в базе |
| `gwe.dialogs.available(id[, profile])` | id, имя профиля NPC или `nil` | `true` или `false, reasons` | диалоговые условия (`precondition`, `has_info`, `dont_has_info`); с `profile` ещё и диалог должен быть в списке профиля (`start_dialog` / `actor_dialog`). `reasons` — массив меток (см. ниже) |
| `gwe.dialogs.open(id)` | id | таблица состояния или `nil, err` | начинает сессию; условия диалога не проверяет — сначала смотрите `available` |
| `gwe.dialogs.current()` | — | таблица состояния или `nil` | открытая сессия или `nil` |
| `gwe.dialogs.select(index)` | `index` из `replies[i].index` | таблица шага или `nil, err` | `index` — 0-based индекс ответа движка |
| `gwe.dialogs.close()` | — | `bool` | закрывает сессию; `true` — сессия была открыта |
| `gwe.dialogs.info()` | — | таблица | состояние сессии, счётчики базы, лог событий |
| `gwe.dialogs.set_info(id[, on])` | id, `bool` (по умолчанию `true`) | `bool` | включает или снимает info-флаг актёра (игровое состояние, живёт между сессиями) |
| `gwe.dialogs.has_info(id)` | id | `bool` | стоит ли info-флаг |
| `gwe.dialogs.register_predicate(name, fn)` | имя (`module.func`), функция | `bool` | колбэк для `<precondition>module.func` / `{=module.func}`; `false` — пустое имя или исчерпан лимит (128) |
| `gwe.dialogs.register_action(name, fn)` | имя, функция | `bool` | колбэк для `<action>module.func`; лимит 128 |

Таблица состояния (`open`, `current`):

| Поле | Что это |
|---|---|
| `ok` | `true` — только у `open` |
| `id` | id диалога |
| `phrase` | id текущей фразы (`"0"` у стартовой) |
| `text` | `<text>` фразы: ключ локализации или литерал (локализует `gwe.loc`) |
| `script_text` | `<script_text>` фразы или `nil` (не исполняется) |
| `caption` | `<caption>` диалога или `nil` |
| `finished`, `finish_reason` | завершена ли сессия и почему: `no_replies`, `no_available_replies`, `step_limit`, `jump:<диалог>` |
| `replies` | массив ответов текущей фразы (см. ниже) |
| `actions` | только у `open` и `select`: действия, вызванные движком, — `{name, args, ok}`; у `select` заполнены лишь `name` и `ok` |
| `events` | только у `open` и `select`: строки лога, добавленные вызовом |

Ответ `replies[i]`: `index` (0-based, его и передают в `select`), `phrase` (id фразы-цели), `to_dialog` (id диалога при переходе), `text`, `script_text`, `is_final`, `is_dummy` (у фразы нет ни `text`, ни `script_text`), `available`, `reason` (первая не сработавшая метка условия или `nil`) и `blocked_by` (массив всех не сработавших меток).

Таблица шага (`select`): `ok`, `index`, `phrase`, `text`, `script_text`, `jump_to` (id диалога при междиалоговом переходе), `finished`, `finish_reason`, `actions`, `events`, `snapshot` (таблица состояния после шага; `nil` при переходе в другой диалог).

Поля `gwe.dialogs.info()`: `loaded` (всегда `true`), `load_ms`, `dialogs`, `phrases`, `replies` (число связей `next` в базе), `errors_total` (ошибки разбора XML), `money`, `relation`, `infos`, `facts`, `predicates`, `actions` (зарегистрированные имена хуков), `events` (строки лога сессии), `dialog`, `phrase`, `steps`, `finished`, `finish_reason` и `errors` (ошибки Lua-хуков, копятся с последнего `open`).

Метки причин (в `reasons`, `reason` и `blocked_by`): `unknown_dialog:<id>`, `profile_unknown:<профиль>`, `profile_no_dialog:<профиль>`, `has_info:<id>`, `dont_has_info:<id>`, `predicate_false:<module.func>`, `predicate_unknown:<module.func>`, `expr_false:<выражение>`, `expr_unknown:<имя>`, `missing_phrase:<id>`.

Движок понимает и встроенные условия и действия X-Ray: условия `{actor_has_info(id)}`, `{actor_has_item(section[, count])}`, `{actor_has_money(amount)}`, `{actor_relation_ge(value)}`, `{actor_faction_is(id)}`, `{actor_has_fact(name)}`; действия `{actor_give_item}`, `{actor_take_item}`, `{actor_add_money}`, `{actor_take_money}`, `{actor_give_info}`, `{actor_disable_info}`, `{actor_set_fact}`, `{actor_change_relation}`, а также теги `<give_info>` / `<disable_info>` у диалога и фраз. Деньги и предметы берутся из общего инвентаря (`gwe.inventory.money()` / `count`), info-флаги — те же, что у `gwe.dialogs.has_info`. От циклов сессия защищена: не больше 512 сказанных фраз (`step_limit`).

### Хуки на Lua: предикаты и действия

Rust-натив не может вызвать Lua (поток VM занят), поэтому прелюдия сама собирает результаты предикатов до вызова натива: внутренняя `_predicts(id)` отдаёт все пары `(name, args)` графа диалога (диалог, фразы, `next cond`), прелюдия вызывает зарегистрированную функцию для каждой с контекстом `{name, args, dialog, phrase, money, relation, faction, infos, facts}` и передаёт результаты нативу. Ключ результата — `name`, а для вызова с аргументами — `name(a,b)`.

- Ошибка Lua в предикате изолируется `pcall`: предикат считается `false`, текст ошибки попадает в `info().errors` (`predicate <имя>: ...`).
- Незарегистрированный предикат даёт ложное условие `predicate_unknown:<имя>`; незарегистрированное действие попадает в лог с `ok = false`.
- Действие исполняется после возврата натива: `open` и `select` отдают `actions` (имя, аргументы, `ok`), и прелюдия сразу вызывает функции; ошибка действия — в `info().errors` (`action <имя>: ...`). У `select` аргументы действия не передаются (`args = {}`).
- В контексте `money` — баланс общего кошелька (`gwe.inventory.money()`), `infos` и `facts` — текущие наборы актёра, `relation` по умолчанию `0`, `faction` — `nil`, пока его не задал хост; из Lua `relation`, `faction` и `facts` не меняются (facts меняют только встроенные действия диалога).

### Пример: ветка диалога (dialogs_demo)

```lua
local mod = { action_hook_calls = 0 }
local DIALOG = "bar_arena_man_job"   -- диалог менеджера арены Бара

function mod.walk()
  -- 1. Хуки: диалог арены вызывает скриптовое действие при старте боя.
  gwe.dialogs.register_action("dialogs.break_dialog", function(ctx)
    -- ctx = { name, args, dialog, phrase, money, relation, faction, infos, facts }
    mod.action_hook_calls = mod.action_hook_calls + 1
  end)
  gwe.dialogs.register_predicate("dialogs_demo.always_false", function(ctx)
    return false
  end)

  -- 2. Каталог (база парсится на этом первом вызове).
  local ids = gwe.dialogs.list()
  local info = gwe.dialogs.info()
  gwe.log(string.format("%d dialog(s), %d dialogs / %d phrases in db, load %.2f ms",
    #ids, info.dialogs, info.phrases, info.load_ms))

  -- 3. Доступность: у настоящего диалога причин нет, у чужого id — есть.
  local ok, reasons = gwe.dialogs.available(DIALOG)
  local bad, bad_reasons = gwe.dialogs.available("no_such_dialog")
  gwe.log(string.format("available(%s)=%s; available(no_such_dialog)=%s reason=%s",
    DIALOG, tostring(ok), tostring(bad), tostring(bad_reasons and bad_reasons[1])))

  -- 4. Открыть: фраза 0 с восемью ответами, из них один доступен.
  local state, err = gwe.dialogs.open(DIALOG)
  if not state then
    gwe.log("open failed: " .. tostring(err))
    return
  end
  for _, reply in ipairs(state.replies) do
    gwe.log(string.format("reply[%d] '%s' available=%s reason=%s",
      reply.index, gwe.loc(reply.text), tostring(reply.available), tostring(reply.reason)))
  end

  -- 5. Запертый ответ: nil, err, состояние остаётся на фразе 0.
  local bad_select, bad_err = gwe.dialogs.select(state.replies[2].index)
  gwe.log(string.format("select(locked) -> %s, err='%s'; phrase=%s",
    tostring(bad_select), tostring(bad_err), gwe.dialogs.current().phrase))

  -- 6. Доступный ответ -> фраза 11 («Я готов.» / «Я не готов.»).
  local step = assert(gwe.dialogs.select(state.replies[1].index))
  gwe.log(string.format("select(0) -> phrase '%s' '%s' finished=%s",
    step.phrase, gwe.loc(step.text), tostring(step.finished)))

  -- 7. «Я готов.» -> фраза 111: info-флаги и действие dialogs.break_dialog.
  local last = assert(gwe.dialogs.select(gwe.dialogs.current().replies[1].index))
  gwe.log(string.format("phrase '%s' finished=%s reason=%s fight_1=%s hook_calls=%d",
    last.phrase, tostring(last.finished), tostring(last.finish_reason),
    tostring(gwe.dialogs.has_info("bar_arena_fight_1")), mod.action_hook_calls))

  -- 8. Лог сессии и закрытие.
  local done = gwe.dialogs.info()
  gwe.log(table.concat(done.events, " | "))
  gwe.log("close()=" .. tostring(gwe.dialogs.close()))
end

return mod
```

### Ограничения `gwe.dialogs`

- Динамические диалоги (`<init_func>`, около 100 в базе GW, например `hello_dialog`, `dm_universal_dialog`) не исполняются: фразы строит скрипт, статической фразы `"0"` у базы нет, поэтому `open` возвращает `nil, err` `dialog '<id>' has no start phrase '0'`.
- `<script_text>` (`dialog_manager.create_bye_phrase` и подобные) не исполняется — значение только отдаётся в `script_text`.
- Тексты диалогов локализуются по таблице строк (`gwe.loc`); если ключа нет в `text/rus`, показывается сам ключ. В реальных данных GW около 39 % фраз без перевода в `text/rus` (1573 из 4101).
- `open(id)` не проверяет диалоговые условия (как и движок) — доступность смотрите через `available(id[, profile])`.
- `available`, `open` и `select` пересчитывают предикаты по всему графу диалога на каждый вызов; при разных аргументах ключ — `name(a,b)`, при отсутствии — `name`.
- Реестры хуков свои (не `gwe.ai`), с лимитами 128 предикатов и 128 действий; хук привязан к модулю-владельцу (`__gwe_module`) и снимается при выгрузке или перезагрузке модуля (как подписки `gwe.events`); неудачная перезагрузка откатывает добавленные в ней хуки.
- Активная сессия одна на движок: `open` заменяет прежнюю; `select` после завершения сессии даёт `nil, err` `dialog session already finished`, `select` с индексом вне диапазона — `reply index <N> is out of range (0..<M>)`.
- Ошибки аргументов поднимает прелюдия (`gwe.dialogs.has: dialog id must be a non-empty string`, `gwe.dialogs.select: index must be a non-negative integer`, `gwe.dialogs.register_predicate: predicate must be a function`, `gwe.dialogs.set_info: on must be a boolean`); доменные отказы — `nil, err` (`unknown dialog '<id>'`, `dialog '<id>' has no start phrase '0'`, `dialog '<id>' has no phrase '<id>'`, `reply <N> ('<фраза>') is not available: ...`, `dialog session already finished`).
- Список `events` — диагностический формат строк (`started:`, `phrase:`, `info:`, `action:`, `builtin:`, `condition:`, `jump:`, `finished:`, `diag:`), публичным контрактом он не является.
- Окно диалога в приложении: `gwe.exe --root <папка игры> --level factory --play --dialog bar_arena_man_job` (панель диалога в UI-проходе; с `--ui-lua` UI-проход идёт в режиме наложения) и `--dialog-profile <профиль>` — дополнительно проверить, что диалог предложен профилю NPC (требует `--dialog`); у чужого профиля причина `profile_no_dialog:<id>`, у неизвестного — `profile_unknown:<id>`. Строки самой панели (`Choose`, `Close`, `[locked]`, `(final)`) английские: локализации `gwe-ui` в проекте нет. Запуск демо в headless: `gwe-headless --root <папка игры> --level factory --lua dialogs_demo --lua-events 200 --ticks 120 --agents 20`.

## `gwe.cvars` — настройки движка (CVars)

Реестр cvar'ов движка (`gwe-core::cvars`): типизированные значения с диапазонами и флагами (`archive` — пишется в `appdata/gwe_settings.ltx`, `cheat`, `runtime`, `hidden`). Моды могут читать и менять настройки в рантайме; подсистемы применяют изменения по `revision()`.

* `gwe.cvars.get(name)` → строка значения | `nil, err` (`unknown cvar '<name>'`).
* `gwe.cvars.set(name, value)` → `true` | `nil, err`; `value` — строка или число/boolean (приводится к строке), проверяются тип, диапазон и enum-значения; ошибка: `bad value for <name> (expected <тип/диапазон>): '<value>'`.
* `gwe.cvars.list([filter])` → массив таблиц `{ name, value, default, kind, help, archive, cheat, runtime, hidden }`; `filter` — подстрока имени без учёта регистра; скрытые (`hidden`) видны только при заданном фильтре.
* `gwe.cvars.reset(name)` / `gwe.cvars.reset("all")` → `true` | `nil, err`; сбрасывает значение к умолчанию и снимает CLI-лок; без аргумента — все cvar'ы.

Встроенные cvar'ы (`register_engine_cvars`, 33): рендер — `r_deferred`, `r_shadows`, `r_shadow_res`, `r_tonemap` (`none|reinhard|aces|xray`), `r_exposure`, `r_vsync`, `r_water`, `r_clouds`, `r_cloud_shadow`, `r_cloud_density`, `r_cloud_opacity`, `r_rain`, `r_sky`, `r_pbr`, `r_hdr`, `r_view_far`, `r_cull`, `r_portal_cull`, `r_statics`, `r_fixed_time`, `r_weather`, `r_weather_hour`, `r_shader_cache`, `r_shader_dir`, `r_sync_shaders`; игра/сим — `g_sim_agents`, `g_fixed_time`; ввод — `in_sensitivity`; звук — `snd_enabled`, `snd_volume`; сеть — `net_port`, `net_max_clients`; консоль — `con_open`, `con_height`, `con_font_scale`.

Значения из командной строки (`--cvar name=value` и маппинг остальных флагов) «залочены» на сеанс: архив `appdata/gwe_settings.ltx` их не перезаписывает (приоритет CLI > файл > умолчание), `gwe.cvars.reset` лок снимает.

### Ограничения `gwe.cvars`

- Секция доступна, когда движок создан с реестром (`LuaApiConfig::with_cvars`); в `gwe-headless` создаётся собственный реестр по умолчанию.
- `set` меняет значение в реестре сразу; применение к подсистемам (рендерер, симуляция, звук) выполняет приложение по `revision()` — часть cvar'ов пока только хранится и будет подключена по мере переноса подсистем.
- Изменения `cheat`-cvar'ов по сети не синхронизируются (локальные настройки клиента/хоста).
