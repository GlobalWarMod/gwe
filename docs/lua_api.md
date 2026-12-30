# GWE Lua API (движок GlobalWar Engine)

Документация Lua API движка **GWE (GlobalWar Engine, Rust)**. Ведётся только в этом репозитории;
вики мода на xray-16 (gw-site) сюда не входит и её разделам (`addons.*`) соответствия нет.
Материал перенесён из gw-site (волны 13–19: gwe.input, gwe.items/gwe.inventory/gwe.actor/gwe.events,
gwe.classes, gwe.logic/gwe.ai, gwe.alife, gwe.trade, экипировка/апгрейды, gwe.dialogs).

Английская версия: [lua_api.en.md](lua_api.en.md).

## Состав API и покрытие

Сверка с исходниками: какие таблицы и глобалы реально зарегистрированы в Lua-машине GWE и где они объявлены. Всё, что ниже, проверено по коду (`register_fn` и Lua-прелюдии), а не по планам.

| Таблица / глобал | Что даёт | Исходник | Раздел |
|---|---|---|---|
| `gwe` (ядро) | `version`, `log`, `tick`, `time`, `command`, `loc*`, `entity*`, `vector`, `on` / `off` | `crates/gwe-lua-api/src/api.rs`, `command.rs`, `world.rs` | «Ядро: таблица `gwe`, глобалы и юзердата» |
| `on`, `off`, `Vector`, `vector`, `Entity`, `class` | глобалы адаптера: подписки, юзердата, классы | `crates/gwe-script-lua/src/{vm,init,types}.rs` | там же и «`gwe.classes`» |
| `gwe.input` | действия, привязки, захват клавиш | `input/{prelude,natives}.rs` | «`gwe.input`» |
| `gwe.items`, `gwe.inventory`, `gwe.actor`, `gwe.events` | предметы, инвентарь и кошелёк, состояние игрока, экипировка, именованные события | `gameplay/{items,inventory,actor,equipment,events}.rs` | «`gwe.items`, `gwe.inventory`, `gwe.actor`, `gwe.events`» |
| `gwe.classes` | классы X-Ray, диспетчер, фабрика объектов | `classes/{prelude,natives,mod}.rs` | «`gwe.classes`» |
| `gwe.logic`, `gwe.ai` | схемы поведения, селекторы и правила | `logic/mod.rs` | «`gwe.logic`, `gwe.ai`» |
| `gwe.alife` | сводка офлайн-мира | `crates/gwe-sim/src/lua_bridge.rs` | «`gwe.alife`» |
| `gwe.trade` | торговцы, цены, сделки | `trade/mod.rs` | «`gwe.trade`» |
| `gwe.dialogs` | диалоги, info-флаги, хуки | `dialogs/mod.rs` | «`gwe.dialogs`» |
| `gwe.cvars` | настройки движка (CVars) | `cvars.rs` | «`gwe.cvars`» |
| `gwe.save` | сохранение/загрузка Lua-состояния через хуки и бинарный IO (ядро; вызов хуков движком при save/load ещё подключается) | `save/mod.rs`, `save/io.rs` | «`gwe.save`» |
| `gwe.ui` | декларативные экраны, колбэки, темы | `ui/{prelude,natives,props,mod}.rs` | «`gwe.ui`» |
| `gwe.net` | сеть: роль, пиры, статистика, RPC (`rpc`/`rpc_to`/`on_rpc`) и именованные сетевые события | `net.rs` | «`gwe.net` — сеть» |
| `gwe.level` | имя текущего уровня: `gwe.level.name()` (задаётся хостом) | `api.rs`, `scripts.rs` | «`gwe.level` — имя текущего уровня» |
| `gwe.script` | хранилище записей скриптов (`db.storage`): индекс, зеркало белого списка полей, `store_*` / `field_*` | `script_store.rs`, `db_compat.rs`, `db_lua_a.rs`, `db_lua_b.rs` | «`gwe.script` — хранилище записей скриптов (зеркало `db.storage`)» |
| `package`, `require`, `dofile`, `loadfile`, `io` | VFS-загрузчик X-Ray-скриптов: `gamedata/scripts/<name>.script`/`.lua`, а по манифесту раскладки `scripts/gwe_layout.txt` — `scripts/<name>/main.lua`, `require`, `io` (запись только в `appdata/...`) | `gwe-script-lua/src/{loader,loader_lua,fs}.rs` | «Загрузчик скриптов и X-Ray-совместимость», `docs/scripting.md` |
| нет | `gwe.weather`, `gwe.configs`, `gwe.world`, `gwe.hud`, X-Ray-callbacks | — | «Чего в Lua API ещё нет» |

## `gwe.input` — действия и привязки

`gwe` — таблица Lua API движка GWE (GlobalWar Engine, Rust; LuaJIT-виртуальная машина `gwe-lua-api`). `gwe.input.*` читает и меняет **живую** раскладку действий: переназначение из Lua сразу действует в приложении, а сама раскладка сохраняется в `<root>/appdata/controls.ltx`.

Действия — 24 именованных действия движка (`move_forward`, `move_back`, `move_left`, `move_right`, `jump`, `sprint`, `crouch`, `interact`, `use`, `aim`, `fire`, `reload`, `inventory`, `pause`, `ui_accept`, `ui_cancel`, `ui_up`, `ui_down`, `ui_left`, `ui_right`, `ui_tab`, `ui_back_tab`, `quick_save`, `quick_load`); имя действия не чувствительно к регистру, `_` и `-`. Контексты — `gameplay` (управление в игре) и `menu` (меню и UI): одно имя клавиши может быть занято разными действиями в разных контекстах (`Escape` — `pause` в игре, `ui_cancel` в меню). У действия в каждом контексте свой список слотов: `0` — основное, `1` — дополнительное, дальше — добавленные; у слота есть приоритет (больше — раньше, при равном — по порядку действий в движке).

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

Встроенная раскладка (`gwe.input.reset()`): `gameplay` — `W`/`S`/`A`/`D` и стрелки — `move_*`, `Space` — `jump`, `ShiftLeft`/`ShiftRight` — `sprint`, `ControlLeft`/`KeyC` — `crouch`, `KeyE` — `interact` (приоритет 10) и `use` (0), `Mouse1` — `aim`, `Mouse0` — `fire`, `KeyR` — `reload`, `KeyI`/`Tab` — `inventory`, `Escape` — `pause`, `F5` — `quick_save`, `F9` — `quick_load` (слот `quick`, план 44D); `menu` — `Enter`/`NumpadEnter` — `ui_accept`, `Escape` — `ui_cancel` (10) и `pause` (0), стрелки и `W`/`S`/`A`/`D` — `ui_up`/`ui_down`/`ui_left`/`ui_right`, `Tab` — `ui_tab`, `Shift+Tab` — `ui_back_tab`.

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
| `gwe.actor.change_hp(delta)` | число | новое здоровье | приращение (X-Ray `ChangeHealth`): плюс лечит, минус ранит; ограничивается `0..max_hp` |
| `gwe.actor.change_stamina(delta)` | число | новая стамина | приращение (X-Ray `ChangePower`); ограничивается `0..max_stamina` |
| `gwe.actor.set_ammo(n)` | целое ≥ 0 | установленные патроны | ограничивается `max_ammo`; нецелое или отрицательное — ошибка Lua |
| `gwe.actor.reload_ammo()` | — | патроны | `ammo = max_ammo` |
| `gwe.actor.set_money(n)` | число | новый баланс или `nil, err` | пишет в общий кошелёк и шлёт `money_changed {money}` |

Нечисловой аргумент у `apply_damage`, `heal`, `set_hp`, `set_stamina`, `change_hp`, `change_stamina` и нецелый/отрицательный у `set_ammo` — ошибка Lua (`gwe.actor.<функция>: expected ...`).

### Экипировка, апгрейды и статы (`gwe.actor.*`)

Слоты, надетые предметы, апгрейды и производные характеристики ведёт слой экипировки (`gwe-items::EquipmentState`): слоты предметов и каталог апгрейдов строятся из конфигов (`configs/misc/outfit/**`, `misc/outfit_upgrades/**`, `misc/upgrade_infos/**`) при первом обращении к `gwe.actor.equip*` (лениво, один раз на сеанс, общий разбор с `gwe.trade.*`). Надетые предметы уходят из общего инвентаря: `equip` вынимает один предмет, `unequip` возвращает его обратно.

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

- VM сохраняет владельца и поколение при вложенных вызовах. Запись в `__gwe_module` не меняет владельца. `gwe.events.off(name)` снимает только подписки вызывающего модуля.
- Ошибка в теле модуля, `on_load` или `on_unload` сохраняет прежние регистрации и их порядок. Неудачную первую загрузку можно сразу повторить. При успешной замене снимаются старые обработчики, команды в очереди, исходящие RPC и таймеры симуляции. События из очереди получают обработчики, активные на момент доставки.
- Запись файлов и прямые изменения игрового мира или общих таблиц Lua выполняйте вне хуков регистрации. Транзакция регистрации не откатывает эти действия.
- События синхронные: `emit` и события из Lua (`money_changed`, `player_damaged`) рассылаются сразу в момент вызова, `item_picked` приходит из кадра приложения.

### Именованные события движка

Кроме событий приложения из таблицы выше (`item_picked`, `player_damaged`, `money_changed`), движок рассылает через `gwe.events.on(name, fn)` именованные события симуляции. Поля приходят таблицей, подписка и отписка — те же (владелец-модуль, изоляция ошибок `pcall`).

| Событие | Когда | Поля |
|---|---|---|
| `hit` | выстрел попал (успешный бросок попадания, `--combat`) | `attacker`, `victim` — индексы агентов; `damage` — нанесённый урон |
| `actor_damaged` | Устаревшее событие. Урон NPC 0 больше его не вызывает. Для `gwe.actor.apply_damage` используйте `player_damaged`. | — |
| `death` | Погиб NPC | `entity`, `killer` |
| `hear` | выстрел как шумовое событие (`--combat`, до 8 обработанных за тик) | `source` — стрелявший, `radius` — радиус слышимости (60 м), `x`, `y`, `z` — позиция стрелка |
| `squad_alert` | член отряда ранен или убит (`--combat`); шлётся, только если оповещён хотя бы один союзник (живой, без цели, в радиусе 40 м) | `squad` — id отряда ALife или `0`; `members` — сколько союзников оповещено; `x`, `y`, `z` — позиция жертвы |
| `trade_started` | зарезервировано на волну 19: вариант и имя события есть, но симуляция его пока не шлёт | `trader`, `actor` |
| `scheme_switched` | агент сменил схему/секцию логики (по правилу секции или командой `gwe.logic.set_scheme` / `switch_section`) | `entity` — индекс агента, `scheme` — имя схемы, `section` — имя секции строкой |

Ограничения:

- `death` и `scheme_switched` проходят отдельной очередью даже при `--lua-events 0`. В обоих событиях есть `epoch`, `tick` доставки, `sequence`, `entity_id`, `generation`, `event_id` и `source` (`npc`, `unknown` или `logic`). Для источника NPC есть `source_id` и `source_generation`. Идентификатор события имеет смысл в рамках данного запуска мира.
- Если слот сменил поколение, старая смена секции отбрасывается, а смерть сохраняет `entity_id` и получает `entity = nil`. При неизвестном или устаревшем источнике `killer = nil`.
- `--lua-events` (по умолчанию 200) ограничивает уведомления и таймеры. Таймеры с одинаковым сроком обслуживаются в порядке создания. Просроченный повтор не создаёт серию вызовов. У `hear` и `squad_alert` остаётся предел 8 обработанных событий каждого вида за тик.

`gwe.events.on` — это только именованные события игры (произвольная таблица полей). События адаптера (`sim_tick`, `goal_reached`, `entity_moved`, `damage`, `timer` с полями `{name, subject, int, number, text}`) приходят через `gwe.on` и глобал `on` — см. «Ядро: таблица `gwe`, глобалы и юзердата».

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

Опции `spawn_all`: `all` (`true` — `spawns/all.spawn`), `level` (`levels/<level>/level.spawn`), `path` (путь к файлу; формат по имени: `level.spawn` — level, иначе all), `limit` (неотрицательное целое: больше нуля — взять только первые N объектов, `0` — без ограничения). Без `level` и `path` читается `all.spawn`. Корень разрешается по тем же правилам, что `GameDataRoot`: корень игры и сама папка `gamedata` дают один каталог `gamedata` (без удвоенного сегмента `gamedata`), файл ищется как `<gamedata>/spawns/all.spawn` или `<gamedata>/levels/<level>/level.spawn`. Явный `path` задаётся относительно `gamedata` или абсолютным внутри него; `..` и выход за пределы `gamedata` запрещены. Неверный тип опций (не таблица, не булев `all`, отрицательный/нецелый `limit`), недопустимое имя уровня или пути, отсутствие файла — `nil, err`.

Порядок разрешения класса объекта по секции:

1. правило Lua — точное `set_section_class`, иначе самый длинный совпавший `set_section_prefix` (без учёта регистра);
2. база конфигов `gwe-configs`: `class = <текст>` секции (с учётом наследования LTX) → класс реестра `gwe-classes` и числовой `class_id` (FNV-хеш текста);
3. ключ класса → script-класс: `register` (по имени, CLSID-тексту или числу), затем `script_class` по умолчанию реестра, затем Lua-класс с тем же именем.

Конфиги загружаются лениво при первом `spawn_all`; корень без `configs/` даёт пустую базу, и шаг 2 пропускается.

Поля таблицы статистики `spawn_all`:

| Поле | Что это |
|---|---|
| `source` | путь к прочитанному файлу |
| `source_root` | разрешённый каталог `gamedata`, из которого выбран файл |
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
- При перезагрузке `on_unload` и `on_unregister` старой версии видят её методы. При откате объекты новой версии вызывают её `on_unregister`. Если в VM включены лимиты на вызов, каждый такой финализатор получает отдельный лимит. Превышение лимита у одного объекта не мешает очистить остальные.
- `spawn_all` читает файл на рабочем потоке (не на потоке VM): контейнер сканируется потоково через фиксированный буфер, разбирается только запрошенный диапазон `limit`, а разобранный префикс кешируется на поколение содержимого файла (путь, формат, размер, время изменения). Ограничения до выделения памяти: файл до 512 МБ, 131 072 записи, строки `section`/`name` до 512 байт, до 32 768 объектов в ответе (с предупреждением), ограниченный объём предупреждений; отмена, превышение бюджета времени (3 с) или ошибка разбора освобождают пакет целиком. Это разовая операция, а не путь на каждый кадр; ~96-МБ граф уровня игры не читается. `source_total` для `level.spawn` требует первого прохода по заголовкам записей, для `all.spawn` берётся объявленное число вершин (расхождение с потоком — предупреждение и уточнение при полном чтении).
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
- Lua-правила проверяются только если встроенные правила секции не дали перехода. Предикат вызывается в бюджетной фазе селекторов: не более 64 вызовов на тик; результат кешируется на 32 тика в пределах одной активации секции, поколения агента и версии набора селекторов/правил (смена секции через `switch_to`/`LogicCommand`, `respawn` и повторная регистрация селектора под тем же именем сразу сбрасывают кеш; `false` на тике 0 — валидный результат); без зарегистрированных селекторов фаза в Lua не заходит.
- `scheme_switched` передаёт `entity`, `scheme` и `section` для подтверждённой смены секции. Старый предел в 16 событий снят.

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

`gwe.trade.*` — торговля актора с торговцами: список торговцев, цены, покупка и продажа, склад торговца и лимит переносимого веса. Торговцы читаются из конфигов при первом обращении к `gwe.trade.*` (лениво, один раз на сеанс; `configs/misc/trade/**`: `trader.ltx`, `trade_*.ltx`, профили `[buy_*]` / `[sell_*]`, `discounts.ltx`); без каталога `configs/` рынок пуст, и его можно наполнить из Lua через `register_trader`. Инвентарь, кошелёк и реестр предметов — те же, что у `gwe.inventory.*` и `gwe.items.*`. Семантика повторяет движковую (`xray-16/src/xrGame/trade2.cpp`): `buy` — актор покупает у торговца, `sell` — актор продаёт торговцу.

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
- Конфиги разбираются лениво, при первом вызове `gwe.trade.*` (общий разбор с экипировкой, один раз на сеанс); без каталога `configs/` рынок пуст и `list_traders()` возвращает пустой массив.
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
| `gwe.dialogs.open(id[, speaker])` | id, необязательный числовой ID сущности WorldView | таблица состояния или `nil, err` | Сначала вызвать `available`. Привязанная сессия теряет силу при удалении NPC или замене мира. |
| `gwe.dialogs.current()` | — | таблица состояния или `nil` | открытая сессия или `nil` |
| `gwe.dialogs.select(index[, revision])` | индекс с нуля и ревизия показа | таблица шага или `nil, err` | Для отложенных команд передавать ревизию показа. Без неё выбор относится к текущей сессии. |
| `gwe.dialogs.close()` | — | `bool` | закрывает сессию; `true` — сессия была открыта |
| `gwe.dialogs.info()` | — | таблица | состояние сессии, счётчики базы, лог событий |
| `gwe.dialogs.set_info(id[, on])` | id, `bool` (по умолчанию `true`) | `bool` | включает или снимает info-флаг актёра (игровое состояние, живёт между сессиями) |
| `gwe.dialogs.has_info(id)` | id | `bool` | стоит ли info-флаг |
| `gwe.dialogs.register_predicate(name, fn)` | имя (`module.func`), функция | `bool` | колбэк для `<precondition>module.func` / `{=module.func}`; `false` — пустое имя или исчерпан лимит (128) |
| `gwe.dialogs.register_action(name, fn)` | имя, функция | `bool` | колбэк для `<action>module.func`; лимит 128 |

Предикат не может открыть, закрыть или продвинуть разговор. Встроенные списания, выдача и флаги фиксируются вместе. Lua-действия вызываются после успеха. Загрузка сохраняет заработанный прогресс и закрывает сессию, привязанную к живому NPC.

Таблица состояния (`open`, `current`):

| Поле | Что это |
|---|---|
| `revision` | Уникальная ревизия показа. Получать заново после шага или загрузки. |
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
- Реестры хуков свои (не `gwe.ai`), с лимитами 128 предикатов и 128 действий; хук привязан к модулю-владельцу и снимается при выгрузке или перезагрузке модуля (как подписки `gwe.events`); неудачная перезагрузка откатывает добавленные в ней хуки.
- Активная сессия одна на движок: `open` заменяет прежнюю; `select` после завершения сессии даёт `nil, err` `dialog session already finished`, `select` с индексом вне диапазона — `reply index <N> is out of range (0..<M>)`.
- Ошибки аргументов поднимает прелюдия (`gwe.dialogs.has: dialog id must be a non-empty string`, `gwe.dialogs.select: index must be a non-negative integer`, `gwe.dialogs.register_predicate: predicate must be a function`, `gwe.dialogs.set_info: on must be a boolean`); доменные отказы — `nil, err` (`unknown dialog '<id>'`, `dialog '<id>' has no start phrase '0'`, `dialog '<id>' has no phrase '<id>'`, `reply <N> ('<фраза>') is not available: ...`, `dialog session already finished`).
- Список `events` — диагностический формат строк (`started:`, `phrase:`, `info:`, `action:`, `builtin:`, `condition:`, `jump:`, `finished:`, `diag:`), публичным контрактом он не является.
- Окно диалога в приложении: `gwe.exe --root <папка игры> --level factory --play --dialog bar_arena_man_job` (панель диалога в UI-проходе; с `--ui-lua` UI-проход идёт в режиме наложения) и `--dialog-profile <профиль>` — дополнительно проверить, что диалог предложен профилю NPC (требует `--dialog`); у чужого профиля причина `profile_no_dialog:<id>`, у неизвестного — `profile_unknown:<id>`. Строки самой панели (`Choose`, `Close`, `[locked]`, `(final)`) английские: локализации `gwe-ui` в проекте нет. Запуск демо в headless: `gwe-headless --root <папка игры> --level factory --lua dialogs_demo --lua-events 200 --ticks 120 --agents 20`.

## `gwe.quests` — задания

| Вызов | Результат |
|---|---|
| `accept(id, level, target, kind, condition[, reward[, duration_ms]])` | Принимает задание. Условие `info` проверяет инфопорцию, `item` требует одну единицу предмета. Награда по умолчанию равна нулю. |
| `catalog()` | Возвращает отсортированные секции `configs/misc/task_manager.ltx` с учётом включений. Поле `supported` отмечает секции с одним условием `{+info} complete`, которые можно принять через `accept_catalog`. |
| `accept_catalog(id, level, target[, duration_ms])` | Принимает поддерживаемое задание из каталога. Уровень и маркер передаёт вызывающий скрипт. |
| `turn_in(id)` | Завершает готовое задание, списывает предмет при необходимости и выдаёт награду одной операцией. |
| `cancel(id)` | Отменяет активное задание. |
| `journal()` | Возвращает стадии, готовность и маркеры активных заданий. Для записей каталога доступен ключ `title`. |

Положительная длительность задаётся в игровых миллисекундах. Срок вычисляется по текущим часам кампании и сохраняется с заданием. В журнале `deadline_ms` содержит абсолютный срок как десятичную строку. На границе срока задание переходит в `expired`. Без опубликованного времени принять задание с таймером нельзя.

Чтобы метка КПК следовала за NPC, передайте `target` в формате `npc:<id>:<generation>`, а в `level` укажите уровень происхождения этого идентификатора. Для NPC берите `entity_id` и `generation` из метаданных исходного события симуляции. После переноса в другой уровень сохраняйте исходную пару. КПК показывает позицию живой цели на загруженном уровне и скрывает метку в пути или после гибели NPC. Ссылка сохраняется вместе с заданием.

Кампания может привязать сюжетные идентификаторы целей к живым NPC в `gamedata/configs/pda_story_npcs.csv`. Первая строка содержит заголовок `story_id,home_level,slot,generation`. Каждую привязку запишите отдельной строкой без кавычек, например `guide,factory,1,3`. Пустые строки и строки с `#` в начале пропускаются. Сюжетные идентификаторы должны быть уникальны без учёта регистра. Для уровня происхождения нужна область карты КПК, а слот и ненулевое поколение берутся из исходного идентификатора NPC. Корректный файл заменяет секцию `[pda_story_npcs]` из `game_maps_single.ltx`. При ошибке движок пишет предупреждение и использует секцию LTX.

## `gwe.cvars` — настройки движка (CVars)

Реестр cvar'ов движка (`gwe-core::cvars`): типизированные значения с диапазонами и флагами (`archive` — пишется в `appdata/gwe_settings.ltx`, `cheat`, `runtime`, `hidden`). Моды могут читать и менять настройки в рантайме; подсистемы применяют изменения по `revision()`.

* `gwe.cvars.get(name)` → строка значения | `nil, err` (`unknown cvar '<name>'`).
* `gwe.cvars.set(name, value)` → `true` | `nil, err`; `value` — строка или число/boolean (приводится к строке), проверяются тип, диапазон и enum-значения; ошибка: `bad value for <name> (expected <тип/диапазон>): '<value>'`.
* `gwe.cvars.list([filter])` → массив таблиц `{ name, value, default, kind, help, archive, cheat, runtime, hidden }`; `filter` — подстрока имени без учёта регистра; скрытые (`hidden`) видны только при заданном фильтре.
* `gwe.cvars.reset(name)` / `gwe.cvars.reset("all")` → `true` | `nil, err`; сбрасывает значение к умолчанию и снимает CLI-лок; без аргумента — все cvar'ы.

Встроенные cvar'ы (`register_engine_cvars`, 33): рендер — `r_deferred`, `r_shadows`, `r_shadow_res`, `r_tonemap` (`none|reinhard|aces|xray`), `r_exposure`, `r_vsync`, `r_water`, `r_clouds`, `r_cloud_shadow`, `r_cloud_density`, `r_cloud_opacity`, `r_rain`, `r_sky`, `r_pbr`, `r_hdr`, `r_view_far`, `r_cull`, `r_portal_cull`, `r_statics`, `r_fixed_time`, `r_weather`, `r_weather_hour`, `r_shader_cache`, `r_shader_dir`, `r_sync_shaders`; игра/сим — `g_sim_agents`, `g_fixed_time`; ввод — `in_sensitivity`; звук — `snd_enabled`, `snd_volume`; сеть — `net_port`, `net_max_clients`; консоль — `con_open`, `con_height`, `con_font_scale`.

`r_portal_cull` сохранён для совместимости. Запись `0` и `1` допустима. `gwe.cvars.get("r_portal_cull")` всегда возвращает `"0"`. Движок один раз за запуск предупреждает об устаревшем параметре и пропускает его при записи профиля. Пространственное отсечение мира зависит от `r_cull` при запуске.

Значения из командной строки (`--cvar name=value` и маппинг остальных флагов) «залочены» на сеанс: архив `appdata/gwe_settings.ltx` их не перезаписывает (приоритет CLI > файл > умолчание), `gwe.cvars.reset` лок снимает.

### Ограничения `gwe.cvars`

- Секция доступна, когда движок создан с реестром (`LuaApiConfig::with_cvars`); в `gwe-headless` создаётся собственный реестр по умолчанию.
- `set` меняет значение в реестре сразу; применение к подсистемам (рендерер, симуляция, звук) выполняет приложение по `revision()` — часть cvar'ов пока только хранится и будет подключена по мере переноса подсистем.
- Изменения `cheat`-cvar'ов по сети не синхронизируются (локальные настройки клиента/хоста).

## `gwe.level` — имя текущего уровня и игровое время

| Функция | Возвращает | Примечания |
|---|---|---|
| `gwe.level.name()` | строка | имя уровня, заданное хостом (`LuaApiConfig::with_level_name` / `LuaApi::set_level_name`); по умолчанию `""`. В X-Ray-режиме на неё смотрит глобальная `level.name()` шима |
| `gwe.level.get_time_hours()` / `get_time_minutes()` / `get_time_days()` | число | игровое время суток: игровых часов в Lua API ещё нет (`gwe.time`, W2), поэтому все три отвечают `0` — документированный дефолт, а не ошибка; `level.get_time_hours/minutes/days` X-Ray-шима переадресуют сюда |

## `gwe.configs` — чтение и запись LTX (`ini_file` / `system_ini()`)

Тонкий фасад над тем же хранилищем, что и X-Ray `ini_file` (план 50 §4, W1; `crates/gwe-lua-api/src/xray_ini.rs`): чтение идёт через `gwe-assets` (`LtxEditor`/`LtxDocument`, с `#include` и `[section]:base`), запись — построчные правки (`LtxEditor`) через цели записи `gwe-assets`. Раздел доступен всегда (таблица `gwe.configs` создаётся прелюдией шима; без шима её нет).

| Функция | Аргументы | Возвращает | Примечания |
|---|---|---|---|
| `gwe.configs.system()` | — | объект `ini_file` | то же, что `system_ini()` (синглтон на VM: `rawequal(gwe.configs.system(), system_ini())`) |
| `gwe.configs.open(path)` | виртуальный путь | объект `ini_file` | то же, что `ini_file(path)`: новый хэндл (по умолчанию только чтение), разобранный текст общий из кэша |
| `gwe.configs.from_string(text)` | текст LTX | объект `ini_file` | то же, что `create_ini_file(text)`: документ в памяти, только чтение |
| `gwe.configs.read(path, section, key)` | путь, секция, ключ | строка или `nil` | значение `key` (кавычки сохраняются, как у `r_string`); нет секции/ключа — `nil` |
| `gwe.configs.section(path, section)` | путь, секция | таблица `{key = value}` или `nil` | копия секции (`r_line` по всем строкам); нет секции — `nil` |
| `gwe.configs.sections(path)` | путь | массив имён секций | порядок файла |
| `gwe.configs.write(path, section, key, value)` | путь, секция, ключ, значение | `true` | пишет в собственный хэндл пути (создаётся при первом вызове, `set_readonly(false)`); на диск — только `gwe.configs.save(path)` |
| `gwe.configs.save(path)` | путь | `true` или `nil, сообщение` | запись хэндла по цели, выбранной `XrayCompat::ini_save_mode` |
| `gwe.configs.invalidate(path\|nil)` | путь или `nil` | число сброшенных документов | сбрасывает кэш разбора пути (или всего кэша) — после правки конфигов на диске; живые хэндлы сохраняют свои несохранённые правки (`write → invalidate → save` пишет правки, документ `create_ini_file` не теряется) |

**Куда пишется (`XrayCompat::ini_save_mode`, `LtxSaveMode`):** `GamedataConfigs` (по умолчанию — `gamedata/configs`, как в GW), `AppData` (оверлей `appdata`), `Both` (оба; путь обязан быть в форме `configs/...`). Пути `appdata/...` всегда пишутся в оверлей. Чтение всегда проверяет оверлей первым, затем игровое дерево, поэтому запись видна сразу. Цели записи — `gwe-assets` (`GamedataConfigsTarget` / `AppDataTarget` / `LtxSaveTarget`): атомарная запись (временный файл + переименование), лимит 8 МиБ, отклонение `..`, абсолютов, дисков, NUL и `$alias$`. Подробности и ограничения — `docs/scripting.md` §6.2.
## `gwe.script` — хранилище записей скриптов (зеркало `db.storage`)

Ядро `db`-совместимости (план 50 §3.5, гибрид C+D): Lua-запись `db.storage[id]` остаётся таблицей Lua, а индекс `id → запись`, привязка `id ↔ сущность` и зеркало белого списка скалярных полей живут в Rust (`gwe-sim::script_store::{ScriptStore, ScriptFields, MirrorField}`). Хост подключает хранилище через `LuaApiConfig::with_script_store(Arc<dyn ScriptStoreHost>)`; без него нативы безопасны (`false`/`nil`), а записи остаются обычными таблицами Lua. Таблица `gwe.script` создаётся только при включённом X-Ray-шиме (`XrayCompat { shim: true, .. }`); фасад `db` (`db.storage`, `db.actor`, `_gw_internal.npc_storage`) описан в `docs/scripting.md`.

`db.storage[id] = nil` сразу освобождает запись. Замена записи или подтаблицы отключает старые прокси. Запись через них не затрагивает повторно выданный ID или восстановленный мир. После загрузки секции 9 Lua читает сохранённое зеркало с учётом удалённых полей и вложенных значений вроде `meet.gtfo`. Для обхода карты используйте `pairs(db.storage)` или `next(db.storage)`. Операции `rawget` и `rawset` обходят прокси.

| Функция | Аргументы | Возвращает | Примечания |
|---|---|---|---|
| `gwe.script.store_acquire(id)` | id объекта (`u32`) | `true`, если запись создана | создаёт запись в Rust-индексе; повторный вызов — `false` |
| `gwe.script.store_release(id)` | id | `true`, если запись была | снимает запись в Rust и удаляет `db.storage[id]` |
| `gwe.script.store_has(id)` | id | `boolean` | проверяет наличие записи |
| `gwe.script.store_ids()` | — | массив id по возрастанию | детерминированный порядок (`BTreeMap`) |
| `gwe.script.store_count()` | — | число записей | |
| `gwe.script.store_handle(id)` | id | число или `nil` | `generation << 32 \| id` |
| `gwe.script.store_entity(id)` | id | entity (число) или `nil` | привязка `id → сущность` (`net_spawn`) |
| `gwe.script.store_release_entity(entity)` | entity (число) | удалённый id или `nil` | `net_destroy`/удаление сущности: снимает запись и `db.storage[id]` |
| `gwe.script.store_clear()` | — | число удалённых | полная чистка (и `db.storage`) |
| `gwe.script.field_set(id, key, value)` | id, ключ строкой, скаляр (`boolean`/число/строка) или `nil` | `boolean` | только ключи белого списка; `nil` очищает поле; таблица/объект — `false` |
| `gwe.script.field_get(id, key)` | id, ключ | скаляр или `nil` | |
| `gwe.script.field_keys()` | — | массив ключей белого списка | тот же список отдаёт `_gw_internal.npc_storage.keys()` |

Белый список зеркала (`MirrorField`): `db.actor` — `health`, `radiation`, `bleeding`, `power`, `satiety`, `psy_health`; поля записи — `active_scheme`, `active_section`, `section_logic`, `gulag_name`, `stype`, `activation_time`, `enemy_id`, `danger_flag`, `heli_enemy_flag`, `death_by_id`, `script_combat_type`, `__update_lane`, `victim_surrender`, `corpse_already_selected`, `wounded_already_selected`, `rx_dont_shoot`, `plugin_note`, `panicked`, `heli_dead`, `state_target`, `state_mgr_skip_until`, `monster_kick`, `monster_enemy_release`, `monster_follow_mode`, `monster_follow_x/y/z`, `monster_follow_lvid/gvid/squad`, `ini_filename`, `show_health`, `need_sleep`, `check_sleep`, `surge_timer`, `hitted_by`, `old_aim_time`, `registred_camp`, `debug_state`; подтаблицы схем — `meet.{meet_set,gtfo,dtimer,commander_threat,commander_threat_active,contact_distance,use,__last_update}`, `danger.{danger_time,inertion,type,danger_result,script_danger_result,__danger_eval_expire,__script_danger_eval_expire,last_danger_type,last_danger_time,last_danger_object_id,last_eval_time,last_eval_result,last_script_candidate,last_script_danger_type,last_script_danger_time,last_script_danger_object_id,last_script_eval_time,last_script_eval_result}`, `help_wounded.{selected_id,help_wounded_enabled,scan_enabled}`, `gather_items.{selected_id,items_enabled,cstackprevent}`, `corpse_detection.{selected_corpse_id,analse_mode,enabled,cstackprevent}`, `kill_wounded.{selected_id,scan_enabled,vertex_id,timer}`, `turn_on_campfire.selected_id`, `overrides.{min_post_combat_time,max_post_combat_time}`, `smartcover.{cover_name,loophole_name}`, `combat.{enabled,script_combat_type}`, `wounded.{wound_state,wound_fight,wounded_set,not_for_help,enable_talk,__hp_gate,__psy_gate}`, `rx_ff.{__result,__enemy_id}`, `post_combat_wait.{timer,anim_active}`, `abuse.abused_until`, `camper.{radius,locked}`, `patrol.patrol_commander`, `animpoint.{am_i_reached,reach_distance,point_x,point_y,point_z,current_action,point_gen,started}`, `facer.{target_id,check_time,abtime}`, `fight_from_cover.fight_from_point`, `script_danger.{danger_time,danger_inertion,who_id,pos_x,pos_y,pos_z`. Точные типы и значения по умолчанию — `MirrorField::kind()` / `MirrorField::default_value()`; полный список и жизненный цикл — `docs/scripting.md`.
Для `health` и `power` зеркальных полей записи актора: запись через прокси (`db.actor.health = v`, `db.actor.power = v`) — приращение (X-Ray `ChangeHealth`/`ChangePower`) к подтверждённому состоянию через `gwe.actor.change_hp`/`change_stamina`, чтение возвращает подтверждённую долю, а не кеш; `radiation`/`bleeding`/`satiety`/`psy_health` пока только зеркало.

Rust: `LuaApi::script_store()` (подключённое хранилище), `LuaApi::script_store_push(id, key, value)` (записать зеркало и протолкнуть в Lua-запись), `LuaApi::script_store_drop(id)`, `LuaApi::script_store_sync()` (сверка с `db.storage` после `db.storage[id] = nil`); `gwe_sim::lua_bridge::LuaBridge::{script_field_set, script_release, script_remove_entity, sync_script_store}`; `gwe_sim::script_store::{ScriptStore, ScriptFields, MirrorField, SharedScriptStore, mirror_keys}` (снимок — аддитивная секция 9 `Script` снапшота `WorldSim`).

## Загрузчик скриптов и X-Ray-совместимость

Lua-машина `gwe-lua-api` открывается с файловой системой скриптов (`gwe_script_lua::ScriptFs` над `AssetRoot`, `scripts.rs`), поэтому в песочнице `Standard` появляются VFS-версии `package` / `require` / `dofile` / `loadfile` / `io`, а `_G` получает ленивый X-Ray-индекс: первое чтение отсутствующего глобального имени `<name>` загружает `gamedata/scripts/<name>.script` (или `.lua`) в таблицу-пространство имён (`__index = _G`) и вызывает `<name>_initialize`. Перенесённое дерево GW хранит каждый скрипт как `scripts/<name>/main.lua`; такие имена различает необязательный манифест раскладки `scripts/gwe_layout.txt` (`global <name>` / `namespace <name>`, `#` — комментарий; без манифеста — прежняя плоская раскладка): только имя из манифеста грузится из `<name>/main.lua` с семантикой X-Ray, остальные `main.lua` остаются GWE-модулями (никакого fallback «любой `main.lua` — namespace»). `require("<name>")` из манифеста возвращает таблицу-namespace (или таблицу, которую вернул скрипт — так грузятся data-модули GW), вложенные `gw_ui/kit` — обычные модули; ошибки и неизвестные строки манифеста попадают в `script_errors()`, а `invalidate_script_cache()` сбрасывает кэш namespace/негативный кэш/манифест после смены слоёв VFS. Раскладка, лимиты, ограничения и smoke — `docs/scripting.md`.

| Что | Где | Примечания |
|---|---|---|
| `package`, `require`, `dofile`, `loadfile` | `gwe-script-lua/src/{loader,loader_lua,fs}.rs` | `Standard`: только VFS (`scripts/<name>/main.lua`, `scripts/<name>.lua`, `scripts/<name>.script`, `scripts/<group>/<name>/main.lua`; `require("scripts.gw_ui.kit")` тоже работает), `package.loaded` / `package.preload` / `package.path`, понятная ошибка на циклическую загрузку; `Trusted`: stdlib + VFS-искатель в `package.loaders`; `Strict`: загрузчика нет |
| `io` | `loader_lua.rs` (`IO_PRELUDE`) | `io.open/read/write/lines/close/flush/type`, `file:read("*a"/"*l"/"*L"/"*n"/N)`, `file:write`, `file:lines`, `file:seek`, `file:close`, `io.lines`, `io.input/output`, `io.stdout/stderr/stdin`; чтение из VFS, запись только в `appdata/...` (`<game>/appdata`), лимиты 4 MiB на файл и 16 MiB на VM; `io.popen` и `io.tmpfile` недоступны |
| `LuaApi::load_script_namespace` / `load_global_script` / `require_script` / `script_errors` / `script_namespace_loaded` / `invalidate_script_cache` | `gwe-lua-api/src/scripts.rs` | загрузка X-Ray namespace (плоский `<name>.script`/`.lua` или `<name>/main.lua` по манифесту `scripts/gwe_layout.txt`), `_g.script` в глобалы, `require` (имена из манифеста — семантика X-Ray, вложенные и обычные модули — как раньше), ошибки ленивых загрузок и строк манифеста, сброс кэша загрузчика при смене слоёв VFS |
| `XrayCompat` (`LuaApiConfig::with_xray_compat`) | `gwe-lua-api/src/xray_compat.rs` | шим X-Ray: `log`/`error_log`/`command_line`/`get_console`, `time_global`/`time_global_async`, `class "name"`, `axr_main` (реестр `RegisterScriptCallback` / `SendScriptCallback` / `UnregisterScriptCallback`), прокси `db.actor`, `level.name()`/`get_time_*`, заглушки `alife()` / `game.*` / `sound_object`, автозагрузка `_g.script` |
| `ini_file`, `system_ini()`, `game_ini()`, `openxray_ini()`, `create_ini_file`, `reload_system_ini()`, `reload_faction_editor_config()` | `gwe-lua-api/src/{xray_ini,xray_ini_lua}.rs` | настоящее чтение и запись LTX (`gwe-assets`: `LtxEditor`/`LtxDocument`, `#include`, `[section]:base`); `system_ini()` — синглтон на VM; запись по `XrayCompat::ini_save_mode` (`LtxSaveMode::GamedataConfigs` по умолчанию, `AppData`, `Both`); отсутствующий файл — пустой документ (создание нового), существующий, но нечитаемый — ошибка Lua `cannot read '<путь>'` (чтение, первая правка и `save_as` не подменяются пустым документом, цель при ошибке чтения не перезаписывается); `invalidate` снимает только кэш разбора; подробности — `docs/scripting.md` §6.2 |
| `getFS()`, `FS`, `lfs`, `bit_or`/`bit_and`/`bit_xor`/`bit_not` | `gwe-lua-api/src/{xray_vfs,xray_fs_lua}.rs` | VFS-фасад: `update_path`, `exist`, `physical_path`, `file_copy`, `file_delete`, `file_list_open(_ex)`, `rescan_path`; `lfs` (`dir`/`attributes`/`currentdir`/`mkdir`/`touch`/`remove`/`rmdir`) на том же дереве (`gamedata` + оверлей `appdata`); запись — только `appdata/...` и `gamedata/configs` (по режиму) |
| `LuaEngine::spawn_vm_with_fs` / `spawn_host_with_fs`, `ScriptFs`, `MemoryFs` | `gwe-script-lua` | VM с файловой системой скриптов; `LuaHost::load_script_namespace` / `load_script_global` / `require_script` / `script_errors` / `invalidate_script_cache` |

## `gwe.save` — сохранение и загрузка состояния Lua

Слой Lua-хуков сохранения/загрузки и бинарного ввода-вывода (план 44, этап 44C; `crates/gwe-lua-api/src/save/mod.rs`, `save/io.rs`, прелюдия `SAVE_PRELUDE`). Доступен в Lua-машине GWE; Rust-ручка — `LuaApi::save() -> &LuaSave`. Машина сама состояние не сохраняет: `on_save`/`on_load` вызывает загрузчик сохранений приложения (сейчас — только Rust API `collect_save_sections` / `invoke_load_hooks`, в `gwe-app` и `gwe-headless` ещё не подключён; формат и статус — `docs/saves.md`, разделы 6–8). Поле `gwe.save.version` — версия слоя (`1`).

### Хуки и утилиты `gwe.save`

| Lua | Значение |
|---|---|
| `gwe.save.on_save(fn)` | регистрирует `on_save(w)`: `fn` получает writer; возвращает `true`; не функция — ошибка `gwe.save.on_save: expected a function, got <тип>` |
| `gwe.save.on_load(fn)` | регистрирует `on_load(r)`: `fn` получает reader; возвращает `true`; ошибка аргумента — `gwe.save.on_load: expected a function, got <тип>` |
| `gwe.save.slot()` | имя текущего слота (строка) или `nil`, если хост слот не задал (`LuaSave::set_slot`) |
| `gwe.save.is_loading()` | `true`, пока выполняются `on_load`-хуки |
| `gwe.save.write(name, fn)` | внутри `on_save`: пишет именованный сырой блок, `fn(w)` получает writer; возвращает `true` |
| `gwe.save.read(name)` | внутри `on_load`: бинарная строка блока с этим именем (хука или сырого) или `nil` |

- Хуки хранятся на VM в порядке регистрации и привязаны к модулю (в том числе из `mod.on_load`); хуки вне модуля (например из `eval`) принадлежат `global`.
- Имя хука — имя блока в секции `Lua`: у модуля `mod_a`, `mod_a#2`, `mod_a#3`, ...; вне модуля — `global`, `global#2`, ... . k-й `on_load`-хук модуля получает reader над k-м сохранённым блоком того же имени.
- Число `on_save` и `on_load` хуков в модуле должно совпадать. `on_load`-хук без сохранённого блока не вызывается и попадает в `LoadReport::missing_blocks`; сохранённый блок, который не забрал ни один `on_load`-хук, игнорируется, попадает в `LoadReport::orphan_blocks` и пишется в лог как `WARN` (цель `gwe_lua`).
- Хуки изолированы: каждый вызывается под `pcall`; ошибка логируется `WARN` (цель `gwe_lua`) и попадает в `SaveCollection::failures` / `LoadReport::failures`, остальные хуки выполняются. Упавший `on_save`-хук ничего не сохраняет: его байты и сырые блоки, записанные им через `gwe.save.write`, отбрасываются. Упавший `on_load`-хук оставляет состояние модуля как было.
- Если успешный `on_load`-хук не дочитал блок до конца, в лог пишется `WARN`, а остаток попадает в `LoadReport::unconsumed { hook, remaining }` (это не ошибка — недочитанный хвост допустим).
- Время жизни: `LuaApi::unload_module` снимает хуки модуля (`LuaSave::drop_module`); горячая перезагрузка (`LuaApi::reload_module_vfs`) оборачивается `begin_module_reload` / `finish_module_reload`: при успехе хуки старой версии заменяются хуками новой (имя блока прежнее, дубликатов нет), при ошибке перезагрузки хуки новой версии откатываются и остаются хуки старой.
- `gwe.save.write(name, fn)`: `name` — непустая строка, уникальная среди сырых блоков (дубликат — ``gwe.save.write: duplicate raw block name `<имя>` ``); `fn` — функция; невалидное имя блока — `gwe.save.write: <ошибка>`; блок больше лимита — ``gwe.save.write: block `<имя>` is <N> bytes (limit <M>)``. Вне сбора сохранения — ошибка `gwe.save.write: no save is in progress (call it from an on_save hook)`. Ошибка внутри `fn` валит весь `on_save`-хук.
- `gwe.save.read(name)`: `name` — строка (иначе ошибка `gwe.save.read: name must be a string`); ищет блок с таким именем среди блоков хуков и сырых блоков секции (видны блоки любого модуля); вне `invoke_load_hooks` или при отсутствии блока возвращает `nil`. Возвращаемая строка бинарная (байты через latin-1 отображение границы Lua↔Rust).

### Writer (`w`, в `on_save` / `gwe.save.write`)

`w:u8(v) w:i8(v) w:u16(v) w:i16(v) w:u32(v) w:i32(v) w:u64(v) w:i64(v) w:f32(v) w:f64(v) w:bool(v) w:string(s) w:bytes(b) w:vec2(x, y) w:vec3(x, y, z) w:table(t[, opts]) w:len() w:raw()`.

- Все `w:<метод>(v)` пишут little-endian и возвращают `nil`; `w:len()` возвращает число записанных байт, `w:raw()` — бинарную копию буфера.
- Целые проверяются по диапазону: `u8` 0..255, `i8` -128..127, `u16` 0..65535, `i16` -32768..32767, `u32` 0..4294967295, `i32` -2147483648..2147483647; нарушение — ошибка Lua с именем метода: `gwe.save: writer:u8: value 300 out of range 0..255`; дробное число — `expected an integer, got 1.5`; пропущенный аргумент — `gwe.save: writer:<метод>: missing argument`.
- `w:u64(v)` / `w:i64(v)` принимают целое число или десятичную строку (`"18446744073709551615"`, `"-9223372036854775808"`): числа в LuaJIT — double, точные 64-битные значения передавайте строкой; отрицательное число для `u64` и мусор в строке (`` `nope` is not a decimal u64``) — ошибки.
- `w:f32(v)` / `w:f64(v)` пишут сырые биты IEEE-754 (NaN-пейлоад, `±inf`, `-0.0` сохраняются), принимают число (в т.ч. целое).
- `w:bool(v)` требует `boolean` (`1`/`0` — ошибка `expected a boolean, got number`).
- `w:string(s)` пишет `u32` длина + UTF-8; невалидный UTF-8 — ошибка конвертации (для произвольных байтов — `w:bytes`).
- `w:bytes(b)` пишет `u32` длина + сырые байты: допустим `\0` и любой байт; через границу Lua↔Rust строка идёт latin-1 отображением (байт `b` ↔ кодовая точка `U+0000..U+00FF`).
- `w:vec2(x, y)` / `w:vec3(x, y, z)` пишут 2/3 значения `f64` (нужны все аргументы).
- `w:table(t[, opts])` — чистые данные в бинарном формате `gwe_save::value` (см. «Таблицы: `w:table` и `r:table`»).
- Лимиты: размер блока (`Limits::max_block_bytes`) проверяется на каждой записи — превышение даёт ошибку `gwe.save: writer:<метод>: block size limit <N> bytes exceeded (needs <M> bytes)`, неудачная запись откатывается и writer остаётся пригоден; лимит строки (`max_string_bytes`) — ошибка `string is <N> bytes (limit <M>)`.

### Reader (`r`, в `on_load`)

`r:u8() r:i8() r:u16() r:i16() r:u32() r:i32() r:u64() r:i64() r:u64str() r:i64str() r:f32() r:f64() r:bool() r:string() r:bytes() r:vec2() r:vec3() r:table() r:remaining() r:eof()`.

- Все чтения little-endian и с проверкой границ: чтение за концом — ошибка Lua `gwe.save: reader:<метод>: truncated save data while reading ...`, не паника.
- `r:u64()` / `r:i64()` возвращают Lua number (double, точно до 2^53); `r:u64str()` / `r:i64str()` — точную десятичную строку (в том числе для `u64::MAX` и `i64::MIN`).
- `r:string()` требует валидный UTF-8 (иначе ошибка конвертации), `r:bytes()` возвращает произвольные байты (включая `\0`, latin-1 через границу), `r:bool()` отвергает байты кроме 0/1 (`boolean byte <N>`).
- `r:vec2()` / `r:vec3()` возвращают несколько значений: `x, y` / `x, y, z`.
- `r:table()` — таблица из формата `gwe_save::value`; `r:remaining()` — сколько байт блока не прочитано, `r:eof()` — `true`, если блок дочитан.

### Таблицы: `w:table` и `r:table`

- Сериализуются только чистые данные: `boolean`, числа, строки и таблицы; ключи таблиц — только числа, строки и `boolean`. `nil` в таблице Lua не хранится (отсутствующий ключ), отдельного тега нет.
- Функции, userdata и потоки отвергаются ошибкой `gwe.save: cannot serialize <тип> at <путь>` (путь вида `$.cb`, `$.nested.x`); таблица как ключ — `cannot serialize table key of type table at <путь>`; ключ другого неподдерживаемого типа — `cannot serialize table key of type <тип> at <путь>`; не таблица в `w:table` — `expected a table, got <тип>`; `opts` не таблица и не `nil` — `options must be a table or nil, got <тип>`.
- Метатаблицы не сериализуются: читаются только собственные ключи (`next`/`rawget`), метаметоды не вызываются; сама метатаблица в данные не попадает.
- Порядок ключей детерминированный: сначала числа по возрастанию, затем строки побайтово, затем `boolean` (`false`, `true`). Байты совпадают с Rust-энкодером `gwe_save::value::TableGraph::encode` (проверяется тестом `save_lua.rs::table_codec_matches_rust_value_format_and_roundtrips`).
- Различение int/float: целое число в диапазоне `i64` (в т.ч. `-0.0` как ключ) пишется тегом `INT`, остальные числа (дробные, `±inf`, вне `i64`, значение `-0.0`) — `FLOAT` сырыми битами; ключи нормализуются так же.
- Общие ссылки и циклы: таблицы нумеруются в порядке первого обхода (`0, 1, 2, ...`); повторная встреча уже записанной таблицы (общая ссылка или цикл) пишется тегом `REF` с её номером и при чтении даёт ту же таблицу. Циклы по умолчанию разрешены (`Limits::allow_cycles = true`); `w:table(t, { cycles = false })` запрещает циклы (ошибка `gwe.save: cannot serialize table: cycle detected at <путь>`), общие ациклические ссылки при этом по-прежнему работают через `REF`.
- Лимиты (`gwe_save::Limits::default`, задаются хостом через `LuaSave::set_limits`): глубина таблиц 64 (корень — глубина 0), суммарно 1 000 000 записей на значение, 100 000 таблиц, строка 1 МиБ, блок/значение 16 МиБ. Ошибки записи: `gwe.save: table nesting depth limit 64 exceeded at <путь>`, `gwe.save: table entry limit 1000000 exceeded at <путь>`, `gwe.save: table count limit 100000 exceeded at <путь>`; на чтении те же проверки — `gwe.save: reader:table: nesting depth limit ... exceeded`, `... entry limit ... exceeded`, `... table count limit ... exceeded`.
- Строгий декодер: битый тег — `unknown value tag 0x..`, неверный тег ключа — `tag 0x.. is not a valid table key`, ссылка на несуществующую таблицу — `dangling table reference <N>`, корень не таблица — `expected a table value, got <тип>`.

### Формат блоков и контейнер

- Хук k пишет блок `Lua`-секции с именем хука (обёртка блока — `BLOCK_FORMAT_VERSION = 1`); `gwe.save.write(name, fn)` кладёт блок в список сырых блоков. Секция `Lua` (`LUA_SECTION_VERSION = 1`) хранит два списка: `hooks` (по блоку на отработавший `on_save`-хук, в порядке хуков) и `raw`; до 1024 блоков в каждом списке, имя уникально внутри списка, блок ≤ 16 МиБ (`max_block_bytes`), вся секция ≤ 64 МиБ (`max_section_bytes`).
- Версию данных модуля пишет сам модуль первым полем внутри блока (например `w:u32(2)` в `on_save` и `r:u32()` в `on_load`); ядро миграций не делает.
- Блоки лежат в контейнере `GWESAVE\0` v1 (именованные секции, метаданные, CRC32) — контейнер, слоты и формат описаны в `docs/saves.md` (§6–7) и из Lua недоступны.

### Пример: состояние модуля

```lua
local mod = { quest = "q1", pos = { x = 1, y = 2 } }

gwe.save.on_save(function(w)
    w:u32(1) -- версия данных модуля
    w:table({ quest = mod.quest, pos = mod.pos })
    gwe.save.write("extra", function(w2)
        w2:string(mod.quest)
    end)
end)

gwe.save.on_load(function(r)
    local version = r:u32()
    local t = r:table()
    mod.quest, mod.pos = t.quest, t.pos
    local raw = gwe.save.read("extra") -- бинарная строка или nil
end)

return mod
```

### Ограничения `gwe.save`

- Этап 44C: слой работает в VM, но движок сам хуки не вызывает. В `gwe-app` и `gwe-headless` нет команд `save`/`load`, флагов `--save/--load`, меню слотов, автосейва и F5/F9; вызов `collect_save_sections` / `invoke_load_hooks` при сохранении/загрузке — следующая интеграция (этапы 44A/44D/44E, `docs/saves.md` §7.4). Поэтому `gwe.save.slot()` возвращает `nil`, пока хост не вызовет `LuaSave::set_slot`.
- Всё для интеграции — Rust API `LuaApi::save()`: `collect_save_sections()`, `SaveCollection::to_section(&limits)`, `invoke_load_hooks(&LuaSection)`, `set_slot`, `limits`/`set_limits`, `hook_counts`, `drop_module`, `begin_module_reload`/`finish_module_reload`.
- Автоматической сериализации глоболов и таблиц модуля нет: сохраняется только то, что записали хуки (и `gwe.save.write`).
- `gwe.save.write` работает только внутри `on_save` во время сбора; `gwe.save.read` — только во время `invoke_load_hooks`, причём по имени видит блоки всех хуков и сырые блоки секции.
- Лимиты задаёт хост (`Limits`); из Lua их поменять нельзя. `w:table`/`r:table` не горячий путь: элементы идут через границу Lua↔Rust по одному (2000 записей ≈ 160 КБ — десятки мс, `docs/saves.md` §8).
- Ошибки хуков не прерывают сохранение/загрузку: они в логе (`WARN`, цель `gwe_lua`) и в отчётах (`SaveCollection::failures`, `LoadReport::failures`, `missing_blocks`, `unconsumed`, `orphan_blocks`).

## Ядро: таблица `gwe`, глобалы и юзердата

Базовая часть Lua API (`crates/gwe-lua-api/src/api.rs`, прелюдия `PRELUDE`; глобалы и юзердата — `crates/gwe-script-lua/src/{init,types,vm}.rs`). `gwe` — обычная таблица Lua: нативы регистрирует движок при открытии VM, остальные поля добавляют прелюдии модулей.

| Функция / поле | Аргументы | Возвращает | Примечания |
|---|---|---|---|
| `gwe.version` | — | `"v0"` | версия Lua API; это поле-строка, а не функция |
| `gwe.log(...)` | любые значения | `nil` | пишет строку в лог движка (цель `gwe_lua`, уровень info); аргументы склеиваются через пробел; таблица печатается как `<table>`, `nil` — как `nil`, юзердата — своим `tostring` (например `Vector(1, 2, 3)`) |
| `gwe.time()` | — | число | секунды с момента открытия Lua API (монотонные часы хоста) |
| `gwe.tick()` | — | целое | номер тика, который хост выставил перед дренингом: в headless — текущий тик симуляции; приложение (`--ui-lua`) `set_tick` не зовёт, поэтому там значение остаётся `0` |
| `gwe.command(name, ...)` | имя команды, её аргументы | `true` или `false` | ставит команду в очередь хосту; `false` — очередь переполнена (по умолчанию 65 536 команд) и команда отброшена. Виды команд — ниже |
| `gwe.loc(id[, fallback])` | id строки локализации, запасное значение любого типа | строка или `fallback` | ищет id в таблице строк X-Ray (`gamedata/configs/text/<язык>/*.xml`); неизвестный id — `fallback`, а без него сам id (правило `translate` X-Ray); промах пишется в лог один раз на id (не больше 4096 разных id за сеанс). Нестроковый id — ошибка Lua `gwe.loc: expected a string id` |
| `gwe.loc_lang()` | — | строка | язык загруженной таблицы строк: `rus` по умолчанию (`--ui-lang eng` в приложении, `LuaApiConfig::lang` в Rust) |
| `gwe.loc_has(id)` | id | `bool` | есть ли запись в таблице строк; нестроковый аргумент — `false` без ошибки |
| `gwe.entity(id)` | числовой id (`0..4294967295`) | `Entity` | снимок сущности из мирового снимка хоста (`id`, `name`, `position`); неизвестный id даёт `Entity` с пустым именем и нулевой позицией. Нечисловой, отрицательный или дробный id — ошибка Lua `gwe.entity: expected a numeric entity id`; id больше `4294967295` — `Entity id must be an integer in 0..=4294967295` |
| `gwe.entity_pos(id)` | числовой id | `Vector` или `nil` | последняя известная позиция сущности; `nil` — сущности нет в снимке |
| `gwe.vector(x, y, z)` | три числа (любое можно не задавать — будет `0`) | `Vector` | краткая форма `Vector.new(x, y, z)` |
| `gwe.on(event, fn)` | имя события, функция | `nil` | то же, что глобал `on`: подписка на события адаптера (ниже) |
| `gwe.off(event[, fn])` | имя события, функция или `nil` | `nil` | то же, что глобал `off` |
| `gwe._entity_info(id)` | числовой id | `{name, x, y, z}` или `nil` | внутренняя: её зовут `gwe.entity` и `gwe.entity_pos`, напрямую не нужна |

### `gwe.command` — команды миру

Lua не пишет в симуляцию напрямую: команда кладётся в очередь, и хост применяет её на своём тике (`LuaApi::take_commands` / `LuaApi::tick`). В UI-хосте (`--ui-lua`) применяется только `log`, остальные команды отбрасываются с предупреждением в лог (`gwe.command ignored by the UI host (no gameplay sim attached): ...`).

| Вызов | Аргументы | Что делает |
|---|---|---|
| `gwe.command("move_to", entity, x, y, z[, speed])` | сущность, три координаты, скорость м/с | идти в точку |
| `gwe.command("move_to", entity, vector[, speed])` | сущность, `Vector` или таблица `{x, y, z}`, скорость | то же самое |
| `gwe.command("set_goal", entity, goal)` | сущность, непустая строка | поставить агенту цель (имя цели из домена мода/GOAP) |
| `gwe.command("log", message)` | строка | строка в лог хоста (headless печатает не больше 2 строк в тик и 20 за запуск) |
| `gwe.command("set_timer", name, delay[, repeat])` | непустое имя, задержка в секундах (`>= 0`), `repeat` — `bool` (по умолчанию `false`) | таймер хоста; срабатывание приходит событием `timer` (см. «События адаптера») |

`entity` — числовой id или `Entity` (берётся его поле `id`); `vector` — `Vector` или таблица `{x, y, z}`. Возврат: `true` — команда принята в очередь, `false` — очередь полна (команда отброшена).

Ошибки аргументов — ошибка Lua (ловится `pcall`), а не `false`:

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

### `Vector` и `Entity` — юзердата-объекты

`Vector` и `Entity` — юзердата-типы адаптера (`gwe-script-lua`), а не таблицы: набор полей и методов фиксирован, новых полей им не добавить.

`Vector` — трёхмерный вектор. Создание: `gwe.vector(x, y, z)`, глобал `vector(...)` или `Vector.new(...)`:

| Вызов | Результат |
|---|---|
| `Vector.new()` / `vector()` | нулевой вектор |
| `Vector.new(v)` / `vector(v)` | копия `Vector` или таблицы `{x, y, z}`; иначе ошибка `expected a Vector or a table {x, y, z}, got <тип>` |
| `Vector.new(x, y, z)` / `vector(x, y, z)` | вектор из компонент (числа); другое число аргументов — ошибка `Vector.new expects (), (vector) or (x, y, z), got <N> arguments` |

| Член `Vector` | Что это |
|---|---|
| `x`, `y`, `z` | компоненты, чтение и запись (числа) |
| `v:length()` | длина |
| `v:squared_length()` | квадрат длины |
| `v:normalize()` | единичный вектор (нулевой остаётся нулевым) |
| `v:scale(k)` | умножение на число |
| `v:dot(other)` | скалярное произведение |
| `v:cross(other)` | векторное произведение |
| `v:distance(other)` | расстояние до точки |
| `v + w`, `v - w`, `v * k`, `-v`, `v == w` | операторы; `tostring(v)` даёт `Vector(1, 2, 3)` |

`Entity` — снимок сущности (`gwe.entity(id)`) или своя сущность (`Entity.new`):

| Вызов | Результат |
|---|---|
| `Entity.new(id, name)` | нулевая позиция; `id` — целое `0..4294967295`, `name` — строка |
| `Entity.new(id, name, position)` | `position` — `Vector` или таблица `{x, y, z}` |
| `Entity.new(id, name, x, y, z)` | позиция из трёх чисел; другое число аргументов — ошибка `Entity.new expects (id, name [, position or x, y, z])` (и `Entity.new expects 2, 3 or 5 arguments, got <N>`) |

| Член `Entity` | Что это |
|---|---|
| `id` | числовой id (только чтение) |
| `name` | имя, чтение и запись |
| `position` | `Vector`, чтение и запись |
| `e:get_id()`, `e:get_name()`, `e:set_name(name)` | то же через методы |
| `e:get_position()`, `e:set_position(v)` | позиция через методы |
| `e:translate(dx, dy, dz)` | сдвинуть позицию на вектор, вернуть новую позицию (`Vector`) |
| `e:distance_to(other)` | расстояние до другой `Entity` (по позициям) |
| `tostring(e)` | `Entity#7 (stalker @ Vector(1, 2, 3))` |

`Entity` из `gwe.entity(id)` — **копия** из мирового снимка, с симуляцией она не связана: `e.name = "x"` и `e:translate(...)` меняют только сам Lua-объект. Чтобы движок что-то сделал, нужна команда `gwe.command`.

### События адаптера (`gwe.on`, `on`, `gwe.off`, `off`)

В Lua два независимых механизма подписок: `gwe.on` / глобал `on` — события адаптера (`gwe-script-lua`, одна таблица с фиксированными полями), `gwe.events.on` — именованные события игры с произвольной таблицей полей (см. «`gwe.events` — события»). `gwe.on` и `on` — одна и та же функция, `gwe.off` и `off` — тоже.

| Функция | Аргументы | Возвращает | Примечания |
|---|---|---|---|
| `on(name, fn)` / `gwe.on(name, fn)` | имя события (непустая строка), функция | `nil` | подписка; `fn(ev)` зовётся на каждое событие. Пустое имя — ошибка Lua `on(): event name must not be empty` |
| `off(name[, fn])` / `gwe.off(name[, fn])` | имя, функция или `nil` | `nil` | без `fn` снимает подписки вызывающего модуля на это событие, с `fn` — одну подписку на эту функцию. Ошибки: `off(name[, fn]): name must be a string`, `off(name[, fn]): fn must be a function, got <тип>` |

Обработчику приходит одна таблица: `name` — имя события строкой, `subject` — id сущности (индекс агента, `0` если её нет), `int` — целое поле (номер тика), `number` — дробное поле (урон), `text` — строковое поле (имя цели, имя таймера). Незанятые поля — `0`, `0.0`, `""`.

| Событие | Когда приходит | Поля |
|---|---|---|
| `sim_tick` | каждый N-й тик (`--lua-tick-interval` в headless, по умолчанию 60; в UI-проходе — с `--sim`) | `int` — номер тика |
| `goal_reached` | агент дошёл до цели (симуляция) | `subject` — id сущности, `text` — имя цели; позиция попадает в мировой снимок |
| `entity_moved` | сущность сдвинулась | `subject` — id; новая позиция — в мировом снимке |
| `damage` | агент получил урон (`--combat`) | `subject` — пострадавший, `number` — урон |
| `timer` | сработал таймер из `gwe.command("set_timer", ...)` (headless-хост) | `int` — тик срабатывания, `text` — имя таймера |

Ограничения:

- Ошибка в обработчике не роняет рассылку: она изолируется, попадает в статистику дренинга (`DrainStats::failed`) и в последнюю ошибку VM; остальные обработчики и следующие события продолжаются.
- Подписка принадлежит модулю, чей код (чанк, `on_load`, `on_unload`) выполняется в момент подписки; при выгрузке или перезагрузке модуля его подписки снимаются, чужие не трогаются.
- Бюджет `--lua-events` не ограничивает доставку `death` и `scheme_switched`. См. раздел событий симуляции.
- Позиции в полезную нагрузку не входят (в таблице всего 5 полей): свежую позицию берите через `gwe.entity_pos(ev.subject)`. Мировой снимок обновляется из `entity_moved` и `goal_reached` автоматически, если хост не выключил `sync_world_view_from_events`.

### Пример: события адаптера, команды и сущности

```lua
local mod = { ticks = 0 }

function mod.on_load()
  -- События адаптера: ev = { name, subject, int, number, text }
  gwe.on("sim_tick", function(ev)
    mod.ticks = mod.ticks + 1
    if mod.ticks == 1 then
      gwe.command("log", "core_demo: first sim_tick " .. tostring(ev.int))
      gwe.command("set_timer", "core_demo_beat", 5.0, true)   -- сработает событием timer
    end
    local pos = gwe.entity_pos(0)
    if pos then
      -- Vector считается в Lua: сдвиг на (3, 0, 3) и скорость 3.5 м/с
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

  -- Снимок сущности и локализация
  local ent = gwe.entity(0)
  gwe.log("entity", ent.id, ent.name, "pos_len=" .. ent:get_position():length(),
    "api=" .. gwe.version, "tick=" .. gwe.tick())
  gwe.log("loc:", gwe.loc("st_bread", "Bread"), "lang=" .. gwe.loc_lang(),
    "has=" .. tostring(gwe.loc_has("st_bread")))
end

function mod.on_unload()
  -- то же снимет движок при выгрузке модуля; явно — чтобы не зависеть от него
  gwe.off("sim_tick")
  gwe.off("timer")
  gwe.off("damage")
end

return mod
```

Запуск в headless: `gwe-headless --root <папка игры> --level factory --lua core_demo --lua-events 200 --ticks 600 --agents 20`.

## `gwe.ui` — декларативные экраны

`gwe.ui.*` — UI-биндинг GWE (UI-4): экран — это именованное **retained**-дерево, собранное из Lua декларативно; раскладку и отрисовку делает Rust (`gwe-ui`), а Lua в кадровом пути не выполняется. Дерево перестраивается только тогда, когда выполняется скрипт экрана (загрузка модуля, hot-reload, явный вызов `gwe.ui.screen(name, build)`); между перестройками Lua меняет живое дерево точечными сеттерами (`gwe.ui.set_text(screen, id, ...)`). Источник: `crates/gwe-lua-api/src/ui/{prelude,natives,props,mod}.rs`; демо — `samples/mods/ui_demo/main.lua`.

### Сборка экрана

| Функция | Аргументы | Возвращает | Примечания |
|---|---|---|---|
| `gwe.ui.screen(name, build)` | имя экрана (непустая строка), функция сборки `build(v)` | хэндл экрана | собирает экран сразу; при ошибке в `build` сборка откатывается, а ошибка уходит в Lua |
| `gwe.ui.screen(name, options)` | имя, таблица `{layer = ...}` | хэндл экрана | поле `layer` просто пишется в `handle.layer`; слои экранов пока не подключены |
| `gwe.ui.screen(name)` | имя | хэндл экрана | пустой хэндл, экран собирается позже `screen:build(fn)` |
| `screen:build(fn)` | функция сборки | тот же хэндл | пересобирает экран целиком; не функция — ошибка `gwe.ui: screen:build expects a function` |
| `screen:view([props, ]fn)` | пропсы и/или функция | тот же хэндл | `screen:build(function(v) v:view(props, fn) end)` |
| `screen.name` | — | строка | имя экрана, записанное в хэндле |
| `screen:unload()` | — | `bool` | то же, что `gwe.ui.unload(name)` |
| `gwe.ui.unload(name)` | имя экрана | `bool` | убирает экран и его колбэки; `true` — экран был; нестроковое имя — ошибка `gwe.ui.unload: name must be a string` |
| `gwe.ui.advance(dt)` | секунды (число) | `bool` | продвигает анимации всех экранов; `true` — что-то изменилось. В приложении это делает хост раз в кадр, из Lua доступно для тестов |

Сборка транзакционная: вызов открывает транзакцию (`_screen_begin`), ошибка в функции сборки её откатывает (`_screen_abort`) и пробрасывается в Lua, успешная сборка коммитится (`_screen_commit`). Вторая сборка поверх незакрытой — ошибка `gwe.ui.screen: a screen build is already in progress`. Хэндл сравнивать и сериализовать не нужно — он живёт только внутри Lua.

### Узлы: построитель `v`

В функцию сборки приходит построитель `v` (корень дерева). Его методы-узлы возвращают числовой id узла; дети строятся только через функцию-аргумент у `view`, `scroll` и `modal`. Функции в пропсах перехватываются прелюдией и в натив не уходят.

| Метод | Что строит | Особенности |
|---|---|---|
| `v:view([props, ]fn)` | контейнер (flex/grid) | `fn(child)` получает построитель детей |
| `v:text(a, b)` | текст | `a` строкой — это `text`, `b` — пропсы; иначе `a` — таблица пропсов (`text` и/или `runs`) |
| `v:button(a, b)` | кнопка | `a` строкой — подпись (`text`) |
| `v:image(a, b)` | картинка | `a` строкой — `texture`; без `texture` ошибка ``gwe.ui.image: `texture` string prop is required`` |
| `v:spacer(props)` | распорка | — |
| `v:scroll([props, ]fn)` | прокручиваемая область | `fn(child)` — содержимое |
| `v:modal([props, ]fn)` | модальное окно | `fn(child)` — содержимое |
| `v:virtual_list(props)` | виртуализированный список | раскладываются и рисуются только видимые строки |
| `v:slider(props)` | ползунок | — |
| `v:checkbox(props)` | флажок | — |
| `v:tabs(props)` | вкладки | — |
| `v:tooltip(props)` | всплывающая подсказка | пропс `visible` управляет самой подсказкой, узел остаётся видимым |
| `v:edit_box(a, b)` | поле ввода (`edit_box`) | `a` строкой — начальный `text`, `b` — пропсы; без строки `a` — таблица пропсов (`text` и остальное) |
| `v:combo_box(props)` | выпадающий список (`combo_box`) | — |
| `v:progress_bar(props)` | полоса прогресса (`progress_bar`) | — |

Пропсы — одна таблица; не таблица — ошибка Lua `gwe.ui: props must be a table, got <тип>`. Цвета: строка `"#rgb"`, `"#rrggbb"`, `"#rrggbbaa"` или таблица `{r, g, b[, a]}` (компоненты `0..1`), в том числе позиционным массивом `{r, g, b [, a]}`. Размеры: число (`dp`) или строка `"50%"`, `"100vw"`, `"50vh"`, `"12dp"`, `"auto"`.

Общие пропсы узла (одинаковы для всех типов):

| Пропс | Что это |
|---|---|
| `id` / `name` | стабильное имя узла (строка); по нему работают сеттеры, геттеры и колбэки. Приоритет у `name` |
| `width`, `height`, `min_width`, `max_width`, `min_height`, `max_height` | размеры (число или строка-размер) |
| `direction` | `"row"` или `"column"` (синоним `col`); `row = true` — то же, что `direction = "row"` |
| `wrap`, `gap`, `grow`, `shrink`, `aspect_ratio` | перенос строк, зазор, растяжение/сжатие, соотношение сторон |
| `align` / `align_items` | `start`, `center`, `end`, `stretch` |
| `justify` / `justify_content` | `start`, `center`, `end`, `space_between` |
| `display` | `flex` или `grid` |
| `grid_columns` / `columns`, `grid_rows` / `rows` | массивы размеров колонок и строк сетки |
| `background` | цвет фона |
| `border`, `border_color` | `border` — толщина, цвет или `{width, color}`; толщина без цвета — ошибка |
| `radius` / `border_radius`, `padding` | скругление; `padding` — число или `{all}` / `{x, y}` / `{left, top, right, bottom}` |
| `font`, `font_family`, `font_size`, `font_weight` / `weight` | шрифт и его параметры |
| `color` / `text_color`, `text_align`, `text_wrap`, `ellipsis`, `max_lines` | цвет текста (`left`/`center`/`right`), перенос (`wrap`/`nowrap`), многоточие, предел строк |
| `anchor`, `anchor_offset`, `offset_x`, `offset_y` | якорь: имя (`top_left`, `top_right`, `bottom_left`, `bottom_right`, `center`, `top`, `bottom`, `left`, `right`) или таблица `{h, v, x, y}`, плюс смещение |
| `when`, `when_style` | адаптивный вариант и стиль: `when` — таблица с одним из полей `min_width`, `max_width`, `min_height`, `max_height`; `when_style` — таблица стиля |
| `clip_children`, `visible`, `pointer_events`, `focusable` | обрезка детей, видимость, приём событий мыши, фокус |
| `texture_size`, `nine_slice`, `tint` | размер текстуры (`w` или `width`, `h` или `height`); nine-slice — число или таблица с полями `left`, `top`, `right`, `bottom` (кратко `l`, `t`, `r`, `b`); `tint` — цвет подкраски |
| `states` | таблица состояний: ключи `normal`, `hover`, `pressed`, `focus`, `disabled`, значения — таблицы стиля (те же ключи стиля: `background`, `border`, `padding`, `font_size`, `color` и т. д.) |

Пропсы конкретных узлов:

| Узел | Пропсы |
|---|---|
| `text` | `text` (строка), `runs` — массив фрагментов: строка или таблица с полями `text` (или `label`), `color` (или `text_color`), `size_scale` (или `scale`), `weight` (или `font_weight`); `text` узла — склейка текстов фрагментов. `size_scale` больше нуля (зажимается в `0.05..16`) |
| `image` | `texture` (обязателен) |
| `button` | `text` или `label` (подпись) |
| `scroll` | `offset` (0), `offset_x` (0), `scrollbar` (`true`), `horizontal` (`false`) |
| `virtual_list` | `items` (массив строк), `row_height` (20), `offset`, `selected` (неотрицательный индекс строки), `overscan`, `font_size` |
| `slider` | `min` (0), `max` (1), `value` (`min`), `step` (0) |
| `checkbox` | `label` или `text`, `checked` (`false`) |
| `tabs` | `tabs` (массив строк), `active` (0), `tab_height` |
| `modal` | `open` (`false`), `backdrop` (цвет), `animated` (`bool`), `close_on_backdrop` (`bool`) |
| `tooltip` | `text` или `lines` (массив строк, склеивается через `\n`), `visible` (`bool`), `delay` (число) |
| `edit_box` | `text` (строка, `""`), `placeholder` (строка, `""`), `max_chars` (неотрицательное целое, `0` — без предела), `allowed` (строка допустимых символов; пустая — любые печатные), `blink_period` (секунды мигания каретки, `1.0`; `0` — каретка не мигает) |
| `combo_box` | `items` (массив строк), `selected` (индекс пункта с нуля; `nil` или вне списка — без выбора), `row_height` (28), `max_visible_rows` (`8`; `0` — показывать все пункты), `font_size` (14) |
| `progress_bar` | `min` (0), `max` (1), `value` (`min`; зажимается в `min..=max`), `thickness` (8), `label` (строка, `""`), `fill` (цвет; без него — `primary` темы) |

### Колбэки

Колбэк — это пропс-функция у узла с `id`/`name`:

| Пропс | Сигнатура | Когда |
|---|---|---|
| `on_click` | `fn(screen, id)` | клик по кнопке |
| `on_change` | `fn(screen, id, value)` | изменилось значение ползунка или текст `edit_box` (`value` — новая строка) |
| `on_checked` | `fn(screen, id, checked)` | переключился флажок; если своего `on_checked` нет, вызывается `on_change` |
| `on_tab` | `fn(screen, id, index)` | сменилась вкладка |
| `on_select` | `fn(screen, id, row)` | выбрана строка списка или пункт `combo_box` (`row` — индекс с нуля) |
| `on_dismiss` | `fn(screen, id)` | закрытие модального окна (Escape или клик по фону) |
| `on_submit` | `fn(screen, id, text)` | `Enter` в сфокусированном `edit_box` |
| `on_cancel` | `fn(screen, id)` | `Escape` в сфокусированном `edit_box` (`value` — `nil`, как у `on_click`) |
| `on_open` | `fn(screen, id, open)` | список `combo_box` открыт (`true`) или закрыт (`false`) |

`screen` — имя экрана строкой, `id` — имя узла. Колбэк-пропс без `id`/`name` — ошибка Lua ``gwe.ui: callback `<ключ>` requires a node `id` or `name` ``; функция в неизвестном пропсе — ``gwe.ui: unknown callback prop `<ключ>` ``.

- Ручная регистрация: `gwe.ui.on(screen, id, kind, fn)` → `true`; `kind` — `"click"`, `"change"`, `"checked"`, `"tab"`, `"select"`, `"dismiss"` (можно с префиксом `on_`). Ошибки: `gwe.ui.on: expected (screen, node_id, kind, fn)`, ``gwe.ui.on: unknown callback kind `<kind>` ``.
- На хэндле: `screen:on(kind, id, fn)` и сокращения `screen:on_click(id, fn)`, `screen:on_change(id, fn)`, `screen:on_checked(id, fn)`, `screen:on_tab(id, fn)`, `screen:on_select(id, fn)`, `screen:on_dismiss(id, fn)`.
- Колбэки полей ввода: `on_change(screen, id, text)`, `on_submit(screen, id, text)`, `on_cancel(screen, id)` у `edit_box`; `on_select(screen, id, index)`, `on_open(screen, id, open)` у `combo_box`; `progress_bar` событий не даёт. `on_change`/`on_select` уже перечислены выше и работают у полей ввода так же.
- Виды колбэков для `gwe.ui.on(screen, id, kind, fn)` и `screen:on(kind, id, fn)` дополнены: `submit`, `cancel`, `open`; сокращения — `screen:on_submit(id, fn)`, `screen:on_cancel(id, fn)`, `screen:on_open(id, fn)`.
- Колбэки зовёт хост, когда дерево экрана выдаёт действие (`LuaUi::send_event`), — то есть из обработки ввода приложения, а не из Lua. Ошибка в колбэке ловится хостом, пишется в лог сообщением ``gwe.ui callback `on_click` failed: ...`` и считается в статистике; остальные действия продолжаются.
- Один узел — один колбэк на вид: повторная регистрация заменяет функцию.

### Сеттеры и геттеры живого дерева

`screen` — имя экрана, `id` — имя узла. Сеттеры возвращают `true`, если значение изменилось (экрана или узла нет — `false`, без ошибки); геттеры возвращают значение или `nil`.

| Функция | Аргументы | Возвращает |
|---|---|---|
| `gwe.ui.set_text(screen, id, text)` | строка | `bool` |
| `gwe.ui.set_runs(screen, id, runs)` | массив фрагментов (как пропс `runs`) | `bool` |
| `gwe.ui.set_value(screen, id, value)` | число (ползунок) | `bool` |
| `gwe.ui.set_checked(screen, id, checked)` | `bool` (флажок) | `bool` |
| `gwe.ui.set_enabled(screen, id, enabled)` | `bool` | `bool` |
| `gwe.ui.set_visible(screen, id, visible)` | `bool` | `bool` |
| `gwe.ui.set_list_items(screen, id, items)` | массив строк (`virtual_list`) | `bool` |
| `gwe.ui.set_list_len(screen, id, len)` | неотрицательное целое (число строк списка) | `bool` |
| `gwe.ui.set_offset(screen, id, offset)` | число (прокрутка) | `bool` |
| `gwe.ui.set_offset_x(screen, id, offset)` | число (горизонтальная прокрутка) | `bool` |
| `gwe.ui.set_tabs_active(screen, id, active)` | неотрицательное целое (`tabs`) | `bool` |
| `gwe.ui.set_modal_open(screen, id, open)` | `bool` (`modal`) | `bool` |
| `gwe.ui.set_tooltip_visible(screen, id, visible)` | `bool` (`tooltip`) | `bool` |
| `gwe.ui.set_edit_text(screen, id, text)` | строка (`edit_box`; текст обрезается по `max_chars`, курсор подтягивается в текст) | `bool` |
| `gwe.ui.edit_insert(screen, id, text)` | строка (`edit_box`; вставка в позицию курсора, символы фильтруются `allowed` и `max_chars`) | `bool` |
| `gwe.ui.set_edit_cursor(screen, id, cursor)` | неотрицательное целое — байтовое смещение в тексте (`edit_box`) | `bool` |
| `gwe.ui.set_combo_items(screen, id, items)` | массив строк (`combo_box`) | `bool` |
| `gwe.ui.set_combo_selected(screen, id, index)` | целое с нуля или `nil` — снять выбор (`combo_box`) | `bool` |
| `gwe.ui.set_combo_open(screen, id, open)` | `bool` (`combo_box`) | `bool` |
| `gwe.ui.set_progress(screen, id, value)` | число (`progress_bar`; зажимается в `min..=max`) | `bool` |
| `gwe.ui.get_text(screen, id)` | — | строка или `nil` |
| `gwe.ui.get_value(screen, id)` | — | число или `nil` |
| `gwe.ui.get_checked(screen, id)` | — | `bool` или `nil` |
| `gwe.ui.get_enabled(screen, id)` | — | `bool` или `nil` (`false` — состояние `disabled`) |
| `gwe.ui.get_visible(screen, id)` | — | `bool` или `nil` |
| `gwe.ui.get_offset(screen, id)` | — | число или `nil` |
| `gwe.ui.get_offset_x(screen, id)` | — | число или `nil` |
| `gwe.ui.get_tabs_active(screen, id)` | — | целое или `nil` |
| `gwe.ui.get_modal_open(screen, id)` | — | `bool` или `nil` |
| `gwe.ui.get_tooltip_visible(screen, id)` | — | `bool` или `nil` |
| `gwe.ui.get_edit_text(screen, id)` | — | строка или `nil` |
| `gwe.ui.get_edit_cursor(screen, id)` | — | целое (байтовое смещение) или `nil` |
| `gwe.ui.get_combo_selected(screen, id)` | — | целое (с нуля) или `nil` |
| `gwe.ui.get_combo_selected_text(screen, id)` | — | строка или `nil` |
| `gwe.ui.get_combo_open(screen, id)` | — | `bool` или `nil` |
| `gwe.ui.get_progress(screen, id)` | — | число или `nil` |

Те же операции есть методами хэндла (имя экрана подставляется само): `screen:set_text(id, text)`, `screen:set_runs(id, runs)`, `screen:set_value(id, value)`, `screen:set_checked(id, checked)`, `screen:set_enabled(id, enabled)`, `screen:set_visible(id, visible)`, `screen:set_list_items(id, items)`, `screen:set_list_len(id, len)`, `screen:set_offset(id, offset)`, `screen:set_offset_x(id, offset)`, `screen:set_tabs_active(id, active)`, `screen:set_modal_open(id, open)`, `screen:set_tooltip_visible(id, visible)`, `screen:get_text(id)`, `screen:get_value(id)`, `screen:get_checked(id)`, `screen:get_enabled(id)`, `screen:get_visible(id)`, `screen:get_offset(id)`, `screen:get_offset_x(id)`, `screen:get_tabs_active(id)`, `screen:get_modal_open(id)`, `screen:get_tooltip_visible(id)`.

Методы хэндла для полей ввода (имя экрана подставляется само): `screen:set_edit_text(id, text)`, `screen:edit_insert(id, text)`, `screen:set_edit_cursor(id, cursor)`, `screen:set_combo_items(id, items)`, `screen:set_combo_selected(id, index)`, `screen:set_combo_open(id, open)`, `screen:set_progress(id, value)`, `screen:get_edit_text(id)`, `screen:get_edit_cursor(id)`, `screen:get_combo_selected(id)`, `screen:get_combo_selected_text(id)`, `screen:get_combo_open(id)`, `screen:get_progress(id)`.

`get_text` для `edit_box` по-прежнему возвращает `nil` (он читает `text`/`button`/`checkbox`/`tooltip`) — текст поля ввода читается `get_edit_text`.

Ошибки типов поднимает натив:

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

### Темы

| Функция | Аргументы | Возвращает | Примечания |
|---|---|---|---|
| `gwe.ui.theme(tokens)` | таблица токенов | `true` | накладывает токены на текущую тему; сразу применяется ко всем живым экранам и к идущей сборке |
| `gwe.ui.theme(name, tokens)` | имя темы, таблица токенов | `true` | то же плюс запоминает набор под именем (для `gwe.ui.set_theme(name)`) |
| `gwe.ui.set_theme(name)` | имя | `true` | применяет запомненный набор; ошибка ``gwe.ui.set_theme: unknown theme `<имя>` `` |
| `gwe.ui.set_theme(tokens)` | таблица токенов | `true` | применяет набор |

Токены (все необязательные): цвета — `background`, `surface`, `surface_alt`, `primary`, `primary_hover`, `primary_pressed`, `text`, `text_muted`, `border`, `accent`, `focus_ring`, `disabled_bg`, `disabled_text`; шрифт — `font_family` (строка), `font_size_small`, `font_size_body`, `font_size_title`; отступы — `spacing_xs`, `spacing_sm`, `spacing_md`, `spacing_lg`; радиусы — `radius_small`, `radius_medium`, `radius_large`. Вложенная таблица `tokens = {...}` разворачивается. Не таблица — ошибка `gwe.ui.theme: expected a tokens table`.

### Hot reload и откат

Hot-reload экрана идёт со стороны хоста (Rust): `LuaUi::load_screen(name, "scripts/ui_demo/main.lua")` перечитывает скрипт из VFS и выполняет его; `LuaUi::reload_screen(name)` перечитывает скрипт, из которого экран последний раз собирался; `LuaUi::unload_screen(name)` убирает экран. При ошибке компиляции или выполнения скрипта откатываются дерево, имена узлов и Lua-колбэки (`reload_errors` в статистике). `LuaApi::reload_module_vfs` тоже снимает снимок экранов, поэтому неудачная перезагрузка модуля оставляет прежний UI. Из Lua hot-reload не запускается — только `gwe.ui.unload(name)`.

### Пример: экран с кнопкой, ползунком и HUD

```lua
local mod = { clicks = 0 }

-- Токены темы: применяются сразу и к будущим сборкам.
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

-- Отдельный лёгкий экран: текст обновляется из события, дерево не пересобирается.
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

Запуск в приложении: `gwe.exe --root <папка игры> --level factory --ui-lua ui_demo --ui-screen ui_demo_example` (`--ui-screen` необязателен: без него рисуется экран с именем модуля; `--ui-hud` добавляет HUD приложения, `--ui-lang eng` — английскую таблицу строк для `gwe.loc`).

### Ограничения `gwe.ui`

- При запуске `--ui-lua` модуль работает с копиями состояния игрока, инвентаря, привязок и параметров. Чтение видит сделанные изменения. Запись файлов и сохранение привязок (включая операции с автосохранением) недоступны до проверки экрана. Если регистрация прервана, изменения и обработчики отбрасываются. Это правило относится только к запуску.
- В этой VM JIT выключен. На один вызов со стороны хоста отведено 20 млн инструкций Lua или 2 секунды, в зависимости от того, какой предел достигнут первым. Нативный вызов завершается самостоятельно. После превышения лимита Lua не сможет начать следующую операцию с состоянием хоста в рамках этого вызова.
- Перед первым кадром приложение учитывает изменения параметров рендера из модуля, загрузки и `--exec`. Если параметр уже использован для создания ресурсов или запуска игры, журнал сообщает о необходимости перезапуска.
- Экран — только из скрипта модуля: `scripts/<module>/main.lua` вызывает `gwe.ui.screen(...)` при загрузке; приложение (`--ui-lua <module>`) требует, чтобы нужный экран существовал, иначе пишет ошибку со списком зарегистрированных экранов.
- `gwe.ui` только строит дерево: текстуры и шрифты подставляет хост из ассетов приложения (`gamedata/textures`, `gamedata/fonts`), из Lua пути к файлам не читаются. Слои (`handle.layer`) и перевод экранов между слоями пока не подключены.
- Сборка синхронная и выполняется на потоке VM в момент вызова (загрузка модуля, перезагрузка, ручной `gwe.ui.screen`), а не в кадре; дробить сборку на кадры нельзя — на время сборки действует одна транзакция, вложенный `gwe.ui.screen` из колбэка или сборки даёт ошибку `a screen build is already in progress`.
- Узел вне сборки — ошибка `gwe.ui: no screen build in progress (call gwe.ui.screen)`; дублирующийся `id` в экране — ``gwe.ui: duplicate node id `<имя>` in screen `<экран>` ``; пустой `id`/`name` — ``gwe.ui: node `id`/`name` must not be empty``.
- Родитель узла берётся из текущей позиции в сборке (корень — `NodeId 0`), вернуть узел в другого родителя нельзя: дерево строится заново целиком.
- Тексты узлов не локализуются автоматически — передавайте `gwe.loc("id", "fallback")`; шрифты берутся из `gamedata/fonts` (их набор задаёт приложение).
- HUD, инвентарный оверлей и панель диалога приложения рисуются Rust-кодом, а не через `gwe.ui`: из Lua они недоступны, но читают то же состояние `gwe.actor.*` / `gwe.inventory.*` / `gwe.dialogs.*`. Строки самого `gwe-ui` (`Choose`, `Close`, `[locked]`, `(final)`) английские — локализации у него нет.
- Для отладки из консоли приложения доступна команда `lua <код>` (работает в VM UI-прохода); `print` в VM нет — используйте `gwe.log(...)`, возвращаемое значение команда выводит сама.
- Поля ввода (`edit_box`, `combo_box`, `progress_bar`) — только состояние в дереве. Символы в `edit_box` приходят из события хоста `UiEvent::Text(TextInput::...)` (у `UiEvent::Text` есть `Insert(char)`, `Backspace`, `Delete`, `Left`, `Right`, `Home`, `End`, `Clear`), его передаёт `LuaUi::send_event`; из Lua доступны сеттеры `set_edit_text`, `edit_insert`, `set_edit_cursor` — они колбэки не вызывают. Приложение (`--ui-lua`) пока шлёт в экран только клавиши (`UiEvent::Key`), без символьного ввода, поэтому набрать текст в `edit_box` в игре нельзя: работают фокус по клику, `Enter` (`on_submit`), `Escape` (`on_cancel`) и сеттеры из Lua.
- `gwe.ui.set_edit_cursor` возвращает `true`, когда курсор действительно сдвинулся (запрошенное смещение зажато в длину текста и выровнено на границу символа UTF-8); повтор того же смещения — `false`. Позиция курсора — байтовое смещение в UTF-8, а не номер символа.
- Индексы `selected`, `set_combo_selected`, `get_combo_selected` и значения `row`/`index` в `on_select` — с нуля (0 = первый пункт), хотя массивы в Lua нумеруются с единицы: пункт `selected + 1`.

## `gwe.net` — сеть

Мост Lua к сетевой сессии движка (волна 22C, протокол v4; транспорт, интенты и авторитет — `docs/net.md` §11). Таблица `gwe.net` существует всегда: без активной сессии (`--host`/`--connect`) функции безопасны, возвращают `false`/`nil`/`0`, а `rpc`/`rpc_to` возвращают `nil, "no active network session"`.

### Состав `gwe.net`

| Функция / поле | Что делает |
|---|---|
| `is_server()` / `is_client()` | `true` на хосте / на подключённом клиенте; `false` без сессии |
| `local_peer()` | id локального пира (хост — `0`, клиент — выданный `1..N`) или `nil` |
| `peers()` | массив таблиц `{id, name, ping, rtt}` (пинг/ппг в мс, `0` до первого обмена) |
| `stats()` | таблица счётчиков: `rpc_sent`, `rpc_recv`, `rpc_dropped`, `events_recv`, `events_dropped`, `rpc_sent_wire`, `rpc_send_failed` |
| `rpc(name, ...)` | клиент → хост (или хост → всем клиентам) RPC; `true` при постановке в очередь или `nil, err` |
| `rpc_to(peer, name, ...)` | RPC конкретному пиру (клиент — серверу `0`; хост — id клиента); ошибки аргументов — `nil, err` |
| `on_rpc(name, fn)` | подписка `fn(sender, ...)`; возвращает индекс хендлера |
| `off_rpc(name[, fn])` | снимает один хендлер (по функции) или все; возвращает `true`/`false` |
| `rpc_handlers(name)` | число активных хендлеров имени |
| `MAX_ARGS=8`, `MAX_STRING_BYTES=256`, `MAX_NAME_BYTES=64` | публичные лимиты аргументов/строк/имени RPC |

Аргументы RPC: только string (UTF-8 ≤ 256 байт), конечное число (не NaN/∞) и boolean; до 8 штук; имя — `1..=64` байт из `[A-Za-z0-9_.:-]`. Неверные значения отклоняются с понятным текстом ошибки и ничего не ставят в очередь. Очереди ограничены (64 исходящих, 128 входящих RPC, 256 событий): переполнение отбрасывает самый старый элемент и учитывается в `stats()`.

### Именованные сетевые события

Хост проверяет интенты клиентов (`Fire`, `Reload`, `Interact`, `Use`, `Pickup`) и рассылает авторитетные события; Lua получает их через `gwe.events.on(name, fn)` на обеих сторонах (у клиента событие приходит после применения к реплике):

| Событие | Поля |
|---|---|
| `net_damage` | `target`, `amount`, `source` |
| `net_death` | `target`, `killer`, `killer_object` |
| `net_item_picked` | `item`, `peer`, `section` |
| `net_sound` | `source`, `kind`, `x`, `y`, `z`, `radius` |
| `net_anim_event` | `object`, `clip`, `phase` |
| `net_intent_rejected` | `seq`, `peer`, `kind`, `code`, `reason` (локально у хоста и у клиента, получившего `IntentReject`) |

### Пример: `mp_demo`

Образец `samples/mods/mp_demo/main.lua` (копируется в `<root>/gamedata/scripts/mp_demo/main.lua`) показывает минимальный сетевой мод:

```lua
gwe.net.on_rpc("ping", function(sender, nonce)
    gwe.net.rpc_to(sender, "pong", nonce) -- эхо
end)
gwe.net.on_rpc("chat", function(sender, text)
    gwe.events.emit("net_chat", { peer = sender, text = tostring(text) })
end)
gwe.events.on("net_damage", function(ev) mod.events.net_damage = mod.events.net_damage + 1 end)
if gwe.net.is_client() and tick % 120 == 0 then
    gwe.net.rpc("ping", tick)
end
```

Мод также регистрирует экран `mp_demo` (`gwe.ui.screen`), поэтому запускается с `--ui-lua mp_demo --ui-hud`: панель показывает счётчики событий, а HUD-бейдж (`NET {host|client} {connected|connecting} | peers N/M | ping X ms | drops K`) — состояние сессии. Хендлеры `on_rpc`/`gwe.events.on` принадлежат модулю и снимаются при выгрузке/hot-reload; без сети модуль ничего не делает и не создаёт исходящих вызовов.

### Ограничения `gwe.net`

- RPC не маршрутизируется между клиентами: клиент отправляет только хосту (`rpc`/`rpc_to(0, ...)`), хост — любому клиенту или всем сразу.
- Полезная нагрузка RPC — только строки/числа/булевы значения (до 8 позиционных аргументов); таблиц, вложенных значений и бинарных данных нет.
- `peers()` на хосте не содержит самого хоста (только клиенты); на клиенте — сервер (`id=0`) и остальные клиенты, известные из `PlayerStates`.
- `net_intent_rejected` — локальное уведомление Lua, а не широковещательное событие шины; при отказе хост шлёт адресный `IntentReject` только этому клиенту.
- Именованные события идут в надёжном упорядоченном канале; при переполнении очередей `gwe.net.stats()` фиксирует потери (`events_dropped`, `rpc_dropped`).

## Чего в Lua API ещё нет

Раздел перечисляет то, чего в Lua-машине GWE **не зарегистрировано**: таких таблиц и функций нет, вызов даст `attempt to index a nil value`. Список нужен, чтобы не путать планы с реальным API.

| Чего нет | Что есть вместо | Статус |
|---|---|---|
| `gwe.weather.*` (`clouds`, `set_clouds`) | `plans/38-clouds-and-weather.md` — только предложение | запланировано; погода настраивается через `gwe.cvars` (`r_clouds`, `r_cloud_shadow`, `r_cloud_density`, `r_cloud_opacity`, `r_rain`, `r_sky`, `r_weather`, `r_weather_hour`) |
| `gwe.configs.*` | `crates/gwe-lua-api/src/configs.rs` — это внутренний Rust-хендл `LazyConfigs` (один ленивый разбор `ConfigDb` для экипировки и торговли), а не Lua-модуль | нет: сырые конфиги из Lua не читаются. Открыто: `gwe.items.*` (реестр предметов), `gwe.actor.*` (экипировка и апгрейды), `gwe.trade.trader(id)` |
| `gwe.world.*` | `crates/gwe-lua-api/src/world.rs` — `WorldView` (снимок для `gwe.entity` / `gwe.entity_pos`) | нет: мир доступен только этими двумя функциями и событиями `entity_moved` / `goal_reached` |
| `gwe.hud.*`, `gwe.app.*`, `gwe.console.*` | HUD, инвентарный оверлей, панель диалога и консоль — Rust-код приложения | нет; HUD только читает то же состояние `gwe.actor.*` / `gwe.inventory.*` |
| `gwe.timer.*`, `timer_bus` | `gwe.command("set_timer", ...)` + событие `timer` | нет: таймер один, через команду |
| `RegisterScriptCallback`, X-Ray-callbacks (`actor_binder:update`, `on_game_load`, `on_actor_first_update` и т. п.), `addons.*`, `data_bus` | API мода на xray-16 (вики `gw-site`) | нет: у GWE свой Lua-слой. Аналог подписки — `gwe.on` (события адаптера) и `gwe.events.on` (именованные события игры) |
| `xr_logic`, `xr_effects`, `xr_conditions` (X-Ray-совместимые таблицы скриптов) | слой `gwe.logic` / `gwe.ai` | нет; см. «`gwe.logic`, `gwe.ai` — схемы поведения и селекторы» |
| `gwe.command` в UI-хосте (`--ui-lua`) | `crates/gwe-app/src/ui_lua_app.rs` | работает только `log`; `move_to`, `set_goal`, `set_timer` отбрасываются с предупреждением (в UI-проходе нет симуляции) |
| hot-reload экрана из Lua | `crates/gwe-lua-api/src/ui/mod.rs` | из Lua нет: `load_screen` / `reload_screen` / `unload_screen` — методы Rust-API (`LuaUi`), из Lua доступен только `gwe.ui.unload(name)` |
| сохранение/загрузка в приложении: команды `save`/`load`, `--save/--load`, меню слотов, автосейв, F5/F9, вызов хуков движком | `crates/gwe-lua-api/src/save/mod.rs` (`LuaSave`), `docs/saves.md` §7.4 | из Lua `gwe.save.*` работает (этап 44C), но движок сам хуки не зовёт: `collect_save_sections` / `invoke_load_hooks` — Rust API `LuaApi::save()`, в `gwe-app` / `gwe-headless` не подключены (этапы 44A/44D/44E) |

Внутренние имена (с подчёркиванием) контрактом не являются: их зовут движок и прелюдии, модулям они не нужны — `gwe._entity_info`, `gwe.events._subs` / `_dispatch` / `_drop_module`, `gwe.ai._drop_module` / `_invoke_selector`, `gwe.dialogs._drop_module`, `gwe.alife._state` / `_set`, `gwe.actor._*`, `gwe.inventory._*`, `gwe.logic._*`, `gwe.trade._*`, `gwe.cvars._*`, `gwe.input._*`, `gwe.classes._*`, `gwe.save._*`, `gwe.ui._callbacks` / `_callbacks_old` / `_themes` / `_Builder` / `_Screen` / `_screen_begin` / `_node_add` / `_screen_abort` / `_screen_commit` / `_apply_theme` / `_remove_screen` / `_dispatch` / `_rollback_callbacks` / `_forget_callbacks` / `_run_source`.

Сценарий может вызвать `gwe.quests.bind_story(story_id, home_level, entity_id, generation)` при создании сюжетного НПС. Используйте исходную карту, идентификатор и поколение из события симуляции. Повтор той же привязки возвращает `true`, конфликт — `false`. Привязка хранится в сохранении кампании, имеет приоритет над CSV и не меняет цель в журнале. КПК проверяет живой экземпляр с учётом перехода.
