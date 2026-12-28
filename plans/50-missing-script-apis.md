# 50. Отсутствующие в GWE X-Ray-скриптовые API: разбор, объём, дизайн

> **Статус на 28.12.2026 — Реализовано** · [Сводка](README.md#status) · `becdfb2`
>
> Разбор 12 API завершён. Есть `db`/`ScriptStore`, ini, VFS, lfs, require, монотонное время, `StoryIndex` и новые узлы Lua UI.
>
> **Границы реализации**
>
> Открыты `gwe.level`, CTime, поиск story-объектов из Lua, `sound_object`, патрули, отношения, перенос интерфейсов и адаптер `pstor`. Marshal и исключённые методы форка вне объёма.
>
> Проверено по [`lua-api/xray_compat.rs:145`](../crates/gwe-lua-api/src/xray_compat.rs#L145), [`lua-api/ui/fields.rs:1`](../crates/gwe-lua-api/src/ui/fields.rs#L1).

Аналитический отчёт (без правок кода). Создан только этот файл.
Срез: **2026-12-26, ~10:10** (включая незакоммиченные файлы W0-агента в `gwe-script-lua`/`gwe-lua-api`).

**Вопрос:** 12 API/механизмов, которых нет в Lua-машине GWE: `level`, `db`, `story_object`,
`system_ini`/`ini_file`, `sound_object`, `get_hud`/`CScriptXmlInit`, игровое время
(`game.get_game_time()`/`time_global`/`level.get_time_*`), `pstor`/`set_save_marker`,
`relation_registry`, `game_graph`, `patrol`, `require`. Что это, где/зачем в GlobalWar, что
взять/адаптировать/переписать/не тащить, и архитектура (главный вопрос — `db`).

---

## 0. TL;DR

1. **Все 12 — движковые глобалы xray-16, а не Lua-скрипты.** `level` — `xrGame/level_script.cpp:1315+`;
   `ini_file`/`system_ini()` — `xrServerEntities/script_ini_file_script.cpp:118-292`;
   `sound_object` — `xrGame/script_sound_script.cpp:36`; `get_hud()` — `xrGame/UIGameCustom_script.cpp:65`;
   `CScriptXmlInit` — `xrGame/ScriptXMLInit.cpp:366`; `game_graph()` — `xrAICore/Navigation/game_graph_script.cpp:78`;
   `patrol` — `xrAICore/Navigation/PatrolPath/patrol_path_params_script.cpp:23`;
   `time_global()` — `xrEngine/device.cpp:1238`; `game.*`/`CTime`/`relation_registry` — `xrGame/level_script.cpp:1716-1841`,
   `xrGame/xr_time.cpp:20`. **Исключение — `db`**: это обычный Lua-файл `db.script` (160 строк), а не движок.
2. **Суммарный объём 12 API в GW:** ≈ 7 900 обращений в ≈ 300 файлах из 569; «ядро» — `db` (3 983 / 291),
   `level` (1 061 / 162), `time_global` (495 / 138), `require` (169 / 97), `system_ini`/`ini_file` (257 + 75 / ~110),
   `game.get_game_time` (146 / 40), `set_save_marker` (152 / 36), `get_story_object*` (120 / 24),
   `game_graph()` (118 / 52), `patrol(...)` (114 / 42), `sound_object(...)` (91 / 36), `get_hud()` (84 / 40),
   `CScriptXmlInit()` (66 / 59), `relation_registry` (53 / 10), `pstor` (54 / 9).
3. **`level` — 122 метода, но только 58 стандартных X-Ray** (906 вызовов). Остальные 64 — самодельные
   экспорты форка GW (155 вызовов: `command_*`, `evolution_*`, `survival_*`, `ui_preview_*`, `draw_*`,
   `weather_lock*`, `objects_in_radius`, …). Их переносить целиком не нужно — это отдельные фичи GW-движка.
4. **`db` — не одна таблица, а 46 полей**; реальная «шина состояния» — `db.actor` (2 408 / 242 файла) и
   `db.storage[id]` (1 140 / 140). **GW сам уже не смог жить с единой таблицей:** в форке есть
   `npc_storage_bridge.script` (168 строк) + `xray-16/src/xrGame/addon_storage.cpp` (960 строк, ~120
   зеркалируемых ключей): поля `db.storage[id]` зеркалируются в движок, чтобы нативные оценщики/плагины
   читали их без Lua. Это готовый прецедент варианта **D** (данные на сущности + `db` как фасад) — его и
   рекомендую (см. §3.5).
5. **`db.storage[id]` — не «просто таблица»:** 18 файлов присваивают `db.storage[id] = {...}` (в `bind_*`
   на `net_spawn`), 8 файлов итерируют `pairs(db.storage)`, 102 файла читают 588 полей записи
   (`object` 180, `pstor` 34, `wounded` 25, `active_scheme` 20, `state_mgr` 17, `pstor_ctime` 15, …),
   а `db.actor` — это game-object userdata с 87 методами и записью полей (`db.actor.health = 1`).
6. **Игровое время в GWE отсутствует как понятие:** `docs/saves.md:541` — «Календаря/игровых суток в GWE нет»,
   `game_time_ms` — производное от тика. W0-shim сейчас даёт `time_global() = gwe.time()*1000` — это
   **время с открытия VM, а не игровое** и сбрасывается при перезагрузке API. Для GW нужны две разные вещи:
   монотонный `time_global()` (мс от старта процесса, не игровое) и игровое время `game.get_game_time()`/`CTime`
   (сохраняемое, с `diffSec`/`get`/`set`, 50 вызовов `:diffSec`).
7. **`system_ini`/`ini_file` — 960 вызовов методов + 1 096 вызовов `_ex`** (`r_string_ex`/`r_float_ex`/`r_bool_ex`
   — это **Lua-надстройка** в `_g.script:2549-2640`, мемоизированная в `ini_cache[ini]`). Проксировать
   поверх `gwe-assets::LtxDocument`/`gwe-configs::ConfigDb`; `system_ini()` обязан быть **синглтоном**
   (иначе `ini_cache[ini]` не попадает и течёт). Запись (`save` 112, `w_string` 3, `ini_file_ex`,
   `save_at_end`/`set_readonly`/`truncate`/`remove_line`) нужна редактору фракций и опциям.
8. **`get_hud()`/`CScriptXmlInit` — не шимится.** В GWE нет виджетного рантайма X-Ray: `gwe.ui` — декларативные
   экраны (12 видов узлов), `gwe-ui-xray` — только XML→layout→draw (без интерактива и колбэков). Портировать
   на `gwe.ui` (решение владельца, план 49 §7.3): 46 XML-файлов, 253 `AddCallback` в 54 файлах,
   337 `ui_events.*` (20 имён). `gwe-ui-xray` переиспользовать как загрузчик ассетов (XML, текстуры, шрифты, строки).
9. **`require` уже закрыт W0-загрузчиком (в дереве, не закоммичен):** `gwe-script-lua/src/{fs,loader,loader_lua}.rs`
   дают `_G`-ленивую загрузку `scripts/<name>.script|.lua|/main.lua`, `package.path` с шаблоном
   `scripts/?/main.lua`, кэш `package.loaded`, обнаружение циклов, VFS-`io`, `dofile`/`loadfile`,
   `package.preload` для `lua_extensions`/`marshal` (→ `nil`). Главное открытое место: **`marshal = nil`
   ⇒ `USE_MARSHAL = false` ⇒ весь путь сохранения GW (`alife_storage_manager`) отключён** (§6.4).
10. **Приоритеты:** W0 — `level.name/object_by_id/vertex_*` + `time_global`/`game.get_game_time` + `db.actor`
    + `db.storage[id]` + чтение LTX; W1 — запись LTX + `story_object` + `gwe.configs`; W2 — `get_hud`→`gwe.ui`,
    `sound_object`→`gwe.audio`, `pstor`/`set_save_marker`; W4 — `game_graph`/`patrol`/ALife-объекты;
    W5 — `marshal` и сейв-секции. Матрица — §7.

---

## 1. Сводная таблица по 12 API

Обозначения: `hits/files` — обращения к корню API и число файлов (регулярки по 569 `.script` эталона GW,
комментарии и строки вырезаны; погрешность ±5 % к плану 49 §3.1, где счёт был другим — см. §8.3).
Сложность: S ≤ 1 волны, M 1–2, L 2–4, XL > 4 (шкала плана 46/49).

| # | API | Что это в xray-16 (источник) | GW: hits / files | Топ-методы/поля | GWE сейчас (срез 10:10) | Вердикт | Сложн. / главный риск |
|---|---|---|---|---|---|---|---|
| 1 | `level` | Глобал-таблица `level` (`xrGame/level_script.cpp:1315-1684`), ~250 экспортов: объекты по id, вершины/граф, карта-споты, эффекторы камеры/пост-эффекты, время/погода, ввод/индикаторы, ray-pick; +64 самодельных GW-экспорта | 1 061 / 162 (122 метода) | `object_by_id` 170/65, `name` 82/42, `present` 58/26, `get_time_hours` 55/17, `map_has_object_spot` 51/20, `map_remove_object_spot` 42/21, `vertex_id` 40/25, `add_cam_effector` 30/11, `add_pp_effector` 29/16, `vertex_in_direction` 26/13, `vertex_position` 24/14, `map_add_object_spot` 23/13, `get_time_factor` 22/7, `ray_pick` 12/7 | **нет**; W0-shim: `level.name()` = `gwe.level.name()`, остальное — warning-заглушки → `nil` | **экспортировать из движка** (тонкий `gwe.level.*`), часть — на подсистемы GWE; GW-форковые `command_*`/`evolution_*`/`ui_preview_*` — **не тащить** | **L** / карты-спотов, эффекторов, погоды, `objects_in_radius` в GWE нет; `object_by_id` — только **online**-объекты |
| 2 | `db` | **Не движок**: Lua-файл `db.script` (160 строк) — таблица состояния мода + `_g`/`utils`/`bind_*`/`xr_logic` | 3 983 / 291 (46 полей) | `actor` 2 408/242, `storage` 1 140/140, `offline_objects` 74/10, `used_level_vertex_ids` 64/11, `OnlineStalkers` 50/9, `zone_by_name` 29, `actor_binder` 22/8, `spawned_vertex_by_id` 20, `sound` 19, `anomaly_by_name` 14 | **нет**; W0-shim: заглушка `db` (`actor`-прокси на `gwe.actor`/`gwe.dialogs`, пустые `storage`/`OnlineStalkers`/`offline_objects`) | **гибрид C/D**: данные на сущности/подсистеме + `db` — метатабличный фасад; `db.actor` — прокси на `gwe.actor`; `db.storage[id]` — таблица записи с прокси-полями | **L** / 18 файлов пишут `db.storage[id] = {}`, 8 итерируют `pairs(db.storage)`, `db.storage[id].object` — userdata (180) |
| 3 | `story_object` | `alife():story_object(story_id)` (`xrGame/alife_simulator_script.cpp:740`, реестр `xrGame/alife_story_registry.cpp`); `story_id` объекта хранится в серверном объекте и в спавне | 120 / 24 (`get_story_object` 85/17, `get_story_object_id` 35/11) | `xr_effects` 40+10, `xr_conditions` 17+9, `bind_door_labx8` 6, `axr_beh` 3, `ph_minigun` 3, `task_functor` 3, `pda` 2, `surge_manager` 2 | **нет**; shim: `get_story_object()` → `nil`, `get_story_object_id()` → `nil` | **экспортировать из движка** (`gwe.alife.story_object(id)`, `story_id_of(obj_id)`) + оставить Lua-реестр GW `story_objects.script` (198 строк) | **S–M** / story_id есть только в спавне (`all.spawn`/`level.spawn`) — нужен парс; у одного объекта бывает несколько story_id (см. `id_story_multi`) |
| 4 | `system_ini`/`ini_file` | `class_<CScriptIniFile>("ini_file")` + `system_ini()`/`game_ini()`/`openxray_ini()`/`create_ini_file` (`xrServerEntities/script_ini_file_script.cpp:118-292`); методы чтения/записи/итерации секций | `system_ini()` 257/81; `ini_file("…")` 75/52; методы 960/160; `_ex`-вызовы 1 096 | `section_exist` 287, `line_exist` 149, `save` 112, `line_count` 87, `r_float` 75, `r_line` 73, `r_bool` 55, `r_u32` 42, `r_string` 40, `r_s32` 35, `w_string` 3; `r_string_ex`/`r_float_ex`/`r_bool_ex` — 1 096 (Lua) | **нет**; shim: `system_ini()` → заглушка (`section_exist=false`, `r_string=nil`), `ini_file(path)` → `nil` + warning | **адаптировать тонким прокси** поверх `gwe-assets::LtxDocument`/`gwe-configs::ConfigDb`; `system_ini()` — синглтон; запись — через `gwe.configs` (Rust) | **M** / запись в файлы (редактор фракций, опции, кейбинды), `save_at_end`-семантика, кэш `ini_cache[ini]` |
| 5 | `sound_object` | `class_<CScriptSound>("sound_object")` (`xrGame/script_sound_script.cpp:36`), 21 метод/поле + enum `s2d/s3d/looped` | ctor 91/36; ссылки: `stop` 133, `playing` 86, `play` 74, `play_at_pos` 43, `volume` 47, `length` 16, `play_no_feedback` 16 | `sound_theme` (920 строк) — обёртка `npc_sound`/`actor_sound`/`object_sound`; `xr_sound`, `trx_radio` 15, `mask_hud` 10, `surge_manager` 10, `bind_door_labx8`, `bind_red_forest_bridge` | **нет** (Lua-аудио нет; `gwe-audio` — Rust-микшер) | **экспортировать из движка** `gwe.audio.*` + Lua-обёртка `sound_object` поверх него | **M** / 3D-звук (`play_at_pos(obj,pos,delay,flags)`), `looped`, `play_no_feedback`, `length()`, привязка к объекту |
| 6 | `get_hud`/`CScriptXmlInit` | `get_hud()` → `CUIGameCustom` (`xrGame/UIGameCustom_script.cpp:65`, 9 методов); `CScriptXmlInit` (`xrGame/ScriptXMLInit.cpp:366`, 28 методов) — сборка окон из XML по id | `get_hud()` 84/40; `CScriptXmlInit()` 66/59; `AddCustomStatic` 19/17, `GetCustomStatic` 38/18, `RemoveCustomStatic` 21/12, `AddDialogToRender` 9/8 | 46 XML-файлов (`ParseFile` 55/49), `AddCallback` 253/54 файла, `ui_events.*` 337/60 (20 имён: `BUTTON_CLICKED` 144, `WINDOW_KEY_PRESSED` 50, `STATIC_FOCUS_LOST` 26…); `InitStatic` 368 | **нет**; shim: `get_hud()` → `nil`; `gwe.ui` — 12 видов узлов, `gwe-ui-xray` — XML→layout→draw без интерактива | **не тащить XML-рантайм**, портировать на `gwe.ui` (решение владельца, план 49 §7.3); `gwe-ui-xray` — как загрузчик ассетов | **XL** / 54 файла `ui_*` (25 763 строки) + HUD-скрипты; 253 колбэка и 20 типов `ui_events` |
| 7 | Игровое время | `game.get_game_time()` → `xrTime` (`game.CTime`), `game.time()` (`xrGame/xr_time.cpp:20`, `xrGame/level_script.cpp:1809-1810`); `level.get_time_hours/minutes/days`, `change_game_time`, `get/set_time_factor` (`level_script.cpp:231-260`); `time_global()`/`time_global_async()` (`xrEngine/device.cpp:1238-1245`) | `time_global()` 495/138, `time_global_async()` 80/27, `game.get_game_time()` 146/40, `game.time()` 20/8, `get_time_hours` 55/17, `get_time_minutes` 13/5, `get_time_factor` 22/7, `set_time_factor` 6/2, `change_game_time` 6 | `:diffSec` 50, `:get` 2, `game.CTime()` 9; `time_global` в `gw_command` 23, `xr_danger` 22, `gw_mutant_evolution` 14, `gw_tasks` 13; `time_global_async` — UI-анимации (`ui_mm_opt_main` 11, `gw_survival_menu` 11) | **частично**: `gwe.time()` = сек от открытия VM, `gwe.tick()`; W0: `time_global()` = `gwe.time()*1000`, `game.get_game_time()` → нулевой `CTime`-стаб; календаря нет (`docs/saves.md:541`) | **экспортировать из движка**: `gwe.time.game_ms()` (игровые мс, сохраняемые) + `gwe.time.monotonic_ms()`; Lua-шим `game.CTime`/`game.get_game_time`/`level.get_time_*` | **M** / `time_global()` — **не** игровое время (мс от старта процесса); сбрасывается при reload VM в W0-shim; `CTime` — userdata с out-параметрами |
| 8 | `pstor`/`set_save_marker` | `pstor` — не движок: поле `db.storage[id].pstor` (`utils.save_var/load_var`, `utils.script:969-1035`), сохраняется `alife_storage_manager` (558 строк, `marshal`) или пакетом `xr_logic.pstor_save_all/load_all` (1524 строки, `packet:w_*`); `set_save_marker` — Lua-функция `_g.script:2104-2142` поверх `p:w_tell/r_tell/w_u16/r_u16` | `pstor` 54/9; `set_save_marker` 152/36 (режимы `save` 89 / `load` 90; `check` 88/91 true/false); `save_state` 101/50, `load_state` 100/48 | `xr_logic` 23, `_g` 8, `utils` 5, `alife_storage_manager` 4, `bind_*` по 3–4; `sr_psy_antenna` 8, `xr_sound` 8, `sound_theme` 6 | **частично**: `gwe.save.on_save/on_load`, `gwe.save.write/read`, `w:table/r:table`, `w:raw/r:raw`; движок хуки пока не зовёт (`docs/lua_api.md:1472`) | **адаптировать тонким shim**: `set_save_marker` — на `w:len()/r:remaining()`; `pstor` — на `gwe.save`-блоки; `utils.save_var/load_var` оставить как Lua-слой над `db.storage[id].pstor` | **L** / два несовместимых формата (`USE_MARSHAL` true/false), `marshal` отсутствует (§6.4), хуки движком не зовутся |
| 9 | `relation_registry` | Модуль `relation_registry` (`xrGame/level_script.cpp:1716-1727`): 7 функций над `RELATION_REGISTRY()` (`xrGame/relation_registry.cpp`) — goodwill фракций/объектов и отношения фракций | 53 / 10 | `community_goodwill` 12, `set_community_goodwill` 12, `community_relation` 11, `community_default_relation` 10, `set_community_relation` 4, `reset_relations_to_default` 3, `change_community_goodwill` 1 | **нет** | **экспортировать из движка** (`gwe.relations.*`, план 46 §3.12) + Lua-совместимый модуль `relation_registry`; в GW уже есть Lua-дублёр `game_relations.script` (831 строка) и защитный `if relation_registry and …` в `gw_faction_editor` | **M** / отношения фракций — часть симуляции/торговли; таблицы по умолчанию (`community_default_relation`) — из конфигов |
| 10 | `game_graph` | `game_graph()` → `CGameGraph` (`xrAICore/Navigation/game_graph_script.cpp:62-118`): `vertex(id)` → `GameGraph__CVertex` (`level_point/game_point/level_id/level_vertex_id`), `levels()`, `vertex_id(v)`, `accessible(id[,bool])`, `valid_vertex_id(id)` | ctor 118/52; вызовы методов 64/36 | `vertex(gvid):level_id()` — 62 из 64; `levels()` 2; файлы: `utils` 10, `sim_smart` 6, `news_manager` 3, `sim_offline_to_online` 3 | **нет** в Lua; **Rust-ядро есть**: `gwe-alife/src/game_graph.rs` (GameGraph: парс из `all.spawn`, `vertex`, `levels`, `nearest_vertex`, `dijkstra`, `shortest_path`) | **экспортировать из движка** `gwe.alife.graph_vertex(gvid)` / `gwe.alife.graph_levels()` поверх `gwe-alife::GameGraph` | **S–M** / у GW-графа есть `level_point`/`game_point`; в `gwe-alife` `GraphVertex` — проверить наличие точек уровня (см. §2.10) |
| 11 | `patrol` | `patrol(name[, start[, route[, extrapolate[, point]]]])` → `CPatrolPathParams` (`xrAICore/Navigation/PatrolPath/patrol_path_params_script.cpp:23-62`): `count/point/name/flag/flags/index/terminal/level_vertex_id/game_vertex_id/get_nearest`; данные — `level.game` (`ai().patrol_paths()`) | ctor 114/42 | `xr_effects` 24, `sim_squad_scripted` 6, `mob_walker` 5, `gulag_general` 4, `debug_cmd_list` 3, `heli_move` 3, `mob_camp` 3, `sr_teleport` 3; `level.patrol_path_exists` 3; `utils.level_patrol_path_exists` 42 | **частично**: `gwe-alife/src/loader.rs:110` + `gwe-assets-xray/src/level.rs:1026` парсят `level.game` — но **только имена** путей (`WAYOBJECT_CHUNK_NAME`), без точек/флагов/вершин | **экспортировать из движка** `gwe.alife.patrol(name)` поверх расширенного парса `level.game` | **M** / парс точек (`WAY_POINTPATH_CHUNK`), `EPatrolStartType`/`EPatrolRouteType`, `patrol_path_exists` |
| 12 | `require` | Подмена `package.loaders` в движке (`xray-16/src/xrScriptEngine/script_engine.cpp:1084-1116`); плоский namespace `.script` + `require("scripts.a.b")` | 169 / 97; 43 имени | `scripts.gw_ui.native` 50, `scripts.gw_ui.kit` 35, `scripts.gw_ui.themes` 13, `scripts.gw_ui.screen` 8, `lua_extensions` 4, `lfs` 3, `marshal` 1, `scripts.gw_faction_editor.*` 16 (по 1), `scripts.gw_keybinding_data` 2 | **есть (W0, в дереве, не закоммичен)**: `gwe-script-lua/src/{fs,loader,loader_lua}.rs` — `package`/`require`/`dofile`/`loadfile`/`io` через VFS, `package.path` = `scripts/?/main.lua;scripts/?.lua;scripts/?.script;…`, кэш, циклы, `package.preload` для `lua_extensions`/`marshal` → `nil` | **оставить как есть** (не проектировать заново); нужно решение по `marshal`/`lfs` и проверка на реальных GW-модулях | **S** / `marshal = nil` ⇒ `USE_MARSHAL=false` ⇒ сейв-путь GW отключён; `lfs` (21 вызов в 6 файлах) отсутствует |

---

## 2. Разбор каждого API

### 2.1. `level`

**Что это.** Единственная таблица движка с «миром»: `xrGame/level_script.cpp:1315-1684` — `module(luaState, "level")`.
122 разных метода зовутся из GW; 58 из них — стандартный X-Ray (906 вызовов), 64 — самодельные экспорты
форка GW (155 вызовов, `level_script.cpp:1317-1683`: `command_*` — режим командования NPC, `evolution_*` —
мутация мутантов, `survival_*`, `ui_preview_*` — превью моделей в UI, `draw_*`/`ui_anchor*` — world-draw,
`weather_lock*`, `objects_in_radius`, `model_bounds`, `aurelius_hud_state`, `spawn_item`, `send`, `get_start_time`,
`spawn_phantom`, `get_actor_body_state*`, `get_fov`/`set_fov`, `show_minimap`/`hide_minimap`, `get/set_active_cam`).

**Семантика (что важно знать при переносе):**
- `level.present()` — `!!g_pGameLevel` (`level_script.cpp:764`): «мы в игре, а не в меню». 58 вызовов в 26 файлах — часто как guard.
- `level.object_by_id(id)` — `Level().Objects.net_Find(id)` (`level_script.cpp:171-178`): **только online-объекты** уровня;
  для офлайн-объектов возвращает `nil` (отсюда в GW паттерн `level.object_by_id(id) or alife():object(id)`).
- `level.name()` — `Level().name()`; `level.game_id()` — id игры.
- Вершины: `vertex_id(pos)` → id вершины навигационного графа; `vertex_position(vid)` → позиция (для невалидного — `(0,0,0)`);
  `vertex_in_direction(vid, dir, max_dist)` (для невалидного возвращает сам vid, `level_script.cpp:277-294`);
  `game_vertex_id(vid)` — «кросс-таблица» (в форке: `65535` при ошибке, `level_script.cpp:1479`); `valid_vertex(vid)`.
- Укрытия: `high_cover_in_direction(vid, dir)` / `low_cover_in_direction` — из `CLevelGraph` (`cover_point`).
- Ray-pick: `level.ray_pick(from, dir, range, rq_target, rq_result, ignore_object)` → `bool` (заполняет `rq_result`,
  `level_script.cpp:1225-1238`); в GW используется 12 раз (анти-читерские проверки `gw_knockout`, `gw_dead_rest`,
  `gw_meat_eye`, `gw_mutant_evolution*`, `gw_world_probe`).
- Карта-споты: `map_add_object_spot(id, type, hint)`, `map_add_object_spot_ser(...)` (сохраняемый), `map_has_object_spot`,
  `map_remove_object_spot`, `map_change_spot_*`, `map_set_spot_hint_provider` (`level_script.cpp:401-500`). 143 вызова в 20+ файлах.
- Эффекторы: `add_cam_effector(name, id, cyclic, cb_fn)`, `add_cam_effector2`, `remove_cam_effector`, `add_pp_effector(name, id, cyclic)`,
  `set_pp_effector_factor`, `remove_pp_effector`, `add_complex_effector`/`remove_complex_effector` (30+29+16+17+2+2 вызовов).
- Ввод/индикаторы: `show_indicators`, `hide_indicators_safe`, `show_weapon(bool)`, `enable_input`/`disable_input`,
  `main_input_receiver`, `add_call`/`remove_call` (1 вызов).
- Время/погода: `get_time_hours/minutes/days`, `get/set_time_factor`, `change_game_time(days, hours, mins)`,
  `get/set_weather`, `set_weather_fx`, `stop_weather_fx`, `is_wfx_playing`, `get_wfx_time`, `rain_factor` (см. §2.7).
- Аудио: `set_snd_volume`/`get_snd_volume`/`set_music_volume` (3/1/3), `prefetch_sound`, `iterate_sounds`.
- Прочее: `get_bounding_volume()` → `Fbox` (10 вызовов, `gw_achievements_sources:666`), `get_target_obj()`/`get_target_dist()` (9/13),
  `get_game_difficulty()`, `patrol_path_exists(name)` (3, обёртка `utils.level_patrol_path_exists` — 42).

**Где/зачем в GW (системы-потребители):** топ-файлы `surge_manager` 57, `gw_command` 47, `xr_effects` 46,
`gw_mutant_evolution` 43, `level_weathers` 42, `xr_conditions` 36, `psi_storm_manager` 24, `gw_level_layout` 23,
`sim_squad` 20, `ui_gw_spawner` 20, `stalker_generic` 19, `sim_smart` 18. То есть: схемы логики (`xr_*`),
погода/выброс, спавн/раскладка, командование, мутации, карта/PDA.

**Что нужно из движка:**
- уровень/мир: `name()`, `present()`, `object_by_id(id)` (online), `objects_in_radius(pos, r[, clsid])`, `get_bounding_volume()`;
- навигация: `vertex_id(pos)`, `vertex_position(vid)`, `vertex_in_direction(vid, dir, max_dist)`, `game_vertex_id(vid)`,
  `valid_vertex(vid)`, `high_cover_in_direction`/`low_cover_in_direction` (есть `gwe-nav::NavGraph::nearest_node/node_position/node_cover/is_valid_node` — `crates/gwe-nav/src/graph.rs:611-662, 952`);
- raycast: `ray_pick(...)` (нужен физический луч + `rq_result`; в GWE — `gwe-physics`/`gwe-sim`; в Lua API нет);
- карта-споты и эффекторы — **подсистем GWE нет вообще** (проверено: ни `MapSpot`, ни `effector` в `gwe-*` крейтах, кроме имени шейдера);
- время/погода — см. §2.7 и план 38 (погода — только предложение);
- ввод: `enable_input`/`disable_input`/`show_weapon`/индикаторы — маппятся на `gwe.input` + HUD-флаги (в GWE HUD — Rust, `docs/lua_api.md:1466`).

**Дизайн в GWE:**
- Rust: `gwe.level.*` (новый модуль Lua API, отдельный файл `crates/gwe-lua-api/src/level.rs`):
  `name`, `present`, `object_by_id` (→ `gwe.classes`/`gwe.entity`), `vertex_id/vertex_position/vertex_in_direction/game_vertex_id/valid_vertex`
  (→ `gwe-nav::NavGraph`), `high_cover_in_direction/low_cover_in_direction` (→ `node_cover`), `ray_pick`
  (→ физический луч; формат `rq_result` — таблица `{obj, distance, element, normal, material}`),
  `get_bounding_volume` (→ AABB из `gwe-nav`/`gwe-assets-xray::level`), `objects_in_radius` (→ ECS-запрос по позициям),
  `patrol_path_exists` (→ §2.11).
- Rust (позже, отдельные подсистемы): `gwe.level.map_*` (реестр спотов: `id → {type, hint, color, texture, size, serializable}`),
  `gwe.level.effector_*` (камера/пост-процесс — `gwe-render`), `gwe.weather.*` (план 38), `gwe.time.*` (§2.7).
- Lua-shim (W0, в `xray_compat.rs`): таблица `level` с реальными функциями там, где есть Rust-экспорт, и
  warning-заглушками на остальное (уже так). **Не** делать `level` прокси-таблицей с `__index`, возвращающим
  функцию для любого имени: в GW есть `if level.evolution_end then …` и `level.get_target_obj and level.get_target_obj()`
  (проверка наличия функции!) — заглушка, возвращающая функцию, сломает такие guard'ы. Сейчас W0-`stub_table`
  возвращает функцию на любое имя — **это надо исправить** (возвращать `nil` для неизвестных имён, а
  известные-но-нереализованные перечислять явно). Это же касается `alife()`, `getFS()`, `system_ini()`.

**Что не переносить:** `command_*` (33 вызова, режим командования — фича GW-движка, в GWE её нет),
`evolution_*` (34 вызова), `ui_preview_*`/`preview_model_*` (18), `draw_*`/`ui_anchor*` (3), `survival_traits_*` (6),
`weather_lock*` (3), `aurelius_hud_state` (1), `spawn_phantom`, `send` (сетевой пакет X-Ray — у GWE свой `gwe.net`).
Итого ~155 вызовов (15 % `level.*`) — это не «API X-Ray», а самодельные фичи; их переносить только вместе с
соответствующей фичей (мутации, командование, выживание) и по решению владельца.

**Тесты:** `level.name()`/`present()` в headless; `object_by_id` для online/offline id (nil для offline);
`vertex_id(pos)`↔`vertex_position(vid)` round-trip на тестовом `level.ai`/`level.graph`; `ray_pick` в стену/в объект;
`objects_in_radius` с фильтром clsid; guard-паттерн `if level.X then` не должен срабатывать для отсутствующих методов.

---

### 2.2. `db` — кратко; углублённо см. §3

**Что это.** Не API движка. `db.script` (160 строк) создаёт таблицу `db` с 46 полями; `_g.script`/`utils.script`/
`bind_*.script`/`xr_logic.script` её наполняют. Значимые поля: `actor` (2 408 / 242 файла), `storage` (1 140 / 140),
`actor_binder` (22 / 8), `offline_objects` (74 / 10), `used_level_vertex_ids` (64 / 11), `OnlineStalkers` (50 / 9),
`zone_by_name` (29), `anomaly_by_name` (14), `spawned_vertex_by_id` (20), `campfire_table_by_smart_names` (12),
`signal_light` (10), `camp_storage` (10), `heli` (7), `dynamic_ltx` (7), `goodwill` (7), `smart_terrain_by_id` (5),
`anim_obj_by_name` (4), `no_weap_zones` (3), `script_ids` (3), `level_doors` (2), `plastin` (2), `info_restr` (2),
`story_object` (0 обращений — мёртвое поле), `story_by_id` (0), `vehicle` (0), `campfire_by_name` (0),
`cc_npc`/`cc_vrb`/`cc_icc` (closecaption, по 2–4), `trader` (2), `gameover_credits_started` (2).
Плюс функции-мутаторы: `add_obj`/`del_obj` (12/15), `add_stalker`/`del_stalker*`, `add_zone`/`del_zone`, `add_anomaly`/`del_anomaly`,
`add_actor`/`del_actor`, `add_heli`/`del_heli`, `add_smart_terrain`/`del_smart_terrain`, `add_anim_obj`/`del_anim_obj`, `add_enemy`/`delete_enemy`.

**Вердикт:** `db` — Lua-слой, а не экспорт. Его не нужно «экспортировать из движка» — нужно решить, **где
хранить данные**, на которые он указывает. Рекомендация — §3.5 (гибрид C/D).

---

### 2.3. `story_object`

**Что это.** В xray-16: `alife():story_object(story_id)` (`xrGame/alife_simulator_script.cpp:740-741`) →
`CALifeSimulator::story_objects().object(id, true)` (`xrGame/alife_story_registry.cpp`), плюс `story_ids`/`spawn_story_ids`
(таблицы `ALife::_STORY_ID ↔ id`, заполняются по спавну: `alife_simulator_script.cpp:34-133`).
В GW поверх движка есть **свой Lua-реестр** `story_objects.script` (198 строк, класс `story_objects_registry`:
`register/unregister_by_id/unregister_by_story_id/get/get_story_id/save/load`, обратный индекс `id_story`,
`id_story_multi` для объектов с несколькими story_id, ленивый индекс `axr_dynamic_spawn.dynamic_story_id`)
и глобалы в `_g.script`: `get_story_object(story_obj_id)` (`_g.script:2201-2213`: реестр → `db.storage[obj_id].object`
или `level.object_by_id(obj_id)`), `get_object_story_id(obj_id)` (2216), `get_story_object_id(story_obj_id)` (2218-2220),
`unregister_story_object_by_id`/`unregister_story_id` (2223-2231).
Итого 120 вызовов в 24 файлах: `get_story_object` 85/17 (xr_effects 40, xr_conditions 17, bind_door_labx8 6, axr_beh 3,
ph_minigun 3, task_functor 3, surge_manager 2, xr_smartcover 2), `get_story_object_id` 35/11 (xr_effects 10, xr_conditions 9,
gw_tasks 3, task_functor 3, pda 2, task_objects 2, _g 2, news_manager 1). Прямых `alife():story_object(...)` — 0.

**Семантика/жизненный цикл.** `story_id` присваивается объекту в спавне (`[story_id]`/`spawn_story_id`); при `net_spawn`
`se_*`/`bind_*` регистрируют соответствие в `story_objects` (кто именно регистрирует — `se_*`/`bind_*`; в GW есть
`unregister_*`). Регистр живёт в Lua и **сохраняется** (`story_objects_registry:save/load`), а также подхватывает
динамические story id (`axr_dynamic_spawn`).

**Что нужно из движка:** (а) `story_id` каждого серверного объекта и таблица `story_id → object_id` из спавна
(`all.spawn`/`level.spawn`), (б) `alife():story_object(id)` / `gwe.alife.story_object(id)`,
(в) `gwe.alife.story_id_of(obj_id)` (обратный), (г) `gwe.alife.story_ids()` (все пары).
В `gwe-alife/src/spawn.rs:100-140` есть `SpawnObject` — **надо проверить**, парсится ли там `story_id`
(в `spawn.rs` видно `is_smart_terrain`/`is_graph_point`, поля story_id не подтверждены — помечаю как непроверенное).

**Дизайн:** Rust-экспорт в `gwe.alife` (2–3 функции), Lua-реестр оставить GW-шный `story_objects.script` как есть
(он чистый Lua, работает поверх `se_obj:story_id()` / `alife():object(id)`); `get_story_object`/`get_story_object_id`
в `_g.script` уже есть — они заработают сами, если `alife()`/`level.object_by_id`/`db.storage` живые.

**Что не переносить:** `spawn_story_ids` (spawn-id → объект) — нужно только для `alife():spawn_id(...)`, в GW 0 вызовов.

**Тесты:** объект со `story_id` из `all.spawn` → `get_story_object("xxx")` возвращает объект; `get_story_object_id`
обратно; объект с двумя story_id; после `net_destroy` — `nil`; сохранение/загрузка реестра.

---

### 2.4. `system_ini`/`ini_file` — кратко; углублённо см. §4

**Что это.** `xrServerEntities/script_ini_file_script.cpp`: `class_<CScriptIniFile>("ini_file")` (чтение
`section_exist/line_exist/r_string/r_float/r_s32/r_u32/r_bool/r_clsid/r_vector/r_token/r_line/line_count/r_string_wq/r_string_wb`,
запись `w_string/w_u32/w_float/w_bool/w_color/w_fvector*/w_s8…w_u64/remove_line/truncate/save_as/save_as_direct/save_at_end/set_override_names/set_readonly`,
итерация `section_count/section_for_each`, `fname`), глобалы `system_ini()`, `game_ini()`, `openxray_ini()`,
`create_ini_file(string)`, `reload_system_ini()`, `reload_faction_editor_config()`, `get_platform()`, `get_path_separator()`.
`r_*_ex` — **Lua**: `_g.script:2549-2640` добавляет методы в класс `ini_file` (`function ini_file.r_string_ex(...)`)
с мемоизацией в `ini_cache[ini]` (слабый кэш по объекту ini; `USE_INI_MEMOIZE = true`, `_g.script:280`).

**Объём:** `system_ini()` 257/81; `ini_file("…")` 75/52; методы 960/160; `_ex` 1 096. Топ-файлы: `stpk_utils` 70,
`ui_mm_faction_select` 38, `utils` 38, `_g` 38, `gw_faction_editor/state_config` 38, `tab_bases` 36, `gw_spawner` 25,
`se_new_attachable_item` 25, `gm_orders` 19, `gw_layout_smarts` 18, `gw_tasks` 18, `gw_game_modes` 16, `gw_quick_game` 16,
`simulation_objects` 16, `death_manager` 15.

**Вердикт:** тонкий прокси `ini_file`/`system_ini()` поверх `gwe-assets::LtxDocument` (парсер уже есть:
`crates/gwe-assets/src/ltx.rs`, `LtxSection`, `#include`, `section:base`), с кэшем и записью — §4.

---

### 2.5. `sound_object`

**Что это.** `class_<CScriptSound>("sound_object")` (`xrGame/script_sound_script.cpp:36`): конструкторы
`sound_object(name)`, `sound_object(name, type)`, `sound_object(name, type, is_music)`; свойства `volume`, `min_distance`,
`max_distance`, `frequency`; методы `play(obj[, delay, flags])`, `play_at_pos(obj, pos[, delay, flags])`,
`play_no_feedback(obj, type, delay, pos, vol)`, `stop()`, `stop_deffered()`, `attach_tail(name)`, `length()`,
`playing()`, `get_position()`, `set_position(pos)`; константы-типы `sound_object.s2d`/`s3d`/`looped` (enum `ESoundTypes`).
`play_no_feedback` — звук «в точку» без привязки к объекту (3D-эмиттер), `play_at_pos(obj, pos, delay, flags)` —
позиционный от имени объекта, `play(obj, delay, flags)` — 2D/3D от объекта.

**Где/зачем в GW (числа).** Конструкторов 91 в 36 файлах (`trx_radio` 15, `mask_hud` 10, `surge_manager` 10,
`sound_theme` 6, `xr_effects` 5, `bind_red_forest_bridge` 4, `bind_door_labx8` 3, `dynamic_news_helper` 3,
`flashlight` 2, `gw_meat_audio` 2, `gw_mutant_evolution` 2, `sr_psy_antenna` 2, `xrs_stereo` 2).
Ссылки на методы/поля (любой получатель, с ложными срабатываниями): `stop` 133, `playing` 86, `play` 74,
`play_at_pos` 43, `volume` 47, `length` 16, `play_no_feedback` 16, `set_position` 2, `stop_deffered` 2,
`attach_tail` 1, `frequency` 1. Константы: `sound_object.s2d` 82, `s3d` 23, `looped` 7.
Основной потребитель — `sound_theme.script` (920 строк): классы `npc_sound`/`actor_sound`/`object_sound`
(озвучка NPC по темам из LTX, `npc:play_sound(id, delay, …)` — движковый метод game-object), плюс `xr_sound.script`
(`set_sound_play`, `play_sound_looped`, `stop_sound_looped`, `set_volume_sound_looped`, `actor_save_state`).
Паттерн: `local snd = sound_object("actor\\gasmask_on"); snd:play(db.actor, 0, sound_object.s2d)`
(`mask_hud.script:299-301`), `self.idle_snd:play_at_pos(self.object, self.object:position(), 5, sound_object.s3d + sound_object.looped)`
(`bind_red_forest_bridge.script:55`), `sound_object(snd):length()` (`sound_theme.script:266`).

**Что нужно из движка:** загрузка/декод звука по имени (путь в `sounds/…` без расширения — как в X-Ray: `.ogg`/`.wav`),
2D/3D-голос с позицией/привязкой, `looped`, задержка старта, `volume`/`min_distance`/`max_distance`/`frequency`,
`length()`, `playing()`, `stop()`, `play_no_feedback`. В GWE есть `gwe-audio::Mixer` (`crates/gwe-audio/src/mixer.rs`:
`play(VoiceDesc, Arc<DecodedAudio>)`, `stop(voice)`, `is_playing`, `set_listener`, `master_volume`, `render`) —
но **Lua-API аудио нет** (проверено: в `gwe-lua-api` нет ни одного упоминания audio/sound).

**Дизайн:**
- Rust: `gwe.audio.*` — `gwe.audio.play(name, opts) -> handle`, `gwe.audio.stop(handle)`, `gwe.audio.set_volume(handle, v)`,
  `gwe.audio.playing(handle)`, `gwe.audio.length(name)`, `gwe.audio.play_at(name, {x,y,z}, opts)`,
  `gwe.audio.play_on(entity, name, opts)`, `gwe.audio.stop_all(entity)`; `opts = {looped, volume, min_distance, max_distance, delay}`.
- Lua-shim: `sound_object` как таблица с метатаблицей `__call` (конструктор → handle-таблица с методами
  `play/play_at_pos/play_no_feedback/stop/stop_deffered/attach_tail/length/playing/set_position/get_position`
  и полями `volume/min_distance/max_distance/frequency`), константы `s2d/s3d/looped` (числа, как в X-Ray, чтобы
  работало `s3d + looped`). `npc:play_sound(...)` — метод game-object, отдельная точка (`gwe.classes`/`se_*`).
- `gwe.audio` — **не** в W0: W0-шим просто вернёт `sound_object` как заглушку-таблицу (или не определит — тогда
  падение при первом `sound_object(...)`; сейчас W0-шим `sound_object` **не определяет** → в GW-скриптах
  `sound_theme.load_sound()` упадёт; нужно решить: заглушка или не грузить эти модули).

**Что не переносить:** `attach_tail` (1 вызов), `get_position` (0), `frequency` (1) — по мере надобности.
`closecaption.script` (субтитры, `sound_object(snd):length()`) — оставить как Lua-слой поверх `gwe.audio.length`.

**Тесты:** `play_at_pos` 3D-позиция слышна в микшере (`gwe-audio` null-бэкенд считает голоса); `looped` + `stop`;
`length()` > 0; `playing()` после старта/остановки; `volume`/`min_distance` применяются.

---

### 2.6. `get_hud` / `CScriptXmlInit` / `ui_*` — кратко; углублённо см. §5

**Что это.** `get_hud()` → `CUIGameCustom` (`xrGame/UIGameCustom_script.cpp:65`): `AddCustomStatic(id, bool)`,
`GetCustomStatic(id)` (→ `StaticDrawableWrapper` с `wnd()`, `m_endTime`), `RemoveCustomStatic(id)`,
`AddDialogToRender(wnd)`, `RemoveDialogToRender(wnd)`, `HidePdaMenu`, `HideActorMenu`/`ShowActorMenu`/`UpdateActorMenu`,
`show_messages`/`hide_messages`, `update_fake_indicators`/`enable_fake_indicators`.
`CScriptXmlInit` (`xrGame/ScriptXMLInit.cpp:366`): `ParseFile(xml)` + 27 `Init*`-методов (`InitStatic`, `InitWindow`,
`Init3tButton`, `InitListBox`, `InitScrollView`, `InitTrackBar`, `InitProgressBar`, `InitEditBox`, `InitComboBox`, `InitTab`,
`InitCheck`, `InitFrame`, `InitFrameLine`, `InitTextWnd`, `InitAnimStatic`, `InitSpinNum`, …), каждый создаёт виджет
`CUIWindow*` по id из XML и привязывает к родителю.

**Объём:** `get_hud()` 84/40; `CScriptXmlInit()` 66/59; `AddCustomStatic` 19/17, `GetCustomStatic` 38/18,
`RemoveCustomStatic` 21/12, `AddDialogToRender` 9/8, `RemoveDialogToRender` 8/7; `ParseFile` 55/49 (46 разных XML);
`AddCallback` 253 в 54 файлах; `ui_events.*` 337 в 60 файлах (20 имён: `BUTTON_CLICKED` 144, `WINDOW_KEY_PRESSED` 50,
`STATIC_FOCUS_LOST` 26, `STATIC_FOCUS_RECEIVED` 21, `WINDOW_KEY_RELEASED` 15, `LIST_ITEM_CLICKED` 11,
`WINDOW_LBUTTON_DB_CLICK` 10, `BUTTON_DOWN` 10, `MESSAGE_BOX_*` 27, `EDIT_TEXT_COMMIT` 9, `LIST_ITEM_SELECT` 7, `TAB_CHANGED` 2…).
`Init*`-вызовы (любой получатель): `InitStatic` 368, `InitTexture` 78 (это метод `CUIStatic`, не `CScriptXmlInit`),
`ParseFile` 63, `InitButton` 34, `InitScrollView` 31, `InitCheck` 29, `InitFrame` 29, `InitWindow` 24, `InitTextWnd` 20,
`InitTrackBar` 18, `InitListBox` 18, `InitMessageBox` 16, `InitComboBox` 13, `InitEditBox` 8.

**Вердикт:** не шимить (в GWE нет виджетного рантайма X-Ray), портировать на `gwe.ui` — §5.

---

### 2.7. Игровое время: `game.get_game_time()` / `time_global` / `level.get_time_*`

**Что это.**
- `time_global()` → `Device.dwTimeGlobal` (`xrEngine/device.cpp:1238-1241`) — **монотонные мс от старта процесса**
  (реальное время, не игровое); `time_global_async()` → `Device.TimerAsync_MMT()` (многопоточный таймер, для UI-анимаций).
- `game.get_game_time()` → `xrTime(__game_time())` (`xrGame/xr_time.cpp:20`): `__game_time()` = время ALife
  (`ai().alife().time().game_time()`) или `Level().GetGameTime()`; возвращает userdata `game.CTime` (`xrTime`,
  `level_script.cpp:1772-1806`): `get(y,m,d,h,mi,s,ms)` (out-параметры), `set(...)`, `setHMS`, `setHMSms`,
  `add`/`sub`/`diffSec`, операторы `< <= > >= == + -`, `dateToString(mode)`, `timeToString(mode)`.
- `game.time()` → `u32(__game_time() & 0xFFFFFFFF)` (мс игрового времени, число).
- `level.get_time_hours()`/`get_time_minutes()`/`get_time_days()` (`level_script.cpp:231-260`) — из `Level().GetGameTime()`
  или `ai().alife().time_manager().game_time()`; `change_game_time(days, hours, mins)`; `get_time_factor()`/`set_time_factor(f)`.

**Объём:** `time_global()` 495/138, `time_global_async()` 80/27, `game.get_game_time()` 146/40, `game.time()` 20/8,
`level.get_time_hours()` 55/17, `get_time_minutes()` 13/5, `get_time_factor()` 22/7, `set_time_factor()` 6/2,
`change_game_time` 6; `game.CTime()` 9; `:diffSec` 50, `:get` 2.
Потребители `time_global`: `gw_command` 23, `xr_danger` 22, `gw_mutant_evolution` 14, `gw_tasks` 13, `trx_radio` 11,
`axr_beh` 10 — троттлинг и TTL вычислений; `time_global_async`: `gw_survival_menu` 11, `ui_mm_opt_main` 11,
`ui_gw_spawner` 7, `gw_pause_grid` 5 — анимации UI. `game.get_game_time`: `surge_manager` 23, `psi_storm_manager` 17,
`dialogs_yantar_transmutation_tasks` 7, `inventory_upgrades` 6, `m_mines` 5. `level.get_time_hours`: `xr_conditions` 12,
`level_weathers` 10, `dialogs_zaton` 6, `utils` 4, `xr_combat_ignore` 4, `zone_news_main` 4.
Примеры: `if level.get_time_hours() >= 2 and level.get_time_hours() < 5 then` (`dialogs_zaton.script:1564`);
`utils.CTimeAddSec(game.get_game_time(), boost_time * level.get_time_factor())` (`bind_stalker_ext.script:122`);
`game.get_game_time():diffSec(restored)` (`utils.script:686`); `local Y,M,D,h,m,s,ms = ct:get(Y,M,D,h,m,s,ms)`
(`utils.script:594`); `if not (type(t) == "userdata" and t.timeToString) then` (`utils.script:592` — проверка CTime).

**Семантика/жизненный цикл (важно):**
- `time_global()` — **не игровое** время: не сохраняется, после загрузки сейва «продолжает» от текущего процесса.
  GW хранит `time_global()`-штампы в `db.storage[id]` (например `abuse.abused_until`, `danger.__danger_eval_expire` —
  см. `xray-16/src/xrGame/addon_storage.cpp:60-130`), и они живут только внутри сессии. Для GWE это значит:
  `time_global()` = `gwe.time.monotonic_ms()` (мс от старта процесса/ядра, монотонный, **не** от открытия VM),
  и он не должен сбрасываться при hot-reload модулей (сейчас W0: `gwe.time()*1000` — от `LuaApi::open`, при
  пересоздании API обнулится → TTL/троттлинг «поедут»).
- `game.get_game_time()` — **игровое** время: сохраняется, `diffSec` используется как «сколько прошло в игре»,
  `CTime:get()` разбирается в (Y,M,D,h,m,s,ms) и обратно `set()`; в GW сериализуется в таблицы `{Y,M,D,h,m,s,ms}`
  (`utils.CTime_to_table/CTime_from_table`, `utils.script:624-636`) и в `pstor_ctime` (`utils.save_ctime/load_ctime`).
- `game.CTime()` — конструктор пустого времени (`CTime_0 = game.CTime()` в `utils.script:584`), должен работать
  даже до появления уровня (`if not editor() then CTime_0 = game.CTime() end`).

**Что нужно из движка:** `gwe.time.game_ms()` (игровые мс от начала игры, сохраняемые в сейв — `docs/saves.md:539-542`
уже пишет `game_time_ms = tick*1000/hz`; нужно сделать его первоклассным и управляемым: `set_time_factor`,
`change_game_time`, `get_time_hours/minutes/days`, `game.CTime` userdata); `gwe.time.monotonic_ms()`;
`gwe.time.dt_ms()` (для `time_global_async`-аналога).

**Дизайн:**
- Rust: `gwe.time.now_ms()`/`gwe.time.game()` (или отдельная таблица `gwe.time` с полями), `gwe.time.set_factor(f)`,
  `gwe.time.advance(h, m, s)`, `gwe.time.hours()/minutes()/days()`, `gwe.time.ctime()` → userdata `CTime`
  с `get/set/diffSec/add/sub/dateToString/timeToString` и операторами; сохраняемость — в секции сейва (уже есть `Weather/Time`,
  `docs/saves.md:534`).
- Lua-shim: `time_global()`, `time_global_async()`, `game.get_game_time()`, `game.time()`, `game.CTime`,
  `level.get_time_hours/minutes/days`, `level.get_time_factor/set_time_factor`, `level.change_game_time`.
- **Нельзя** оставлять `game.get_game_time()` как нулевой стаб (сейчас W0): `:diffSec` вернёт 0/ошибку,
  `deserialize_timer_map` (`utils.script:676-712`) уйдёт в fallback «+1 час игры» на каждый таймер.

**Тесты:** `game.CTime` get/set round-trip (включая ms); `diffSec` между двумя CTime; `get_time_hours` после
`change_game_time(0, 3, 0)`; `time_global()` монотонен и не сбрасывается при reload модуля; игровое время
сохраняется/загружается сейвом; `set_time_factor` влияет на ход `get_time_hours`.

---

### 2.8. `pstor` / `set_save_marker`

**Что это.**
- **`pstor`** — не движок: `db.storage[id].pstor` — таблица Lua-переменных объекта (`utils.save_var(obj, varname, val)`
  → `db.storage[id].pstor[varname] = val`, `utils.load_var(obj, varname, defval)`, `utils.script:969-1001`;
  `pstor_is_registered_type` — только boolean/string/number при `USE_MARSHAL == false`). Рядом `pstor_ctime`
  (`utils.save_ctime/load_ctime`, 1013-1040) — CTime-значения. Сохранение — два пути (`_g.script:324 USE_MARSHAL = marshal ~= nil`):
  - `USE_MARSHAL = true`: `alife_storage_manager.CALifeStorageManager_before_save` (558-строчный файл, строка 313+)
    вызывает `SendScriptCallback("save_state", m_data)`, затем проходит `for id, t in pairs(db.storage)` и кладёт
    `m_data.game_object[id].pstor_all = t.pstor` (и `.pstor_ctime`), `drop_unsaveable`, `marshal.encode(m_data)`
    → файл `.scoc` в `$game_saves$`; загрузка — `marshal.decode(data)` → `SendScriptCallback("load_state", m_data)`,
    а `on_pstor_load_all` (строка 34-50) раздаёт `db.storage[id].pstor = state.pstor_all` при `net_spawn` объектов;
  - `USE_MARSHAL = false`: `xr_logic.pstor_save_all(obj, packet)` (1524-строчный `xr_logic.script`, строка 1250+)
    пишет в `net_packet` счётчик + пары `(имя, тип, значение)` (`alun_utils.w_stpk`), `pstor_load_all` читает обратно;
    вызов — из `bind_*` `save(thread)`/`load(reader)`.
- **`set_save_marker(p, mode, check, prefix, object)`** — Lua-функция `_g.script:2104-2142`: при `check ~= true`
  запоминает `p:w_tell()` (save) / `p:r_tell()` (load) в `save_marker_result[prefix]` и проверяет `MAX_NET_PACKAGE_SIZE = 75036`;
  при `check == true` пишет `p:w_u16(dif)` (save) / читает и сверяет `p:r_u16()` (load) — диагностика «съехавшего»
  формата сейва. 152 вызова в 36 файлах (`save` 89 / `load` 90, `check` true 91 / false 88), топ: `sr_psy_antenna` 8,
  `xr_sound` 8, `sound_theme` 6, `trade_manager` 5, все `bind_*` по 4.

**Что нужно из движка:** ничего нового, кроме: (а) движок должен звать `gwe.save`-хуки при save/load (этапы 44A/44D/44E
не подключены — `docs/lua_api.md:1472`), (б) `w`/`r` в хуках — уже есть (`w:len()`, `r:remaining()`, `w:u16/r:u16`,
`w:table/r:table`, `w:raw/r:raw`), (в) для `USE_MARSHAL = true` — **`marshal`** (§6.4).

**Дизайн:**
- `set_save_marker` — Lua-shim 1:1 поверх `w:len()`/`r:remaining()`/`w:u16`/`r:u16` (или вообще оставить
  `_g.script`-реализацию как есть, если `package`/`net_packet`-подобный `w`/`r` есть в хуках; `p:w_tell()` → `w:len()`,
  `p:r_tell()` → «прочитано» = `r:remaining()`-разница). Это **Lua**, не Rust.
- `pstor` — оставить как поле записи `db.storage[id].pstor` (см. §3.5): данные pstor — часть записи объекта;
  сериализация — через `gwe.save`-блоки (`gwe.save.write("pstor", function(w) … w:table(...) end)` или один блок
  на объект `pstor.<id>`), а не через `marshal`-совместимый формат. **Рекомендация:** не эмулировать `.scoc`/marshal,
  а перенести `alife_storage_manager`-эквивалент в `gwe.save`-секцию `Lua` (уже есть `LuaSection`/`LuaBlock`,
  `crates/gwe-save/src/lua.rs:36-184`) — тогда `USE_MARSHAL = false`-путь (`net_packet`-формат) тоже не нужен,
  и `xr_logic.pstor_save_all/load_all` заменяются одной функцией-адаптером.
- `utils.save_var/load_var` — оставить Lua как есть (они работают поверх `db.storage[id].pstor`).

**Что не переносить:** `marshal`-совместимый бинарный формат `.scoc` (это внутренний формат GW-сейва),
`alun_utils.w_stpk`/`r_stpk`/`stpk_utils` (бинарные сериализаторы CoC — 70 `ini`-методов и 249 `net_*`-вызовов),
`set_save_marker`-диагностику можно оставить, но она бессмысленна без `net_packet`-потока.

**Тесты:** `save_var`→save→load→`load_var` (включая `pstor_ctime` и CTime-значения); `pstor` переживает
`net_destroy`/`net_spawn`; `set_save_marker` save/load/check сходятся; `pstor` не течёт после `del_obj`; пустой
`pstor` не пишется в сейв (`is_empty`).

---

### 2.9. `relation_registry`

**Что это.** Модуль `relation_registry` (`xrGame/level_script.cpp:1716-1727`): 7 функций над `RELATION_REGISTRY()`
(`xrGame/relation_registry.cpp`): `community_goodwill(comm, entity_id) -> int`, `set_community_goodwill(comm, entity_id, val)`,
`change_community_goodwill(comm, entity_id, delta)`, `community_relation(from, to) -> int`,
`community_default_relation(from, to) -> int`, `set_community_relation(from, to, val)`, `reset_relations_to_default()`,
`get_general_goodwill_between(from_id, to_id)`. Значения — `CHARACTER_GOODWILL` (int, обычно −5000…5000).

**Где/зачем в GW:** 53 вызова в 10 файлах: `game_relations` 23 (Lua-менеджер отношений фракций; пишет
`relation_registry.set_community_goodwill(faction, db.actor:id(), 0)` в `change_relation`/`set_factions_community_num`),
`gw_faction_editor/tab_relations` 10 (редактор: `community_default_relation`, `set_community_relation`,
`reset_relations_to_default` — **все под `if relation_registry and relation_registry.X then`** — толерантность к отсутствию!),
`debug_cmd_list` 9 (дамп goodwill по фракциям), `gw_relations` 3, `xr_conditions` 3, `gw_custom_war_view` 1,
`gw_game_modes` 1, `ui_mm_faction_select` 1, `ui_pda_relations_tab` 1, `util_relations` 1.

**Что нужно из движка:** таблица отношений фракций (из `game_relations.ltx`/`relations` в конфигах) + goodwill
на пару (фракция, entity_id) + значения по умолчанию; у GW ещё `db.goodwill` (`{sympathy = {}, relations = {}}`,
7 вызовов — `sim_squad_scripted` пишет `db.goodwill.sympathy[k.id]`). В GWE: план 46 §3.12 (нет).

**Дизайн:** Rust: `gwe.relations.*` — `community_goodwill`, `set_community_goodwill`, `change_community_goodwill`,
`community_relation`, `community_default_relation`, `set_community_relation`, `reset_relations_to_default`,
`general_goodwill_between`; данные — из конфигов (`game_relations.ltx` уже парсится? проверить `gwe-configs`) + состояние
в ECS/реестре (сохраняемое). Lua-shim: таблица `relation_registry` 1:1 на `gwe.relations`.
`game_relations.script` (831 строка) оставить как Lua-слой (он уже над `relation_registry` и `db.goodwill`).

**Что не переносить:** `get_general_goodwill_between` (0 вызовов в GW), персональный goodwill NPC↔NPC — до
востребования (в GW 0).

**Тесты:** `set_community_relation` → `community_relation`; `community_default_relation` из конфига;
`reset_relations_to_default` возвращает дефолты; `change_community_goodwill` клампится; `tab_relations` работает
при отсутствии `relation_registry` (guard).

---

### 2.10. `game_graph`

**Что это.** `game_graph()` → `CGameGraph` (`xrAICore/Navigation/game_graph_script.cpp:62-118`):
`vertex(id)` → `GameGraph__CVertex` (`level_point()`, `game_point()`, `level_id()`, `level_vertex_id()`),
`levels()` (итератор `GameGraph__LEVEL_MAP__value_type {id, level}`), `vertex_id(vertex)`, `accessible(id[, bool])`,
`valid_vertex_id(id)`; плюс глобалы `gg_vertex_level_id(vid)`, `gg_level_id(idx)`, `gg_levels_count()`, `gg_distance(v1, v2)`.
Данные — граф переходов из `all.spawn` (`GEnv.AISpace->game_graph()`).

**Где/зачем в GW:** конструкций `game_graph()` 118 в 52 файлах; вызовов методов на результате 64 в 36 файлах:
`vertex(gvid):level_id()` — 62, `levels()` — 2. Топ-файлы: `utils` 10, `sim_smart` 6, `news_manager` 3,
`sim_offline_to_online` 3, `axr_dynamic_spawn` 2, `cover_manager` 2, `dialogs_explorer` 2, `gm_actor_hunter` 2,
`gw_last_stand` 2, `gw_spawner` 2, `pda_pda_flagger` 2, `release_ids_manager` 2.
Типичное: `game_graph():vertex(obj.m_game_vertex_id):level_id()` — «на каком уровне объект» (`axr_dynamic_spawn.script:460`,
`dialogs_explorer.script:73`, `cover_manager.script:155`); `sim:level_name(game_graph():vertex(id):level_id())`
(`azazel_mode.script:599`) — имя уровня по level_id (через `alife():level_name(level_id)`).
`game_graph():levels()` — 2 вызова (обход всех уровней).

**Что нужно из движка:** граф (уже есть в Rust: `gwe-alife/src/game_graph.rs` — `GameGraph::parse`/`from_spawn`,
`vertex(id) -> GraphVertex`, `levels() -> &[GameLevel]`, `level(id)`, `level_by_name`, `nearest_vertex`,
`edge_distance`, `dijkstra`, `shortest_path`), `level_id` у вершины, `level_point`/`game_point` (проверить
наличие полей в `GraphVertex` — в `game_graph.rs:89` структура есть; поля `level_point`/`game_point` не проверял
построчно — **помечаю как непроверенное**), `vertex_id` по позиции/уровню.

**Дизайн:** Rust-экспорт: `gwe.alife.graph_vertex(gvid) -> {id, level_id, level_vertex_id, level_point={x,y,z}, game_point={x,y,z}} | nil`,
`gwe.alife.graph_levels() -> [{id, name}]`, `gwe.alife.graph_valid(gvid)`, `gwe.alife.level_name(level_id)`
(последнее нужно и без графа — `alife():level_name(id)` зовётся в `utils.script:700` и `azazel_mode.script:599`).
Lua-shim: `game_graph()` → таблица с `vertex/levels/valid_vertex_id/vertex_id`; объект вершины — таблица с методами.
Учесть, что в GW `game_graph():vertex(...)` вызывается на горячем пути (в `utils`/`sim_smart`) — не создавать
аллокаций на каждый вызов (кэш вершин в Lua или Rust-хендл).

**Тесты:** `game_graph():vertex(gvid):level_id()` для вершин из `all.spawn`; `levels()` = число уровней графа;
невалидный gvid → nil/ошибка без паники; производительность 10k вызовов `vertex():level_id()`.

---

### 2.11. `patrol`

**Что это.** `patrol(name[, start_type[, route_type[, extrapolate[, point]]]])` → `CPatrolPathParams`
(`xrAICore/Navigation/PatrolPath/patrol_path_params_script.cpp:23-62`): `count()`, `point(i) -> Fvector`,
`name(i)`, `flag(i)`, `flags(i)`, `index(name)`, `terminal(i)`, `level_vertex_id(i)`, `game_vertex_id(i)`,
`get_nearest(pos)`; enum-ы `patrol.start` (`start/stop/nearest/custom/next/dummy`) и `patrol.stop`
(`stop/continue/dummy`). Данные — `level.game` (`WAY_PATROLPATH_CHUNK`, `ai().patrol_paths()`).
Наличие пути проверяется `level.patrol_path_exists(name)` (3 вызова) / `utils.level_patrol_path_exists` (42 вызова).

**Где/зачем в GW:** конструкций `patrol(...)` 114 в 42 файлах: `xr_effects` 24, `sim_squad_scripted` 6, `mob_walker` 5,
`gulag_general` 4, `debug_cmd_list` 3, `heli_move` 3, `mob_camp` 3, `sr_teleport` 3, `ui_sr_teleport` 3, `xr_camper` 3,
`xr_conditions` 3; плюс `sim_squad_scripted`/`mob_*`/`xr_*` — маршруты NPC (точки маршрута, телепорты, `heli_move`).
Методы `patrol`-объекта: точный подсчёт по регулярке невозможен (те же имена у game-object: `name`, `level_vertex_id`,
`game_vertex_id`), поэтому «любой получатель»: `point` 95, `count` 41, `flags` 10, `index` 7, `terminal` 3, `flag` 2 —
это верхняя граница. Реальные примеры: `patrol("t_walk_2")`, `patrol(path):point(i)`, `patrol(path):count()`.

**Что нужно из движка:** парс `level.game` до точек: для каждого пути — имя, число точек, у точки: `level_vertex_id`,
`game_vertex_id`, `point` (позиция), `flags`, `terminal`; `EPatrolStartType`/`EPatrolRouteType` (влияют на выбор
стартовой точки: `nearest` — ближайшая к позиции объекта, `next` — следующая, `custom` — заданная, `stop`/`continue`).
В GWE: `gwe-assets-xray/src/level.rs:1026-1080` (`LevelGame::parse`) сейчас читает **только имена** путей
(`WAYOBJECT_CHUNK_NAME` из `WAY_PATROLPATH_CHUNK`), `rpoints_len` — только длина. `gwe-alife/src/loader.rs:110`
несёт `patrol_paths: Vec<String>`. Парс точек — **новый код** (chunk-иды `WAY_POINTPATH_CHUNK`/`WAYOBJECT_CHUNK_*`
из `Common/LevelGameDef.h` — в `game_def` крейта `gwe-assets-xray` их надо добавить).

**Дизайн:** Rust: `gwe.alife.patrol(name) -> PatrolHandle | nil` (или таблица: `{name, count, points = {...}}`),
`gwe.alife.patrol_exists(name)`, `gwe.level.patrol_path_exists(name)`; выбор стартовой точки по `start_type`
(для `nearest` нужна позиция — `get_nearest(pos)`). Lua-shim: `patrol(...)` → таблица с методами 1:1.
**Не тащить** `patrol_path_remove`/`patrol_path_is_runtime`/`patrol_paths_load` (4 вызова — динамические пути GW-форка).

**Тесты:** путь из тестового `level.game` → `count()`/`point(i)`/`name(i)`/`level_vertex_id(i)`; `get_nearest(pos)`;
`patrol_path_exists` для существующего/несуществующего; `patrol.start.nearest` выбирает ближайшую точку.

---

### 2.12. `require` — кратко; углублённо см. §6

**Что это.** В xray-16 `require` обслуживается подменённым `package.loaders` (`xray-16/src/xrScriptEngine/script_engine.cpp:1084-1116`):
имя `scripts.a.b` → `$game_data$/scripts/a/b.script|.lua`; плоские `<name>.script` доступны как глобалы через
ленивую загрузку (`script_engine.cpp:985-1011`, 1187-1231).
В GW: 169 вызовов в 97 файлах, 43 имени; 100 — `scripts.gw_ui.*` (kit/native/themes/screen/native_styles/controls/theme/templates/draw/item_grid/anim/atlas/layout/xml_view),
16 — `scripts.gw_faction_editor.*` (по 1), `lua_extensions` 4, `lfs` 3, `marshal` 1, `scripts.gw_keybinding_data` 2,
`scripts.gw_keybinding_table` 1, `scripts.gw_options_engine_rows` 1, `scripts.gw_appearance_view` 1, `scripts.gw_custom_war_view` 1.
В D-корне раскладка уже `gamedata/scripts/<name>/main.lua` (547 папок; `gw_ui/kit/main.lua` и т.д.).

**Вердикт:** закрыто W0-загрузчиком; требования и остаток — §6.

---

## 3. `db` — углублённое расследование и дизайн (главный вопрос владельца)

### 3.1. Что реально лежит в `db`

`db.script` (160 строк) создаёт таблицу и 20 функций-мутаторов. Поля (по убыванию числа обращений, счёт `db.<поле>`):

| Поле | Что это (тип) | Кто пишет | Кто читает (примеры) | hits / files |
|---|---|---|---|---|
| `actor` | **game-object userdata** актора (`CActor` script object); ставится `db.add_actor(obj)` (`db.script:99-103`) | `bind_stalker.script:64` (`net_spawn`), `db.script` | везде: `db.actor:give_info_portion` 134, `:object()` 173, `:id()` 133, `:position()` 120, `:money()` 80, `:item_in_slot()` 67, `:alive()` 46, `:iterate_inventory()` 31, `:give_money()` 25, `:is_talking()` 22, `:active_item()` 17, `:active_slot()` 18, `:transfer_item()` 16, `:hit()`, `:kill()`, `:stop_talk()`, `:bone_position()`; поля-свойства: `health` 31, `radiation` 15, `bleeding` 14, `power` 14, `satiety` 4, `psy_health` 3; динамические поля `deimos_intensity`, `afterFirstUpdate` (запись!) | **2 408 / 242** |
| `storage` | **`id → таблица записи объекта`** (per-object Lua state). Меттатаблица `__newindex` → `npc_storage_bridge.install(id, value)` (`db.script:21-28`) | `bind_*.script` (`net_spawn`/`reinit`), `db.add_obj`, `_g.empty_table`; присваиваний `db.storage[id] = …` — **18 файлов** | 588 чтений полей записи в **102 файлах**: `object` 180, `pstor` 34, `wounded` 25, `active_scheme` 20, `state_mgr` 17, `pstor_ctime` 15, `active_section` 15, `hit` 13, `corpse_already_selected` 13, `wounded_already_selected` 13, `need_sleep` 12, `heli_enemy_flag` 11, `overrides` 11, `surge_timer` 11, `enemy_id` 9, `meet` 9, `mob_trade` 9, `hitted_by` 8, `death` 8, `old_aim_time` 7, `s_obj` 7, `activation_time` 6, `move_mgr` 6, `danger_flag` 5, `show_health` 5, `debug_state` 5, `victim_surrender` 5, `abuse` 5, `activation_game_time` 5, `stype` 5, `panicked` 4, `actor_dialogs` 4, `actor_disable` 4, `combat` 4, `ph_door` 4, `registred_camp` 4, `ini_filename` 3, `restrictor_manager` 3, `check_sleep` 3, `gather_items` 3, … (всего ~70 имён) | **1 140 / 140** (`db.storage[` 1 123 / 137) |
| `offline_objects` | `id → {level_vertex_id, …}` (позиция офлайн-объекта) | `se_monster`, `se_stalker`, `sim_squad_scripted` (3 файла) | `bind_monster` (`force_set_position`), `sim_*` | 74 / 10 |
| `used_level_vertex_ids` | `level_vertex_id → npc_id` (занятость вершин) | 10 файлов (`alun_utils`, `axr_beh`, `axr_fight_from_cover`, `axr_npc_vs_heli`, `axr_radio_in_heli`, `axr_stalker_panic`, `rx_ff`, `xr_danger`, …) | `alun_utils` (`vertex_is_free`) | 64 / 11 |
| `OnlineStalkers` | массив id online-сталкеров (`#db.OnlineStalkers` 13 раз) | только `db.script` (`add_stalker`/`del_stalker_by_id`) | `alun_utils` (`for i = 1, #db.OnlineStalkers do st = db.storage[db.OnlineStalkers[i]]`) | 50 / 9 |
| `zone_by_name` | `name → zone` (binder) | `db.add_zone/del_zone` | `itms_manager`, `surge_manager` | 29 |
| `actor_binder` | таблица-биндер актора (`actor_binder`) | `bind_stalker.script:37` | `bind_*`, `utils`, `task_manager` | 22 / 8 |
| `spawned_vertex_by_id` | `id → level_vertex_id` (точка спавна) | 6 файлов (`_g`, `bind_monster`, `se_actor`, `sim_squad_scripted`, `smart_terrain`, `xr_motivator`) | `bind_monster`, `xr_motivator` | 20 |
| `sound` | `npc_id → {theme = …}` | `xr_sound` | `xr_sound` | 19 |
| `anomaly_by_name` | `name → anomaly` | `db.add_anomaly/del_anomaly` | `axr_beh`, `dialogs_jupiter` | 14 |
| `campfire_table_by_smart_names` | `smart_name → список костров` | `bind_campfire` | `axr_turn_on_campfire`, `bind_campfire` | 12 |
| `signal_light` | `name → binder` | `bind_signal_light` | `psi_storm_manager` | 10 |
| `camp_storage` | `home_point → массив посещённых точек` | `mob_camp` | `mob_camp` | 10 |
| `heli` | `id → heli object` | `db.add_heli/del_heli` | `axr_npc_vs_heli` | 7 |
| `dynamic_ltx` | таблица динамических LTX (гулаг) | `gulag_general` | `gulag_general` | 7 |
| `goodwill` | `{sympathy = {}, relations = {}}` | `sim_squad_scripted` | `game_relations`, `sim_squad_scripted` | 7 |
| `smart_terrain_by_id` | `id → smart terrain` | `db.add_smart_terrain/del_smart_terrain` | `sim_squad_scripted`, `sim_smart` | 5 |
| `heli_enemies` | массив id (`#db.heli_enemies` 2 раза) | `db.add_enemy/delete_enemy` | `bind_heli` | 4 |
| `anim_obj_by_name` | `name → binder` (анимационные объекты) | `db.add_anim_obj/del_anim_obj` | `state_mgr_pri_a15`, `xr_effects` | 4 |
| `no_weap_zones` | `name → bool` | `sr_no_weapon`, `xr_effects` | `xr_effects` | 3 |
| `script_ids` | `obj_id → zone_name` | `xr_effects` | `_g.script` | 3 |
| `level_doors` | `npc_id → позиция двери` | `ph_door` | `ph_door` | 2 |
| `plastin` | `name → binder` | `plastin_degradation` | — | 2 |
| `info_restr` | `obj_id → restriction` | `xr_gulag` | `xr_gulag` | 2 |
| `cc_npc` / `cc_vrb` / `cc_icc` | таблицы субтитров | `closecaption` | `closecaption` | 4 / 2 / 2 |
| `trader` | таблица торговца | `mob_trader` | `mob_trader` | 2 |
| `gameover_credits_started` | флаг | `xr_effects` | `xr_effects` | 2 |
| `story_object`, `story_by_id`, `vehicle`, `campfire_by_name` | пустые/`nil` | — | **0 обращений** (мёртвые поля) | 0 |

Функции-мутаторы (`db.script:56-158`): `add_enemy`/`delete_enemy`, `add_obj`/`del_obj` (12/15; зовутся из 15+ `bind_*`,
`xr_motivator`, `plastin_degradation`, `bind_signal_light`), `add_zone`/`del_zone`, `add_anomaly`/`del_anomaly`,
`add_actor`/`del_actor`, `add_heli`/`del_heli`, `add_smart_terrain`/`del_smart_terrain`, `add_anim_obj`/`del_anim_obj`,
`add_stalker`/`del_stalker_by_id`/`del_stalker`.

### 3.2. Жизненный цикл

**Создание/уничтожение записи `db.storage[id]`** — по событиям объекта:
- `bind_*.script` в `net_spawn`/`reinit` делает `db.storage[id] = {}` (или `empty_table(db.storage[id])`) и обычно
  `db.add_obj(self.object)`; `self.st = db.storage[id]` — **одна и та же таблица** (`npc_storage_bridge.script:14`).
  Список писателей (`db.storage[...] = …`): `bind_anomaly_field:20/37`, `bind_anomaly_zone:335`, `bind_artefact:14`,
  `bind_car:21/66`, `bind_crow:61`, `bind_door_labx8:6`, `bind_heli:44-45`, `bind_level_changer:45`, `bind_monster:27-28/638`,
  `bind_physic_object:33/42`, `bind_red_forest_bridge:7`, `bind_restrictor:63`, `bind_signal_light:2`, `bind_stalker:150`,
  `bind_trader:24/106/195`, `npc_storage_bridge:135`.
- `bind_*` в `net_destroy` вызывает `db.del_obj(self.object)` → `npc_storage_bridge.release(id)` + `db.storage[id] = nil`.
- Актор: `bind_stalker.script:37` (`db.actor_binder = self` в `__init`), `:64` (`db.add_actor(self.object)` в `net_spawn`),
  `:110` (`db.del_actor(self.object)` в `net_destroy`), `:150` (`reinit`: `db.storage[npc_id] = empty_table(db.storage[npc_id])`).
- `safe_release_manager.script:84` — `db.del_stalker_by_id(id)`.

**Сейв/загрузка** (оба пути — §2.8):
- `USE_MARSHAL=true` (в GW так: `marshal` — глобал, регистрируется движком `xrLuaFix.cpp:35` → `luaopen_marshal`):
  `alife_storage_manager.script:313-380` — `SendScriptCallback("save_state", m_data)`; затем `for id, t in pairs(db.storage)`
  (строка 327) кладёт `t.pstor`/`t.pstor_ctime` в `m_data.game_object[id]`; `drop_unsaveable` (строка 229) выкидывает
  несериализуемое; `marshal.encode(m_data)` → файл `.scoc`. Загрузка: `marshal.decode` (413) → `SendScriptCallback("load_state", m_data)`
  (428) → `on_pstor_load_all` (34-50) раздаёт `db.storage[id].pstor = state.pstor_all` при `net_spawn` объекта.
  Важно: **сам `db.storage[id]` не сериализуется** — только `pstor`/`pstor_ctime`; остальные поля записи восстанавливаются
  из `save_state`-колбэков модулей (`m_data.game_object[id]` через `alife_storage_manager.get_game_object_state(obj, true)`).
- `USE_MARSHAL=false`: `bind_*:save(thread)`/`load(reader)` → `xr_logic.pstor_save_all(obj, packet)`/`pstor_load_all` — в пакет,
  `set_save_marker` — маркеры.

**Level change / game start:** `db.script` перезагружается? Нет — в xray Lua-состояние живёт на игру (создаётся при старте
`CScriptEngine::init`), `db`-таблица одна на процесс; при смене уровня объекты получают `net_destroy`/`net_spawn` и записи
пересоздаются (`db.del_obj`/`db.add_obj`), глобальные поля-реестры (`zone_by_name`, `heli`, `OnlineStalkers`…) чистятся
своими `del_*`. `db.actor`/`db.actor_binder` переживают смену уровня (актор пересоздаётся: `net_destroy` → `del_actor`).

**Hot-reload (в GWE):** `db` и `db.storage` — общие для всех модулей; при перезагрузке модуля таблица `db` **не должна
пересоздаваться** (иначе все, кто держит `local db = db`, `local st = db.storage[id]`, теряют связь). Поэтому `db` —
объект shim-слоя (создаётся один раз при init VM), а `db.script` лишь наполняет недостающие поля (идемпотентно).
Записи `db.storage[id]` принадлежат объектам: при `net_destroy` — снимаются; при выгрузке модуля-владельца
(`addons`-модель) — чистятся по владельцу (см. §3.5.5).

### 3.3. Числа и паттерны доступа (что обязан уметь фасад)

| Паттерн | Число | Следствие для дизайна |
|---|---|---|
| `db.<field>` | 3 983 в 291 файле, 46 полей | имя `db` и все 46 полей должны существовать (иначе `attempt to index nil`) |
| `db.actor:<method>(...)` | 1 340 в 152 файлах, **87 разных методов** | `db.actor` — не таблица с данными, а прокси на актора (`gwe.actor`/`gwe.inventory`/`gwe.dialogs`/`gwe.items`/`gwe.classes`) |
| `db.actor.<field>` (свойства) | `health` 31, `radiation` 15, `bleeding` 14, `power` 14, `satiety` 4, `psy_health` 3 (чтение **и запись**: `db.actor.health = 1`) | `__index`/`__newindex` фасада должны маппить свойства на `gwe.actor.*`; запись — команда в Rust |
| `db.actor.<динамическое поле> = v` | `deimos_intensity` 4, `afterFirstUpdate` 3 | произвольные поля на `db.actor` должны быть разрешены (в Lua-прокси — да; в userdata — нет) |
| `db.storage[id]` | 1 123 / 137 | ключ — числовой id объекта (X-Ray object id) |
| `db.storage[id] = {...}` | 18 файлов | присваивание должно ставить прокси-метатаблицу на таблицу (как `npc_storage_bridge.install`) |
| `db.storage[id] = nil` | `bind_anomaly_field:37`, `bind_car:66`, `bind_heli:44`, `bind_monster:27`, `bind_trader:106`, `del_obj` | удаление записи + `npc_storage.release(id)` |
| `db.storage[id].<field>` | 588 в 102 файлах, ~70 имён | поле читается как обычный ключ таблицы (backing) |
| `db.storage[id].object` | 180 | значение — **game-object userdata**; в GWE — объект из `gwe.classes`/`gwe.entity` |
| `db.storage[id].pstor` / `.pstor_ctime` | 34 + 15 (и 46 `db.storage[..].pstor` в raw-подсчёте) | `pstor` — обычная таблица Lua; `pstor_ctime` — таблица `CTime` |
| `pairs(db.storage)` | 11 в 8 файлах: `alife_storage_manager:327`, `alun_utils:1069`, `gw_command:245`, `gw_level_layout:1242`, `gw_survival_delivery:503`, `mob_trade:18`, `pda:167`, `xrs_debug_tools:452/498/621/1450` | `db.storage` — **настоящая** таблица Lua (не прокси-таблица), иначе `pairs` не увидит |
| `pairs(db)` | 0 | итерировать `db` не нужно |
| `db[expr]` (динамический ключ) | 0 | `db` не индексируется динамически |
| `db.storage[dynamic]` | 1 113 / 135 | ключ — всегда вычисляется (`obj:id()`, `npc_id`, `id`); строковых ключей нет |
| `pairs(record)` / `next(record)` | **не используется** (только `pairs(db.storage)` и `#st.<nested array>`) | backing-прокси с пустой таблицей-лицом допустим (как сейчас в GW, `npc_storage_bridge.script:16-24`) |
| `#db.OnlineStalkers` / `#db.heli_enemies` | 13 / 2 | массивы — обычные Lua-таблицы |
| `db.storage[id].pstor` через `utils.save_var/load_var` | 146/86 вызовов | `pstor` — таблица Lua, никаких userdata-обёрток |

### 3.4. Сравнение вариантов

**A. Один глобальный `db` как в xray (Lua-таблица + `db.storage` в Lua).**
`+` 100 % совместимость без адаптеров; `−` данные живут отдельно от сущностей: нужно вручную ловить `net_spawn`/`net_destroy`,
чтобы не течь (в GW это 15+ `bind_*` с `add_obj`/`del_obj`); `pairs(db.storage)` на 1000+ объектах каждый сейв/тик;
нельзя читать данные из нативного кода (именно поэтому GW добавил `addon_storage.cpp` — 960 строк зеркала);
в MP/репликации нет владельца; hot-reload модуля не может убрать свои записи.

**B. Несколько типизированных реестров по видам объектов (акторы/NPC/предметы/зоны/стори-объекты/биндеры) + фасад `db`.**
`+` типизация, итерация по виду, отдельные политики сейва/репликации; `−` в GW вид объекта в `db.storage` **не хранится**
(ключ — просто id, состав полей произвольный: `st.wounded`, `st.active_scheme`, `st.overrides` — это состояние *схемы*, а не вид
объекта); чтобы разложить по реестрам, нужен `clsid`/класс из `gwe.classes` — лишняя связность и риск разойтись с тем, что
пишут скрипты (`db.storage[id] = {}` до `add_obj`); 140 файлов обращаются к `db.storage[id]` напрямую — фасад всё равно
нужен на 100 %; выигрыш только в итерации (которой почти нет: `pairs(db.storage)` — 8 файлов).

**C. Данные скриптов — на сущностях/ECS (`user_data`/`pstor`) + центральный индекс/реестр для итерации и доступа по id.**
`+` владелец данных — сущность: `net_destroy`/удаление сущности автоматически снимает данные (нет ручного `del_obj`);
ECS-запросы (`объекты с pstor.X`), детерминизм (порядок по id), сейв по сущностям, репликация по сущностям, нативный код
читает поля напрямую; `−` нужно решить, где живут **Lua-таблицы** (`st.overrides`, `st.meet`, `st.state_mgr` — вложенные
таблицы и даже userdata `object`), которые нельзя положить в Rust-компонент без сериализации на каждое чтение;
чистый C без Lua-таблицы `db.storage` ломает `pairs(db.storage)` и `db.storage[id] = {...}` — нужен фасад.

**D. Гибрид: объектные данные — на сущности (владелец — сущность/подсистема), `db` — тонкий метатабличный прокси/фасад
к типизированным реестрам и таблице `storage[id]`.**
`+` берёт плюсы C (владение, итерация, сейв, MP, нативные читатели) и сохраняет совместимость A (имена, `pairs(db.storage)`,
присваивание `db.storage[id] = {...}`); `−` два слоя (Lua-запись + зеркало скалярных полей в Rust), нужна дисциплина
«какие поля зеркалируются»; сложнее отладка. **Это ровно та архитектура, к которой GW пришёл сам** (`npc_storage_bridge.script`
+ `addon_storage.cpp`: backing-таблица в Lua + белый список ~120 скалярных ключей, зеркалируемых в движок).

| Критерий | A (глобальный `db`) | B (реестры по видам) | C (на сущностях) | **D (гибрид)** |
|---|---|---|---|---|
| Совместимость с GW-скриптами | 100 % | средняя (нужен фасад) | низкая без фасада | **100 % через фасад** |
| Память | Lua-таблицы на объект | то же + реестры | компактнее (скаляры в Rust) | как C + Lua-запись для таблиц |
| Скорость `db.storage[id].field` | O(1) Lua | O(1) Lua | O(1) FFI (медленнее на горячем пути) | O(1) Lua (backing), скаляры — mirror по записи |
| Детерминизм/итерация | `pairs` — порядок хеша | по реестрам | по id сущностей | по id сущностей + Lua-таблица для `pairs` |
| Сейв | ручной обход `pairs(db.storage)` | по реестрам | по сущностям | **по сущностям (блок на объект)** |
| MP/репликация | нет владельца | по виду | по сущности | **по сущности; `pstor` — по правилам сущности** |
| Нативные читатели (плагины/оценщики) | нет | через мост | да | **да (mirror-поля)** |
| Hot-reload/выгрузка аддона | утечки | частично | да (владелец) | **да: запись снимается с сущностью/по владельцу** |
| Объём кода | 0 | средний | большой | средний (проверенный образец в GW) |

### 3.5. Рекомендация: вариант D (гибрид C+D) с `db`-фасадом

**3.5.1. Разделение ответственности.**

| Что | Где живёт | Кто владелец |
|---|---|---|
| Запись объекта `db.storage[id]` (Lua-таблица: `pstor`, `pstor_ctime`, `overrides`, `meet`, `state_mgr`, `wounded`, `active_scheme`, `object`, …) | **Lua-таблица** (backing), как сейчас; хранится в `gwe`-реестре записей | **сущность** (снимается при `net_destroy`/удалении сущности, по id) |
| Индекс «какие id имеют запись» + порядок | **Rust**: `ScriptStore` (в `gwe-world`, рядом с `ObjectTable`) — `BTreeMap<ObjectId, EntityId>` + `BTreeSet<ObjectId>` для детерминированной итерации | сущность |
| Скалярные поля, нужные нативному коду (зеркало) | **Rust**: компонент `ScriptFields(BTreeMap<String, Scalar>)` на сущности; `Scalar` — `Bool`/`Int`/`Float`/`Str` | сущность |
| `db.actor` | **Lua-прокси** на `gwe.actor`/`gwe.inventory`/`gwe.dialogs`/`gwe.classes` (один на VM) | синглтон VM |
| `db.actor_binder` | Lua (таблица биндера) | модуль `bind_stalker` |
| Малые реестры (`zone_by_name`, `anomaly_by_name`, `heli`, `smart_terrain_by_id`, `anim_obj_by_name`, `signal_light`, `plastin`, `campfire_table_by_smart_names`, `camp_storage`, `info_restr`, `level_doors`, `no_weap_zones`, `script_ids`, `dynamic_ltx`, `goodwill`, `cc_*`, `trader`) | **Lua-таблицы** (как сейчас) | модуль-писатель (идемпотентно) |
| `OnlineStalkers`, `heli_enemies`, `used_level_vertex_ids`, `spawned_vertex_by_id`, `offline_objects` | **Lua-таблицы** (как сейчас) — итерации `#` и `for i = 1, #…` | модуль-писатель |

Обоснование: 588 из 1 140 обращений к `db.storage` — это чтение полей **Lua-таблиц** (вложенных таблиц, userdata-объектов);
их нельзя держать в Rust без пересечения границы на каждом чтении. При этом скаляры, которые читает нативный код
(~120 ключей в GW), уже доказали, что их немного и они перечислимы — это и есть mirror-набор.

**3.5.2. Rust-часть (что экспортировать в Lua).**

```
gwe.script.store_acquire(id)          -- создать/получить запись (id: u32) -> ничего; регистрирует в индексе
gwe.script.store_release(id)          -- снять запись (net_destroy/del_obj)
gwe.script.store_has(id)              -- bool
gwe.script.store_ids()                -- отсортированный массив id (детерминизм; для итераций)
gwe.script.store_count()              -- число записей (диагностика/лимиты)
gwe.script.field_set(id, key, value)  -- записать зеркалируемое скалярное поле (bool/number/string)
gwe.script.field_get(id, key)         -- прочитать зеркало (nil, если нет)
gwe.script.field_keys()               -- белый список зеркалируемых ключей (для shim/аддонов/отладки)
gwe.script.store_clear()              -- полная чистка (новый уровень/выход в меню)
```

Компонент `ScriptFields` — в `gwe-world` (`components.rs`), рядом с `Position`/`Agent`; индекс `ScriptStore` — рядом с
`ObjectTable` (`object_table.rs`, `BTreeMap<u32, EntityId>` — обратный маппинг уже есть: `ObjectTable::entity(object_id)`).
Никаких Lua-значений в Rust: только скаляры. Всё, что не скаляр (таблицы, userdata), остаётся в Lua-записи.

**3.5.3. Lua-фасад `db` (в shim-слое, создаётся один раз; `db.script` только наполняет поля).**

```lua
-- db (фасад): метатаблица на уровне таблицы
db.storage = setmetatable({}, {
  __newindex = function(map, id, value)
    if type(value) == "table" and type(id) == "number" then
      value = __gwe_record_install(id, value)   -- backing + метатаблица записи (аналог npc_storage_bridge)
    end
    rawset(map, id, value)
  end,
})
```

- `__gwe_record_install(id, t)`: переносит поля `t` в `backing`, вешает метатаблицу `{__index = backing, __newindex = …, backing = backing}`
  и зеркалит скалярные ключи из белого списка (`gwe.script.field_set`), **точно** как `npc_storage_bridge.make_proxy`
  (`npc_storage_bridge.script:100-155`) — включая подтаблицы `mirrored_subs` (`meet`, `overrides`, …) и `clear_sub`/`send_sub`.
- `__newindex` записи: `rawset(backing, k, v)`; если `k` в белом списке — `gwe.script.field_set(id, k, v)`; если это подтаблица
  из белого списка — переустановить прокси подтаблицы и переслать её поля.
- `db.storage[id] = nil` (и `db.del_obj`) → `gwe.script.store_release(id)`.
- `pairs(db.storage)` работает: `db.storage` — настоящая таблица Lua; `next(record)`/`pairs(record)` не используются (см. §3.3).
- `db.actor` — таблица с `__index`/`__newindex`:
  `id/name/alive/position/level_vertex_id/game_vertex_id/object/bone_position/character_community/character_rank/set_character_*`
  → `gwe.classes`/`gwe.entity`/`gwe.actor.*`; `money/give_money` → `gwe.inventory.money`/`add_money`;
  `has_info/give_info_portion/disable_info_portion` → `gwe.dialogs.has_info/set_info`;
  `item_in_slot/active_item/active_slot/activate_slot/iterate_inventory/transfer_item/is_on_belt/inventory_for_each`
  → `gwe.inventory.*`/`gwe.actor.*`; `health/radiation/bleeding/power/satiety/psy_health` → `gwe.actor.state()`/команды;
  `is_talking/stop_talk/give_talk_message2/get_task` → диалоги/квесты (по мере появления); остальные 87 методов — по мере
  востребования (полный список — в §3.3, `db.actor:X` 1 340 вызовов). Динамические поля (`deimos_intensity`, `afterFirstUpdate`) —
  обычные поля таблицы (не зеркалируются).
- `db.actor` **не** должен быть userdata: в GW на него пишут динамические поля (`db.actor.afterFirstUpdate = true`).

**3.5.4. Сериализация (сейв/загрузка).**

- **Сериализация — один блок `db.objects`** (`gwe.save.write("db.objects", function(w) w:table({ [id] = {pstor = …, pstor_ctime = {…}, …} }) end)`),
  плюс блок `db.ids` — отсортированный список id (целостность/быстрая проверка). Лимит блока `LuaBlock` — 4 МБ, `MAX_BLOCKS`
  — 1024 (`crates/gwe-save/src/lua.rs:43-45`); при > 1000 объектах — шардировать по `id % 16` блоками `db.objects.<n>`.
  Альтернатива — блок на объект (`db.obj.<id>`) для изоляции аддонов, но тогда легко упереться в `MAX_BLOCKS`; поэтому
  рекомендую шардированный `db.objects.<n>` (или отдельную секцию `ScriptStore` контейнера — план 45 §8.1).
- Содержимое записи: только то, что переживает сейв в GW — `pstor` (таблица скаляров), `pstor_ctime` (таблица CTime → `{Y,M,D,h,m,s,ms}`),
  плюс то, что модули пишут в `m_data.game_object[id]` через `save_state`-колбэки (в GW это делает `alife_storage_manager.get_game_object_state(obj, true)`).
  Поля-указатели (`object`, `st`, биндеры, userdata) **не сериализуются** — они восстанавливаются при `net_spawn`.
- Порядок детерминирован: `gwe.script.store_ids()` (отсортирован), ключи `pstor` — `w:table` уже сортирует ключи (`key_less`
  в `save/mod.rs:850`).
- Загрузка: `on_load` → прочитать блок → разложить по `db.storage[id]` **до** `net_spawn` объектов (или в `on_pstor_load_all`-эквивалент:
  `gwe.alife` шлёт событие `object_spawned` → адаптер отдаёт `pstor` записи). Объекты, которых нет в сейве (пропущены при
  загрузке, `on_save_objects_skipped`), — выкинуть из блока (как `utils.table_drop_keys` в `alife_storage_manager:444-458`).
- Версии: `db.objects` v1 (плоские `pstor`-скаляры) → v2 (вложенные таблицы, `CTime`-таблицы). Миграции — через `SaveSectionRegistry`
  (план 45 §8.1).
- **`marshal` не нужен:** `gwe.save` `w:table/r:table` уже даёт бинарный формат таблиц (`gwe-save/src/value.rs`, 38 КБ).
  `USE_MARSHAL`-ветку GW-скриптов при этом заменяет адаптер `alife_storage_manager` (или его переписанный эквивалент) — см. §6.4.

**3.5.5. Чистка при выгрузке/hot-reload.**

- Снятие записи — по владельцу сущности (`gwe.script.store_release(id)` на `net_destroy`/удаление сущности) и по владельцу
  модуля: у каждой записи (и каждого зеркалируемого поля) — `owner: Option<Owner>` (план 45 §8.1 уже вводит `Owner` для
  объектов мира). При выгрузке аддона/перезагрузке модуля — `gwe.script.store_drop_owner(owner)` (новый вызов), чистит
  только его записи/поля.
- Малые Lua-реестры чистит сам модуль-писатель в `on_unload`/`net_destroy` (как сейчас `db.del_*`).
- `gwe.script.store_clear()` — при выходе в меню/новой игре (аналог пересоздания Lua-состояния в xray).

**3.5.6. MP.**

- Сервер авторитетен: `db.storage[id]` живёт на хосте; клиент получает только реплицируемые сущности и их `pstor`
  (по правилам `ReplicationRegistry` — план 45 §8.2; `pstor` — состояние схем NPC, оно уже часть `WorldSim`-снапшота в GWE:
  `docs/saves.md:525` «Lua-мета» в `GWESNAP\0`).
- `db.actor` на клиенте — локальный (свой актор); `pstor` чужих акторов — read-only/отсутствует.
- Записи, созданные клиентским аддоном (UI), не реплицируются и не сохраняются в серверный сейв (`Owner::Client`).
- Сетевые пакеты X-Ray (`net_*`, 249 вызовов в 1 файле) не переносим — `gwe.net.rpc`/`gwe.net.events`.

**3.5.7. Что остаётся на Lua и не требует Rust вообще.**

`db.script` (переписать в `scripts/db/main.lua` 1:1 по смыслу: 46 полей + мутаторы), `npc_storage_bridge.script`
(переименовать в адаптер над `gwe.script.*`; логика прокси — та же), `actor_proxy.script`, `story_objects.script`,
`game_relations.script`, `utils.save_var/load_var/save_ctime/load_ctime`.

**3.5.8. Что проверить тестами.**

1. `db.storage[id] = {}` → чтение/запись полей, `pairs(db.storage)` видит id, `pairs(record)` — нет (как в GW).
2. `db.storage[id].pstor.x = 1` → `utils.load_var(obj, "x")` == 1; после `store_release(id)` — `nil`.
3. `db.storage[id] = nil` → запись исчезает из `pairs(db.storage)` и из индекса Rust (`store_has` false).
4. `db.actor:give_info_portion("x")` → `gwe.dialogs.has_info("x")`; `db.actor.health = 1` → `gwe.actor.state().hp == 1`.
5. Зеркалируемое поле: `db.storage[id].wounded = {...}` → `gwe.script.field_get(id, "wounded")`; после `release` — nil.
6. Save→load: 3 объекта с `pstor`/`pstor_ctime` → байты детерминированы, после load значения совпали; пропущенный объект выкинут.
7. Hot-reload модуля: запись модуля исчезла, чужие записи целы; `db` и `db.storage` — тот же объект (`rawequal`).
8. Нагрузка: 5 000 записей × 20 полей — время `pairs(db.storage)` и `store_ids()` (мс).
9. MP: 2 клиента — `pstor` NPC приходит с хоста, клиентский UI-аддон пишет только свой `Owner::Client`-слой.

---

## 4. `system_ini`/`ini_file`: кэшированный VFS-прокси LTX

### 4.1. Что реально используется

| Метод / функция | GW hits | Семантика в xray-16 | В GWE |
|---|---|---|---|
| `system_ini()` | 257 / 81 | `pSettings` (system.ltx), один объект на процесс (кэш обёрток `script_ini_file_script.cpp:64-80`) | синглтон-хендл `ConfigStore::system()`; **только чтение** (в GW `w_string` на system_ini не вызывается) |
| `ini_file(path)` | 75 / 52 | новый `CInifile` на каждый вызов (`constructor<lua_State*, pcstr>`); путь — относительно `$game_config$`, абсолютный — как есть | хендл: чтение из кэша `Arc<LtxDocument>`, запись — copy-on-write |
| `game_ini()` / `openxray_ini()` | 9 / 0 | `pGameIni` (game.ltx) / `pSettingsOpenXRay` | тот же стор, другой корень |
| `create_ini_file(string)` | 7 | `CInifile` из строки в памяти | `ConfigStore::from_string` |
| `section_exist(s)` | 287 | bool | `LtxDocument::section` (имена секций регистронезависимы, `ltx.rs:116-120`) |
| `line_exist(s, k)` | 149 | bool | `LtxSection::contains` |
| `line_count(s)` | 87 | число строк секции | `LtxSection::len` |
| `r_string(s, k)` | 40 | `LPCSTR`; на отсутствующей строке — ассерт/ошибка | `LtxSection::get` → строка или `nil` (ошибку не бросать, один warn на ключ) |
| `r_float` 75, `r_s32` 35, `r_u32` 42, `r_bool` 55 | 207 | типизированное чтение (числа — `atoi/atof`, bool — `true/1`) | конверсия из строки в Rust (с `nil` при отсутствии) |
| `r_line(s, i, "", "")` | 73 | `res, name, value` (out-параметры), `i` с 0 | `LtxSection::items[i]` |
| `r_string_wq` 1, `r_clsid` 1, `r_token` 1, `r_vector` 1 | 4 | — | по мере надобности |
| `section_for_each(fn)` | 35 | колбэк на каждую секцию | `section_names()` → обход в Lua |
| `section_count()` / `fname()` | 2 / — | — | есть в `LtxDocument`/хендле |
| `r_string_ex`/`r_float_ex`/`r_bool_ex`/`r_line_ex` | **1 096** | **Lua-надстройка** `_g.script:2549-2640` (`function ini_file.r_string_ex(...)`) + `ini_cache[ini]` | остаётся Lua как есть (методы добавляются в таблицу класса `ini_file` — shim обязан разрешать `function ini_file.X(...)`) |
| `w_string(s, k, v, comment)` | 3 (+252 `w_value`) | запись строки с комментарием (4-й аргумент) | `LtxSection` мутация + writer (см. 4.4) |
| `remove_line` 18, `truncate` 15 | 33 | удаление строки / очистка файла | мутация документа |
| `save_as(path)` / `save_as_direct(path)` | (в `ini_file_ex:save`) | запись через слой FS / мимо слоёв (файл пака локаций) | writer + writable-слой (`AssetFs` W0 уже имеет writable-область) |
| `save_at_end(bool)` 3, `set_readonly(bool)` 3, `set_override_names(bool)` 3 | 9 | управление автосохранением/режимом | флаги хендла; `save_at_end(false)` в GW ставится всегда (`_g.script:2690`) |
| `ini_file_ex` (Lua-класс) | 37 конструкторов; `r_value` 448, `w_value` 252 | обёртка `_g.script:2674-2872`: кэш значений, `collect_section`, `get_sections`, `reload`, `truncate`, `save`, `remove_line` | оставить как есть; ей нужны перечисленные примитивы + `getFS():update_path("$game_config$", "")` |
| `utils.ini_cached(path)` / `ini_cached_clear()` | 16 / 1 | Lua-кэш объекта ini по пути (`utils.script:2095-2119`) | оставить; `system_ini()` и `ini_file`-хендлы должны быть стабильными объектами |

### 4.2. Особенности семантики, которые надо сохранить

1. **Имена секций регистронезависимы** (в `CInifile` и в `LtxDocument` — lower-case); ключи — как в файле (у `LtxSection::get`
   сначала точное совпадение, потом case-insensitive).
2. **`#include` и `[section]:base`** — `LtxDocument::load` уже резолвит `#include` рекурсивно относительно файла и копирует
   элементы базовых секций (`crates/gwe-assets/src/ltx.rs:1-20, 97-114`). Это ровно поведение `CInifile::Load`.
3. **`r_string` на отсутствующей строке** в движке — ассерт/исключение; поэтому GW везде либо проверяет
   `section_exist`/`line_exist`, либо зовёт `_ex`. В GWE-прокси: возвращать `nil` и один раз писать warn (мягче, не
   ломает guard-паттерны), но `_ex`-обёртки из `_g.script` при этом работают как в GW.
4. **`r_line`**: `local res, id, val = ini:r_line(section, i, "", "")`, `i` от `0` до `line_count-1`
   (`ini_file_ex:collect_section`, `_g.script:2801-2810`).
5. **`w_string(s, k, v, comment)`** — 4 аргумента; пустой ключ `""` допустим (`state_config.script:171` пишет
   «безымянную» строку секции). После записи секции с пустыми ключами формат на диске отличается от распарсенного →
   `ini_file_ex:reload()` (комментарий `_g.script:2695-2700`) — значит, writer должен уметь писать и `key = value`,
   и «значение без ключа» (в LTX это `= value`/`value`).
6. **`save_as` vs `save_as_direct`**: первый — через слой FS (пак-локальность), второй — мимо (файл самого пака
   локаций, абсолютный путь; `ini_file_ex:save`, `_g.script:2716-2726`).
7. **`save_at_end(false)`** обязателен для `advanced_mode` (иначе деструктор `CInifile` перезапишет файл на диске
   устаревшим in-memory состоянием — комментарий в `_g.script:2683-2689`). В GWE деструктора нет, но семантику
   «запись только по явному `save`» сохранить.

### 4.3. Дизайн: `ConfigStore` в Rust + Lua-прокси `ini_file`

**Rust (`gwe-configs` или `gwe-lua-api/src/configs.rs`, сейчас там только `LazyConfigs` для экипировки/торговли):**

```
gwe.configs.system()                       -- хендл system.ltx (синглтон)
gwe.configs.open(path)                     -- хендл ini_file(path) (новый объект; чтение из общего кэша)
gwe.configs.from_string(text)              -- хендл из строки (create_ini_file)
gwe.configs.read(path, section, key)       -- составной вызов: value | nil (1 FFI вместо section_exist+line_exist+r_string)
gwe.configs.section(path, section)         -- { key = value, ... } (копия секции)
gwe.configs.sections(path)                 -- [names]
gwe.configs.write(path, section, key, value[, comment])  -- мутация (copy-on-write)
gwe.configs.save(path)                     -- записать в writable-слой
gwe.configs.invalidate(path | nil)         -- сброс кэша (nil = весь)
```

`ConfigStore`: `RwLock<HashMap<String, Arc<LtxDocument>>>` по виртуальному пути; `ini_file`-хендл — userdata
(`IniHandle { path, owned: Option<LtxDocument>, readonly: bool, override_names: bool, save_at_end: bool }`).
Чтение: `Arc`-клон (без копирования). Первый `w_*`/`remove_line`/`truncate` — `Arc::try_unwrap` или `clone` документа
в `owned` (copy-on-write), так что `utils.ini_cached(path)`-хендл и `system_ini()` не портят общий кэш.
`save_as(path)` — сериализация `LtxDocument` в текст (writer-а в `gwe-assets/src/ltx.rs` **нет** — только парсер; нужен
новый `LtxWriter`) и запись через writable-слой `AssetRoot`/`AssetFs`.

**Lua-прокси (`xray_compat.rs` или отдельный `ini.lua`):**
- таблица класса `ini_file` с методами `section_exist/line_exist/line_count/r_string/r_float/r_s32/r_u32/r_bool/r_line/
  r_string_wq/r_clsid/r_token/r_vector/r_string_wb/section_for_each/section_count/fname/w_string/w_u32/w_float/w_bool/
  w_u16/w_s16/remove_line/truncate/save_as/save_as_direct/save_at_end/set_readonly/set_override_names`;
- метатаблица `__call` для `ini_file(path)` (конструктор) — тогда `function ini_file.r_string_ex(...)` из `_g.script`
  добавляется в **таблицу класса** и работает как в GW (важно: класс — таблица, а не только userdata-тип);
- `system_ini()` → один и тот же объект (иначе `ini_cache[ini]` из `_g.script` не попадает и растёт);
- `getFS():update_path(alias, rel)` — должен возвращать виртуальный путь, пригодный для `ini_file_ex` (`$game_config$`),
  иначе `ini_file_ex:__init` соберёт мусорный `self.fname` и `save()` уйдёт не туда (`_g.script:2679-2681`);
  `getFS():exist`, `file_copy`, `file_list_open` — по востребованию (редактор фракций копирует default → config).

### 4.4. Что делать с записью

- **Писать в writable-слой** (`<root>/appdata/...` через `AssetFs`), а чтение — с приоритетом оверлея: это
  GWE-путь (аддоны/редактор не портят `gamedata/configs`). Решение владельцу: или писать рядом с игровыми конфигами,
  как GW (`$game_config$/faction_editor_config.ltx`).
- `ini_file_ex` (Lua) остаётся; `save()` → `save_as(self.fname)`/`save_as_direct` (оба — в `ini_file`).
- `reload_faction_editor_config()` / `reload_system_ini()` — `gwe.configs.invalidate(path)` (и перечитать).
- Кто пишет: `gw_faction_editor/state_config.script` (38 ini-вызовов, `w_string` 2, `remove_line`, `truncate`),
  `ui_mm_opt_main` + `ui_mm_opt_*` (опции — `axr_options.ltx`), `axr_main_options`/`axr_keybind` (`axr_main.config`),
  `gw_options.script` (`gw_options.ltx`), `gw_spawner`/`gw_quick_game`/`gw_last_stand`/`gw_meat_supply` (свои конфиги),
  `gw_achievements_*` (прогресс), `gw_menu_language` (язык).

### 4.5. Производительность, кэш, инвалидация

- Топ-потребители: `stpk_utils` 70 (легаси CoC, не переносим), `ui_mm_faction_select` 38, `utils` 38, `_g` 38,
  `gw_faction_editor/state_config` 38, `tab_bases` 36, `gw_spawner` 25, `se_new_attachable_item` 25, `gm_orders` 19,
  `gw_layout_smarts` 18, `gw_tasks` 18, `gw_game_modes` 16, `gw_quick_game` 16, `simulation_objects` 16, `death_manager` 15.
- `_ex`-вызовы (1 096) уже мемоизированы в Lua (`ini_cache[ini]`), поэтому в Rust доходят только промахи; на промах
  `_g.script` делает **три** вызова (`section_exist` + `line_exist` + `r_string`) → составной `gwe.configs.read` (1 FFI)
  и/или оставить как есть (дешевле не усложнять). Замер: 100k `r_string_ex` на прогретом кэше — должен быть < 50 мс.
- `utils.ini_cached(path)` (16 вызовов) — кэш **хендла** по пути; при copy-on-write хендл может держать собственный
  `owned`-документ, если кто-то его мутировал (в GW такие файлы не пишутся — комментарий `utils.script:2090-2094`).
- Инвалидация: по `(mtime, size)` файла при первом обращении после `gwe.configs.invalidate(path)`; `invalidate(nil)` —
  всё (после `reload_faction_editor_config`, пересканирования конфигов `axr_keybind:312` → `ini_cached_clear`).

### 4.6. Тесты

1. `system_ini():r_string("actor", "health_restore_speed")` == значение из `system.ltx` (с учётом `#include`).
2. `ini_file("misc.ltx")`: `[section]:base` — наследование ключей; `#include` — секции из включённого файла видны.
3. `r_line` по индексу 0..`line_count-1` даёт те же пары, что `section_for_each`/файл.
4. `section_exist`/`line_exist`/`r_string` на отсутствующем — `false`/`nil` без ошибки и без падения.
5. `ini_file_ex`: `w_value` → `save` → `reload` → `r_value` (bool `false`, число, список через `, `) совпадают.
6. `ini_file_ex:collect_section`/`get_sections` на реальном конфиге.
7. `ini_cached(path)` — второй вызов не парсит (счётчик парсинга в `gwe-configs`), `ini_cached_clear()` — парсит снова.
8. `rawequal(system_ini(), system_ini())` == true; `ini_file("a.ltx") ~= ini_file("a.ltx")`.
9. Запись: `w_string` + `save_as` → файл в writable-слое; чтение после `invalidate` видит новое значение.
10. Кодировка/UTF-8: кириллица в значениях и комментариях сохраняется (в GW конфиги UTF-8/CP1251 — проверить на
    `faction_editor_config.ltx`).

---

## 5. `get_hud` / `CScriptXmlInit` и `ui_*`: почему нельзя шимить и как портировать

### 5.1. Объём и паттерны

- `get_hud()` — 84 / 40 файлов; методы: `AddCustomStatic` 19/17, `GetCustomStatic` 38/18, `RemoveCustomStatic` 21/12,
  `AddDialogToRender` 9/8, `RemoveDialogToRender` 8/7, `ShowDialog` 38/26, `HideDialog` 77/40 (последние два — на разных
  объектах, не только HUD).
- `CScriptXmlInit()` — 66 / 59 файлов; `ParseFile` 55 / 49 вызовов, **46 разных XML** (`ui_itm_main.xml` 3,
  `gw_bodycam_hud.xml` 2, `gw_mutant_evolution.xml` 2, `gw_new_game.xml` 2, `heli_progress.xml` 2, `ui_debug_main.xml` 2,
  `ui_dyn_msg_box.xml` 2, `ui_smart_capture_info.xml` 2, `gw_aurelius_hud.xml`, `gw_command_hud.xml`, `gw_exit_dialog.xml`,
  `gw_load_dossier.xml`, `gw_meat_eye.xml`, `gw_meat_pda.xml`, `gw_meat_terminal.xml`, `gw_menu_footer.xml`,
  `gw_menu_language.xml`, `gw_quick_game_menu.xml`, `gw_survival_results.xml`, `gw_survival_roulette.xml`, `ui_dyn_huds.xml`,
  `pda.xml`, `ui_slot_hud.xml`, `ui_mm_faction_select.xml`, `ui_addon_azazel_faction_chooser.xml`, …).
- `Init*` (любой получатель): `InitStatic` 368, `InitTexture` 78 (метод `CUIStatic`), `ParseFile` 63, `InitButton` 34,
  `InitScrollView` 31, `InitCheck` 29, `InitFrame` 29, `InitWindow` 24, `InitTextWnd` 20, `InitTrackBar` 18, `InitListBox` 18,
  `InitMessageBox` 16, `InitComboBox` 13, `InitEditBox` 8.
- Колбэки: `AddCallback` 253 в 54 файлах; `ui_events.*` 337 в 60 файлах, 20 имён: `BUTTON_CLICKED` 144,
  `WINDOW_KEY_PRESSED` 50, `STATIC_FOCUS_LOST` 26, `STATIC_FOCUS_RECEIVED` 21, `WINDOW_KEY_RELEASED` 15, `LIST_ITEM_CLICKED` 11,
  `WINDOW_LBUTTON_DB_CLICK` 10, `BUTTON_DOWN` 10, `MESSAGE_BOX_YES_CLICKED` 9, `EDIT_TEXT_COMMIT` 9, `MESSAGE_BOX_OK_CLICKED` 7,
  `LIST_ITEM_SELECT` 7, `MESSAGE_BOX_NO_CLICKED` 6, `MESSAGE_BOX_CANCEL_CLICKED` 4, `TAB_CHANGED` 2, `EDIT_TEXT_CANCEL` 2,
  `WINDOW_RBUTTON_DOWN` 1, `MESSAGE_BOX_QUIT_GAME_CLICKED` 1, `MESSAGE_BOX_QUIT_WIN_CLICKED` 1, `MAIN_MENU_RELOADED` 1.
  В движке `ui_events` = `EnumUIMessages` (44 значения, `xrUICore/ui_export_script.cpp:323`).
- Типичный паттерн (`ui_main_menu.script:100-201`): `local xml = CScriptXmlInit(); xml:ParseFile("ui_mm_main.xml")`;
  `self:Register(xml:InitStatic("…", self), "id")`; `self:AddCallback("msg_box", ui_events.MESSAGE_BOX_OK_CLICKED, self.OnMsgOk, self)`;
  `self:ShowDialog()` / `HideDialog()`. `gw_ui/native.script` (146 строк) использует `xml:InitStatic(name, node)` как
  **прототип шрифта** (`Skin:font`: `prototype:GetFont()` → `node:SetFont(...)`) и `TextControl():SetTextColor(...)`.
- HUD: `get_hud():AddCustomStatic(id, true)` → `GetCustomStatic(id):wnd()` (корень окна из XML) → `AddDialogToRender(wnd)`
  (`gw_hud_widgets:135`, `gw_mode_panel:1090/1289`, `gw_notify:213`, `gw_command_hud:252`, `gw_menu_music:186`,
  `gw_mutant_evolution_ui:895`); `mask_hud.script` — `CScriptXmlInit` + `xml:InitStatic("hud_blur"..i, self)` +
  `db.actor:bone_position("bip01_head")` + `device().cam_pos`; `gw_aurelius_hud.script:60-135` — `level.present() and db.actor and get_hud()`.

### 5.2. Почему нельзя просто шимить

1. **Нет виджетного рантайма X-Ray.** `gwe-ui` — 12 видов узлов (`docs/ui.md:210-227`: `View/Text/Image/Button/Spacer/
   Scroll/VirtualList/Slider/Checkbox/Tabs/Modal/Tooltip`), `gwe-ui-xray` — только XML→layout→draw-list
   (`crates/gwe-ui-xray/src/lib.rs:1-16`), без событий, фокуса и колбэков. Ни `CUIWindow`-иерархии, ни `AttachChild`.
2. **Колбэки по id и типу события** (`AddCallback(id, ui_events.X, fn, self)` + `Register(node, id)`) — в `gwe.ui` колбэки
   на узлы есть, но модели «id + перечисление 44 событий» нет; её надо эмулировать (таблица `ui_events` + диспетчер).
3. **Часть `Init*` создаёт классы с особым поведением**: `CUIListBox` (скролл, `AddTextItem`, `GetSelectedItem`),
   `CUIComboBox`, `CUITrackBar`, `CUIScrollView`, `CUIMessageBox`/`CUIMessageBoxEx`, `CUIMMShniaga` (главное меню),
   `CServerList`, `CUIMapList`, `CUIKeyBinding`, `CUISleepStatic`, `CUIProgressBar` — их аналоги в `gwe.ui` неполные.
4. **`CUIStatic`-API в `gw_ui/native.script`**: `GetFont/SetFont/GetTextColor/TextControl():SetTextColor` — в `gwe.ui`
   шрифт/цвет задаются свойствами узла, а не объектом-контролом; адаптер должен переписать `Skin:font/label` на props.
5. **XML-вёрстка** (46 файлов, `#include`, `textures_descr`, `color_defs.xml`, локализация) — данные переносимы,
   но рантайм другой.

### 5.3. Маппинг X-Ray UI → `gwe.ui`

| X-Ray (`Init*`/класс) | GW-вызовов | `gwe.ui` | Пробел? |
|---|---|---|---|
| `InitStatic` / `CUIStatic` | 368 | `Text` или `Image` (или `View` с фоном) | шрифт — через `font_family`/`font_size` темы, не `SetFont` |
| `InitWindow`/`InitFrame`/`InitFrameLine` | 24/29/— | `View` (фон/бордер/радиус) | — |
| `InitButton`/`Init3tButton` | 34 | `Button` | — |
| `InitCheck` / `CUICheckButton` | 29 | `Checkbox` | — |
| `InitTrackBar` / `CUITrackBar` | 18 | `Slider` | — |
| `InitScrollView`/`InitListBox` | 31/18 | `Scroll`/`VirtualList` | `GetSelectedItem`, `AddTextItem` — через props/действия |
| `InitTab`/`CUITabControl` | 3 | `Tabs` | — |
| `InitProgressBar` | 3 | — | **нет узла** (нужен `Progress` или `Slider` readonly) |
| `InitEditBox` | 8 (+`EDIT_TEXT_COMMIT` 9) | — | **нет узла** `EditBox` |
| `InitComboBox` | 13 | — | **нет узла** `ComboBox` |
| `InitMessageBox`/`CUIMessageBoxEx` | 16 | `Modal` + `Button` | — |
| `InitTextWnd`/`CUITextWnd` | 20 | `Text` | — |
| `InitAnimStatic`/`CUISleepStatic` | — | — | нет (анимации — `gwe-ui` `anim`/тема) |
| `SetWndPos/SetWndSize/SetWndRect` | — | `NodeProps` (`width/height/anchor/flex/padding`) | — |
| `SetTextureRect/InitTexture/SetStretchTexture` | — | `Image` props (`texture`, `nine_slice`, `tint`) | — |
| `AddCustomStatic(id, bool)` + `GetCustomStatic(id):wnd()` | 19+38 | HUD-виджет/оверлей (`gwe.ui` HUD-слой или Rust-HUD, план 48) | — |
| `AddDialogToRender`/`RemoveDialogToRender` | 9/8 | overlay-слой (`Modal`/overlay-виды) | — |
| `HidePdaMenu`/`HideActorMenu`/`ShowActorMenu`/`UpdateActorMenu` | — | команды UI-приложения (`gwe.ui`/`gwe.command`) | — |
| `ui_events.*` | 337 (20 имён) | таблица `ui_events` в shim + `gwe.ui` колбэки узлов | — |
| `CScriptXmlInit`/`ParseFile` | 66/55 | `gwe.ui` экраны (Lua-описания) | XML → Lua-описание — конвертером (`gwe-ui-xray::xml::UiDocument` → `gwe.ui`-скрипт) |

### 5.4. Этапность портирования

| Этап | Что | Объём | Предусловия | Проверка |
|---|---|---|---|---|
| 1 | `gw_ui` kit (14 файлов, 5 952 строки) + адаптер `native` → `gwe.ui` | 14 файлов, почти чистый Lua (0 `db`/`level`/`alife`, 5 `utils.`, 11 `vector`) | `gwe.ui` узлы; недостающие `EditBox`/`ComboBox`/`ProgressBar`; темы/атлас/шрифты (`gwe-ui`/`gwe-ui-xray`) | демо-экран кита в `--ui-lua`; сравнение с GW-скриншотом |
| 2 | Простые диалоги: `ui_dyn_msg_box`, `ui_load_dialog`, `ui_save_dialog`, `gw_exit_dialog` | ~4 файла | этап 1 | окно открывается/закрывается, кнопки работают |
| 3 | Главное меню + опции: `ui_main_menu`, `ui_mm_opt_main` (2 964 строки) + 16 `ui_mm_opt_*`, `gw_options` (1 068) | ~20 файлов | этап 1–2 | каждая подвкладка опций; `opt_menu_on_accepted` |
| 4 | PDA: `pda` (588), `ui_pda_*_tab`, `gw_meat_pda`, карта-споты (зависит от `level.map_*`) | ~15 файлов | этап 3 + карта | вкладки PDA, споты |
| 5 | HUD-скрипты: `mask_hud` (537), `slot_hud`, `ui_hitmark`, `ui_enemy_health`, `gw_hud_widgets`, `gw_aurelius_hud`, `gw_bodycam_hud`, `gw_command_hud`, `gw_mode_panel` (1 282) | ~12 файлов | HUD-виджеты `gwe.ui`/Rust-HUD (план 48), `gwe.audio` (звуки шлема/радиации) | HUD-виджет на событиях `item_picked`/`player_damaged`; сравнение с GW |
| 6 | Редактор фракций (`gw_faction_editor`, 21 файл, 8 624 строки) | 21 файл | запись LTX (§4.4), `relation_registry` (§2.9) | round-trip `faction_editor_config.ltx`; все вкладки |

### 5.5. Что оставить как данные/кит

- 46 XML-файлов — как источник вёрстки; `gwe-ui-xray::xml::UiDocument` уже парсит X-Ray/GlobalWar XML (UTF-8/CP1251,
  фрагменты, `#include`, `crates/gwe-ui-xray/src/xml.rs`), `layout::UiResources` — строки, шрифты (`configs/fonts.ltx`),
  `textures_descr`, `color_defs.xml`. Использовать как загрузчик ассетов и как основу конвертера XML → `gwe.ui`-скрипт.
- Тема-таблицы `gw_ui/themes`, `gw_ui/theme`, `gw_ui/native_styles`, `gw_ui/templates` — оставить Lua (данные).
- `StringTable`/`gwe.loc` — уже есть (`api.rs:1168-1220`).

---

## 6. `require`: текущее состояние (W0) и что осталось

### 6.1. Текущее состояние (на 10:10, **не закоммичено**)

| Файл | Что делает |
|---|---|
| `crates/gwe-script-lua/src/fs.rs` (10.7 КБ) | `ScriptFs` (трейт: чтение/запись/существование/список) + `MemoryFs`; лимиты записи |
| `crates/gwe-script-lua/src/loader.rs` (20.1 КБ) | X-Ray-совместимый загрузчик: namespace `scripts/{name}.script` / `.lua` / `<name>/main.lua` в таблицу `this` с `__index = _G`, публикация глобала `<name>` **до** выполнения тела, вызов `<name>_initialize`; ленивый `_G.__index` (auto_load) с негативным кэшем и `errors()`; `Strict` — ничего не ставит |
| `crates/gwe-script-lua/src/loader_lua.rs` (15.2 КБ) | `PACKAGE_PRELUDE` (Standard): `package.path = "scripts/?/main.lua;scripts/?.lua;scripts/?.script;?/main.lua;?.lua;?.script"`, `package.loaded/preload/searchers`, `require` с обнаружением циклов (`require: circular dependency while loading module 'X'`), `dofile`, `loadfile`; `PACKAGE_TRUSTED_PRELUDE` (stdlib `package` + VFS-searcher в `package.loaders[2]`); `IO_PRELUDE` — VFS-`io` (`open/read/write/lines/seek/close/flush/type`, `io.lines/input/output/stdout/stderr/stdin`) |
| `crates/gwe-lua-api/src/scripts.rs` (11.3 КБ) | `AssetFs: ScriptFs` над `AssetRoot` + writable-область |
| `crates/gwe-lua-api/src/xray_compat.rs` (16.3 КБ) | `XrayCompat { shim, global_script, preload, actor_id, command_line }` + `SHIM_PRELUDE` (см. §6.5) |
| `crates/gwe-lua-api/src/api.rs` | `LuaApiConfig::xray`, `with_xray_compat`, `gwe.level.name()`/`gwe._level_name()` |
| `docs/scripting.md` | **ещё нет** (на `xray_compat.rs:19` есть ссылка) |

### 6.2. Как ложится на раскладку `scripts/<name>/main.lua`

- `require("scripts.gw_ui.kit")` → `scripts/gw_ui/kit/main.lua` (первый шаблон `scripts/?/main.lua`) ✔ — 100 вызовов `scripts.gw_ui.*`.
- `require("scripts.gw_faction_editor.main_view")` → `scripts/gw_faction_editor/main_view/main.lua` ✔ (16 вызовов).
- `require("scripts.gw_keybinding_data")` → `scripts/gw_keybinding_data/main.lua` ✔.
- Глобалы (`utils.debug`, `db.actor`, `xr_logic.…`) → `_G.__index` → `scripts/utils/main.lua` (шаблоны `.script` → `.lua` → `/main.lua`) ✔.
- `require("lua_extensions")` → `package.preload` → `__gwe_optional_module` → `nil` ✔ (`_g.script:322` не падает).
- `require("marshal")` → `nil` ⇒ `USE_MARSHAL = false` (см. §6.4).
- `require("lfs")` → **ошибка `module 'lfs' not found`** (3 файла: `ajam`, `jam`, `taunts`; ещё `gw_faction_editor/tab_visuals` зовёт `lfs.*` 6 раз — глобал `lfs`, в xray его регистрирует `xrLuaFix.cpp` `luaopen_lfs`; в GWE глобала нет → `attempt to index nil`).

### 6.3. Что ещё нужно от загрузчика (не проектировать заново)

1. **Единый кэш namespace и `require`.** `loader.rs` кэширует namespace по имени (`NamespaceState`), а `require` — в
   `package.loaded` по имени модуля. Если один и тот же файл грузится и как глобал (`utils`), и как `require("scripts.utils")`,
   получится два выполнения. В GW смешивания нет (`gw_ui/*` — только `require`; корневые — только глобалы), но
   `require("scripts.gw_keybinding_data")` (2) + возможный глобал `gw_keybinding_data` — проверить и свести к одному кэшу.
2. **Ошибка в модуле.** `require` кидает `error(...)` (как Lua), auto_load — логирует в `errors()`; поведение как в xray
   (ошибка валит вызывающего). Для smoke-прогона нужен доступ к `errors()` из Rust (есть) и в лог.
3. **`lfs`** — мини-VFS (`dir`, `attributes`, `currentdir`, `mkdir`, `touch`) на `ScriptFs` или отказ + правка 4 файлов
   (решение владельцу; §8.1).
4. **`io`** — VFS-`io` есть; `io.open(path, "wb")` в `alife_storage_manager` пишет `.scoc` в `$game_saves$` — при переходе
   на `gwe.save`-секции этот путь не нужен.
5. **`getFS()`** — 96 вызовов в 44 файлах (`sound_theme` 7, `ui_load_dialog` 7, `gw_faction_editor/state_config` 7,
   `taunts` 5, `gw_spawner` 4, `level_input` 4, `utils` 4, `gw_mutant_evolution_ui` 3): `update_path(alias, rel)`,
   `exist`, `file_list_open`, `file_copy`, `file_delete`, `dir_delete`, `append_path`. Сейчас `fs_stub` в shim возвращает
   пустой `update_path` и `exist=false` → `ini_file_ex` (абсолютный путь) и редактор фракций сломаются. Нужен
   `gwe.fs.*` (update_path/exist/file_list/file_copy) поверх `AssetFs` (или Lua-обёртка над `ScriptFs`).
6. **`loadstring`** — в LuaJIT есть (5 вызовов в 4 файлах) ✔; `loadfile` 1 (`alun_utils`) ✔; `dofile` 0.
7. **`os.*`** — 32 вызова в 15 файлах (`os.time` в `_g.script:335` для `math.randomseed`, `os.date`, `os.clock`,
   `os.getenv`?) — в `Standard` есть `os.time/date/clock` ✔ (`harden` убирает только `execute/remove/rename/tmpname/exit/setlocale`).

### 6.4. `marshal` — главное открытое место

- В GW `marshal` — **глобал**, который регистрирует движок: `xray-16/Externals/xrLuaFix/xrLuaFix.cpp:13-35`
  (`luaopen_lua_extensions`, `luaopen_lua_pack`, `luaopen_marshal`, `luaopen_lfs`), API — `marshal.encode/decode/clone`
  (`Externals/xrLuaFix/lua-marshal/lmarshal.c:533-541`, 548 строк C).
- `_g.script:322-324`: `require("lua_extensions"); marshal = require "marshal"; USE_MARSHAL = marshal ~= nil`.
- W0-shim: `package.preload["marshal"]` → `__gwe_optional_module` → `require` вернёт `nil` ⇒ `USE_MARSHAL = false`.
- **Последствия `USE_MARSHAL = false`:**
  `alife_storage_manager` — `on_game_start` (306), `CALifeStorageManager_before_save` (314), `_save` (392), `_load` (392+) —
  ранний `return` ⇒ **сейв GW-состояния отключён полностью**; `xr_logic.pstor_save_all/load_all` идут пакетным путём
  (`packet:w_u32/w_u8/w_stringZ`), а `net_packet`-userdata в GWE нет ⇒ `pstor` не сохраняется;
  `ui_load_dialog.script:600` (`marshal.decode(data)`) и `ui_mm_faction_select.script:322` (`marshal.encode(decoded)`) —
  падение `attempt to call a nil value` (при открытии этих окон); `gw_addons_entry:535` — под `if marshal and …` (безопасно).
- Варианты:
  - **(а) `marshal`-шим на Lua поверх `gwe.save`**: `marshal.encode(t)` = `gwe.save._encode_table(t)` → строка,
    `decode(s)` = `_decode_table(s)`, `clone(t)` = `decode(encode(t))`. Тогда `USE_MARSHAL = true` и `alife_storage_manager`
    оживает, но он пишет `.scoc` через `getFS():update_path("$game_saves$")` + `io.open(..., "wb")` — это чужой формат
    сейва, который GWE не читает (`GWESAVE\0`).
  - **(б) `marshal = nil` (как сейчас)** и **не грузить** `alife_storage_manager`/`ui_load_dialog`/`ui_mm_faction_select`
    (или обернуть их вызовы), а сохранение/загрузку делать своим адаптером: `gwe.save.on_save/on_load` + блоки `db.objects`
    (§3.5.4) + `set_save_marker`-шим.
  - **Рекомендация — (б)** (не эмулировать `.scoc`/marshal). Для W0–W2 (без сейвов) достаточно (б); решение нужно до W5.

### 6.5. Что в W0-шиме уже есть (для сверки)

`xray_compat.rs` (`SHIM_PRELUDE`): `log/log1/error_log/lua_error/flush/flush1/print_stack/prefetch/verify_if_thread_is_running/
editor()/callstack()/command_line()/get_platform()/get_path_separator()`; `time_global()/time_global_async()` =
`gwe.time()*1000`; `device()` (таблица с `time_global`); `game.translate_string` → `gwe.loc`; `game.time()`;
`game.CTime()` (нулевой стаб) + `game.get_game_time()`; `get_console():execute` → `gwe.cvars.set`; `class "name"(base)`
с размещением в namespace; `db.actor`-прокси (18 методов: `id/name/alive/position/level_vertex_id/game_vertex_id/money/
has_info/give_info_portion/disable_info_portion/is_talking/object/iterate_inventory/transfer_item/active_item/active_slot/
give_money/give_game_news`); `axr_main` (реестр колбэков `callback_set/unset/is_declared/event_source/callback_exists/
callback_count/make_callback` с троттлингом по `time_global`, 37 «объявленных» имён); `utils`-заглушка; `level`-заглушка
(`name()` — настоящий; остальное — `stub_table` → функция, возвращающая `nil`, с warn раз на имя); `system_ini()`-заглушка;
`ini_file` → `nil` + warn; `alife()`/`getFS()`-заглушки; `get_hud()/game_graph()/patrol()/get_story_object*` → `nil`;
`__gwe_xray_stub_global` (для отсутствующих `utils`/`db`/`level`); `__gwe_xray_on_namespace` (`db.actor`);
`package.preload` для `lua_extensions`/`marshal`.

**Замечания к W0-шиму (найдено при разборе, не правил):**
1. `stub_table` возвращает **функцию** на любое имя → ломает guard-паттерны `if level.get_target_obj then …`,
   `if level.evolution_end then …`, `if relation_registry and relation_registry.X then` (последний — не заглушка, но
   принцип тот же). Надо: `nil` для неизвестных имён, известные-но-нереализованные — явным списком.
2. `db.storage` в `__gwe_xray_stub_global` — пустая таблица **без** метатаблицы `npc_storage_bridge`/`gwe.script`;
   после загрузки настоящего `db.script` метатаблица появляется (там `setmetatable`), но `npc_storage_bridge.install`
   смотрит на `_gw_internal.npc_storage` (в GWE — `nil`) → прокси не ставится; `db.actor` подменяется
   `__gwe_xray_on_namespace` только если `rawget(table, "actor") == nil` — в `db.script` `actor = nil` (rawget nil) →
   подмена сработает, но `db.add_actor(obj)` затем перезапишет `db.actor = obj` (настоящий объект из `gwe.classes`, если
   он есть, иначе — что передали). Нужно решить: `db.actor` — всегда прокси-таблица (тогда `add_actor` не должен
   перезаписывать, или перезапись должна ставить прокси).
3. `sound_object` в шиме не определён вообще → первый `sound_object(...)` в `sound_theme.load_sound()` упадёт.
4. `game.get_game_time()` — нулевой `CTime`: `:diffSec` вернёт 0 → `deserialize_timer_map` уйдёт в fallback.
5. `time_global()` от `gwe.time()` (сек от `LuaApi::open`) — при hot-reload/пересоздании VM сброс.

---

## 7. Дорожная карта и приоритеты

Волны — по плану 49 §5 (W0 фундамент, W1 данные/кит/реестры, W2 P0-путь, W3 контент, W4 ALife/окружение, W5 сейвы/сеть).

| API / механизм | Волна | Зависимость от движка (что должно быть до) | Проверка / критерий |
|---|---|---|---|
| Загрузчик, `require`, `package`, `io`, `dofile`/`loadfile`, `_G`-namespace | **W0** (в дереве, не закоммичен) | `ScriptFs`/`AssetFs` (есть) | `_g`/`utils`/`db` грузятся; `require("scripts.gw_ui.kit")` возвращает таблицу; повторный `require` — тот же объект |
| `time_global()`, `time_global_async()` | **W0** (есть, но семантику поправить) | `gwe.time.monotonic_ms()` (мс от старта процесса/ядра, не от VM) | монотонен; не сбрасывается при reload модуля |
| `game.get_game_time()`, `game.time()`, `game.CTime`, `level.get_time_hours/minutes/days`, `get/set_time_factor`, `change_game_time` | **W0–W1** | `gwe.time.game_ms()` (игровые мс, сохраняемые; сейчас только `tick*1000/hz` в метаданных сейва) + календарь (Y/M/D/h/m/s/ms) | `CTime:get/set/diffSec`; `get_time_hours` после `change_game_time(0,3,0)`; время переживает save→load |
| `level.name()`, `level.present()`, `level.object_by_id(id)` | **W0** | `gwe.level` + `gwe.classes`/ECS (`gwe.entity`) | online-объект найден, offline → `nil` |
| `level.vertex_id/vertex_position/vertex_in_direction/game_vertex_id/valid_vertex/high_cover_in_direction/low_cover_in_direction` | **W1** | `gwe-nav::NavGraph` (`nearest_node`, `node_position`, `node_cover`, `is_valid_node`) + экспорт | round-trip `vertex_id(pos)` ↔ `vertex_position(vid)`; `vertex_in_direction` |
| `level.ray_pick`, `get_bounding_volume`, `objects_in_radius`, `get_target_obj/dist`, `show_weapon`, `enable/disable_input`, `show_indicators` | **W2** | физический луч (`gwe-physics`), AABB (`gwe-nav`/`gwe-assets-xray`), `gwe.input`/HUD-флаги | `ray_pick` в стену/объект; `objects_in_radius` с clsid |
| `level.map_*` (споты карты) | **W3** | подсистема карты/спотов (**нет**) | add/has/remove/change spot |
| `level.add/remove_cam_effector`, `add/remove_pp_effector`, `set_pp_effector_factor`, `add/remove_complex_effector` | **W3–W4** | эффекторы в `gwe-render` (**нет**) | эффект применён/снят |
| `level.get/set_weather*`, `is_wfx_playing`, `rain_factor` | **W4** | `gwe.weather` (план 38 — только предложение) | смена погоды/погодного FX |
| `level.command_*`, `evolution_*`, `ui_preview_*`, `preview_model_*`, `draw_*`, `ui_anchor*`, `survival_*`, `weather_lock*`, `aurelius_hud_state`, `spawn_item`, `send`, `spawn_phantom` | **не тащим** (отдельные фичи GW-движка) | — | — |
| `db` — `db.script` (46 полей + мутаторы), малые реестры | **W0** (Lua, без Rust) | `db`-фасад в shim (один объект на VM) | `db.script` грузится; `db.add_obj/del_obj`, `db.add_stalker` и др. |
| `db.actor` (прокси) | **W0** — ~20 самых частых методов (`id/object/money/health/has_info/give_info_portion/position/…`); **W2** — инвентарные (`item_in_slot/active_item/active_slot/iterate_inventory/transfer_item/activate_slot`) | `gwe.actor`/`gwe.inventory`/`gwe.dialogs`/`gwe.items`/`gwe.classes` (есть) | `db.actor:give_info_portion` → `gwe.dialogs.has_info`; `db.actor.health = 1` → `gwe.actor.state()` |
| `db.storage[id]` + прокси-запись + зеркало | **W0–W1** (фасад, `ScriptStore`/`ScriptFields` в `gwe-world`) | `ObjectTable` (есть) + компонент `ScriptFields` | §3.5.8 (1–5, 7–9) |
| `db` сейв/загрузка (`pstor`, `pstor_ctime`, `save_state`/`load_state`) | **W5** | `gwe.save`-хуки зовутся движком (44A/44D/44E — не подключены), `LuaSection` (есть) | save→load round-trip; детерминизм байтов |
| `pstor` (`utils.save_var/load_var/save_ctime/load_ctime`) | **W0** (Lua как есть, поверх `db.storage[id].pstor`) / **W5** (сериализация) | — | `save_var` → `load_var`; `pstor` переживает `net_destroy`/`net_spawn` |
| `set_save_marker` | **W5** (или W0, если `w/r` есть в хуках) | `w:len()/r:remaining()/w:u16/r:u16` (есть в `gwe.save`) | save/load/check сходятся |
| `system_ini()`, `ini_file()` чтение, `_ex`-обёртки | **W0–W1** | `ConfigStore` + `LtxDocument` (парсер есть), `getFS():update_path` | `r_string`/`_ex`/`r_line`/`section_for_each` |
| `ini_file` запись, `ini_file_ex`, `create_ini_file`, `remove_line`/`truncate`/`save_as` | **W1** | writer LTX (**нет** в `gwe-assets`) + writable-слой + `file_copy` | round-trip `faction_editor_config.ltx` |
| `story_object` (`get_story_object/_id`, `story_objects.script`) | **W1** | `story_id` в `gwe-alife::SpawnObject` (проверить) + `gwe.alife.story_object/story_id_of` | объект по story_id и обратно |
| `sound_object` (`sound_theme`, `xr_sound`, `mask_hud`, `surge_manager`, `trx_radio`) | **W2** | `gwe.audio.*` (**нет**) + `npc:play_sound` в `gwe.classes` | `play/play_at_pos/stop/playing/length/looping` |
| `get_hud`, `CScriptXmlInit`, `ui_*` | **W2–W3** (этапы §5.4) | `gwe.ui` + HUD-виджеты; недостающие узлы `EditBox`/`ComboBox`/`ProgressBar` | `gw_ui` kit → диалоги → опции → PDA → HUD |
| `relation_registry` | **W1–W2** | `gwe.relations.*` + конфиг отношений (`game_relations.ltx`) | goodwill/relation/default/reset |
| `game_graph` — `vertex(gvid):level_id()` | **W1** | `gwe-alife::GameGraph` (есть) + `gwe.alife.graph_vertex` | `level_id` для gvid из `all.spawn` |
| `game_graph` — `levels()`, `level_point`/`game_point`, `accessible`, `vertex_id` | **W4** | поля точек в `GraphVertex` (проверить) | `levels()` = число уровней |
| `patrol` (точки, `patrol_path_exists`) | **W4** | парс точек `level.game` (**новый код**), `gwe.alife.patrol` | `count/point/name/level_vertex_id`; `get_nearest` |
| `alife()` — `object(id)`, `level_name(level_id)`, `story_object`, `spawn`, `release` | **W0** (`object`, `level_name`) → **W4** (полный) | `gwe.alife` (сейчас только `squads()`/`terrain_count()`) | `alife_object(id)`; `alife():level_name(id)` |

**Что критично для первых smoke/портов (W0):** `require`/namespace (есть), `time_global` с правильной базой,
`game.get_game_time`/`CTime` (минимально — `get/set/diffSec`), `level.name/present/object_by_id`, `db`-фасад +
`db.actor` (~20 методов) + `db.storage` (backing + `pairs`), `system_ini()` чтение (`section_exist/line_exist/r_string/
r_float/r_bool/r_s32/r_u32/r_line/line_count`), `getFS():update_path`, `utils`/`_g` без ошибок загрузки, `alife():object(id)`
и `alife():level_name(id)`. Этого достаточно, чтобы `_g.script` + `utils.script` + `db.script` + `xr_logic` (частично)
загрузились и отработали smoke-сценарий из плана 49 §5.1.

**Что можно отложить:** карта-споты, эффекторы, погода, `game_graph` полный, `patrol`, `sound_object`, HUD, `ui_*`
(до W2–W4), `marshal`/сейв (W5), все GW-форковые `level.command_*`/`evolution_*` (отдельные фичи).

---

## 8. Решения владельцу, открытые вопросы и ограничения анализа

### 8.1. Решения владельцу

1. **`db` — подтвердить вариант D (гибрид C+D)** (§3.5): Lua-запись на объект + `ScriptStore`/`ScriptFields` в Rust
   (индекс и зеркало скаляров) + `db`-фасад. Альтернатива — B (реестры по видам), но в GW вид объекта в `db.storage`
   не хранится, и 140 файлов обращаются к `db.storage[id]` напрямую. Нужен также белый список mirror-полей: взять
   список из `xray-16/src/xrGame/addon_storage.cpp` (~120 ключей, `addon_storage.cpp:60-160`), но он привязан к
   нативным оценщикам GW-форка — в GWE список будет другим (по мере появления нативных читателей).
2. **`marshal`** (§6.4): (а) шим на `gwe.save` (оживляет GW-путь `alife_storage_manager`, но пишет `.scoc` — чужой формат)
   или (б) `nil` + свой адаптер сейва (`gwe.save`-секции). Рекомендация — (б).
3. **`lfs`** (§6.3): мини-VFS `lfs` на `ScriptFs` или отказ + правка 4 файлов (`ajam`, `jam`, `taunts`,
   `gw_faction_editor/tab_visuals`).
4. **Семантика времени:** `time_global()` — мс от старта процесса/ядра (не от VM, не игровое); `game.get_game_time()` —
   игровое, сохраняемое. Нужно ли `time_global_async()` отдельным таймером или тот же счётчик (в GW — UI-анимации).
5. **`level` GW-форк-методы** (`command_*` 33, `evolution_*` 34, `ui_preview_*` 18, `draw_*`/`ui_anchor*` 3,
   `survival_*` 6, `weather_lock*` 3, … — всего 64 метода / 155 вызовов): не тащим? (это фичи GW-движка, не X-Ray API).
6. **`ui_*`**: объём портирования (54 файла / 25 763 строки) и порядок (§5.4); нужны ли `gwe.ui` узлы `EditBox`,
   `ComboBox`, `ProgressBar` (сейчас их нет в 12 видах узлов).
7. **`db.actor`**: минимальный набор методов на W0 (предлагаю ~20: `id`, `object`, `name`, `alive`, `position`,
   `level_vertex_id`, `game_vertex_id`, `money`, `give_money`, `health` (r/w), `radiation`, `bleeding`, `power`, `satiety`,
   `psy_health`, `has_info`, `give_info_portion`, `disable_info_portion`, `is_talking`, `item_in_slot`, `active_item`,
   `active_slot`, `iterate_inventory`); как маппить свойства (`gwe.actor.state()` — проверить, есть ли там
   `radiation/bleeding/satiety/psy_health`, в `gwe.actor`/`gwe-sim` их не искал).
8. **`getFS()`**: нужен ли Lua-доступ к FS (96 вызовов в 44 файлах) и с какой областью записи (`appdata/`?).
9. **`ini_file` запись**: писать в writable-оверлей `appdata/` (GWE-путь) или в `gamedata/configs` (как GW)?
10. **`story_object`**: парсим ли `story_id` из спавна в `gwe-alife` (одно поле в `SpawnObject` + реестр)?
11. **`db.actor` vs `db.add_actor`**: в W0-шиме `db.actor` — прокси-таблица, а `db.script:add_actor` присваивает
    `db.actor = obj`; договориться, кто владелец (`add_actor` должен ставить прокси/не перезаписывать).

### 8.2. Ограничения анализа (что не читалось построчно)

- **GW-скрипты:** построчно — `db.script`, `npc_storage_bridge.script` (1-140), `_g.script` (фрагменты 310-350,
  1298-1343, 2095-2240, 2534-2872), `utils.script` (580-745, 955-1070, 2088-2125), `story_objects.script` (1-130),
  `xr_logic.script` (1240-1345), `actor_proxy.script` (1-45), `gw_ui/native.script` (1-90), `game_relations.script` (1-60),
  `bind_stalker.script` (54-200), `alife_storage_manager.script` (выборочно по grep), `sound_theme.script`/`mask_hud.script`/
  `ui_main_menu.script` (выборочно по grep). Остальные 550+ файлов — только частотный анализ и выборки.
- **xray-16:** читались выборочно: `level_script.cpp` (список экспортов, `get_object_by_id`, `is_level_present`,
  `map_add_object_spot`, `ray_pick`, `vertex_in_direction/vertex_position`, `get_time_hours/change_game_time`,
  `relation_registry`-функции), `script_ini_file_script.cpp` (целиком), `patrol_path_params_script.cpp` (целиком),
  `game_graph_script.cpp` (целиком), `UIGameCustom_script.cpp` (целиком), `device.cpp` (1200-1260), `xr_time.cpp/h`,
  `alife_simulator_script.cpp` (grep), `addon_storage.cpp` (60-140), `xrLuaFix.cpp`, `lmarshal.c` (520-548),
  `xrUICore/ui_export_script.cpp` (grep). `ScriptXMLInit.cpp` построчно **не читался** — список методов взят из
  `lua_help.script` (дамп движкового API GW, 330 классов) и `ScriptXMLInit.cpp:366`.
- **GWE:** читались `gwe-lua-api/src/{api.rs (фрагменты), world.rs, xray_compat.rs (целиком)}`, `gwe-script-lua/src/{init.rs,
  lib.rs, loader.rs (1-120), loader_lua.rs (1-200)}`, `gwe-lua-api/src/save/mod.rs` (grep), `gwe-save/src/lua.rs` (grep),
  `gwe-assets/src/ltx.rs` (1-120), `gwe-configs/src/{lib,registry}.rs` (grep), `gwe-alife/src/{game_graph,spawn,loader,smart}.rs`
  (grep), `gwe-world/src/*.rs` (grep), `gwe-nav/src/graph.rs` (grep), `gwe-ui-xray/src/lib.rs`, `gwe-audio/src/mixer.rs` (grep),
  `gwe-sim/src/lua_bridge.rs` (grep), `docs/{lua_api.md (фрагменты), saves.md (514-574), ui.md (208-268)}`.
- **Не проверялось (помечено в тексте):** работоспособность W0-загрузчика/шима (не запускал `cargo test`/`cargo build`);
  наличие `story_id` в `gwe-alife::SpawnObject`; поля `level_point`/`game_point` в `gwe-alife::GraphVertex`; состав
  `gwe.actor.state()`; наличие writer-а LTX в `gwe-assets`; наличие `clsid`-фильтра в ECS; поведение `gwe.ui` колбэков
  с именованными id; наличие `gwe-configs` для `game_relations.ltx`.

### 8.3. Расхождения с планом 49 (числа)

Подсчёт этого отчёта — другим стриппером/регулярками (комментарии и строки вырезаны, `(?<![\w.:])` перед корнем),
поэтому числа отличаются от плана 49 §3.1 на ±5 %: `level` 1 061 / 162 (план 49: 1 025 / 160), `db` 3 983 / 291
(3 810 / 290), `system_ini()` 257 / 81 (244 / 77), `get_story_object*` 120 / 24 (118 / 24), `game_graph()` 118 / 52
(113 / 52), `patrol(...)` 114 / 42 (106 / 39), `set_save_marker` 152 / 36 (148 / 35), `relation_registry` 53 / 10 (59 / 11),
`require` 169 / 97 (162 / 97), `sound_object(...)` 91 / 36 (205 / 38 — у плана 49, по-видимому, считались и упоминания
имени класса, включая комментарии/строки). Длины файлов: `xr_logic.script` — 1 524 строки (в плане 49 — 1 342),
`alife_storage_manager.script` — 558 (в плане 49 — 496); расхождение, вероятно, из-за способа подсчёта строк.
`db.script` — 160 строк (в плане 49 — 159).

## 9. Решения владельца (2026-12-26) и запущенные потоки

1. **`db`:** утверждён **гибрид C+D** (Lua-запись на сущности + Rust `ScriptStore`/
   `ScriptFields` с детерминированным индексом + `db`-фасад; `db.storage` — настоящая таблица;
   `db.actor` — прокси-таблица; `marshal = nil` + свой адаптер сейвов позже). Белый список
   mirror-полей утверждён (реализуется в `ScriptFields`, документируется в `docs/scripting.md`).
2. **`marshal`:** не эмулировать `.scoc`, `USE_MARSHAL=false`; старый GW-сейв-путь отключён до
   собственного адаптера на `gwe.save`-секциях.
3. **Параллельные потоки запущены 2026-12-26:**
   - `996d4363…` — 2C-2: руки/offhand/HUD-профили (`gwe-app`, `gwe-render` — новый слот левой руки,
     `HudRegistries`/`HudRigState`/`HudMeasures`, флаги `--viewmodel-left`/`--hud-suit`/`--hud-item`);
   - `4a8fd42d…` — `db` гибрид C+D (`gwe-sim` `ScriptStore`/`ScriptFields` + `gwe-lua-api`
     `db`-фасад/`db.storage`/`db.actor`, тесты на реальных GW `_g/utils/db`);
   - `4f985199…` — LTX writer/editor в `gwe-assets` (line-preserving правки/сериализация,
     кодировки/комментарии/include, write-target/appdata) — заготовка для `system_ini`/`ini_file`.
4. **Следом (после освобождения крейтов):** W1/W2 `ini_file`/`gwe.level`/время/события-колбэки/
   `alife.object`/`audio`/`get_hud`→`gwe.ui`; интеграция API-2b в `gwe-app`/`gwe-headless` и Lua
   `gwe.registry`; интеграция оружейного ядра; `lfs`/`getFS():update_path`; `ui_*` порт.

## 10. Решения владельца по §8.1 (2026-12-26)

1. **`lfs`** — делаем мини-VFS на `ScriptFs` (`dir`/`attributes`/`currentdir`/`mkdir`/`touch`).
2. **`time_global_async()`** — тот же монотонный счётчик мс, что и `time_global()`.
3. **64 GW-форковых метода `level.*`** (`command_*`, `evolution_*`, `ui_preview_*`, `draw_*`,
   `survival_*`, `weather_lock*`) — **не тащим**; при необходимости позже свои `gwe.*`.
4. **`ui_*`** — порт на `gwe.ui` в порядке: `gw_ui`-кит → диалоги → опции → PDA → HUD → редактор
   фракций; недостающие узлы **`EditBox`, `ComboBox`, `ProgressBar`** добавить.
5. **`db.actor`** — минимальный набор ~20 методов/свойств на W1 (остальные по востребованию);
   `health/radiation/bleeding/power/satiety/psy_health` мапить на состояние `gwe.actor`/симуляции.
6. **`getFS()`** — Lua VFS-доступ: чтение `gamedata/`+`appdata/` слоями, `update_path` как
   регистрация/кэш каталога, запись — в `appdata/` и (по явному требованию владельца) **в
   `gamedata/configs` как в GW** (см. п.7).
7. **Запись `ini_file`** — нужна возможность писать **и в `gamedata/configs` как GW**, и в
   `appdata/`-оверлей; выбор цели/оверлея поддерживается, чтение видит оверлей/изменённый файл;
   безопасные пути/лимиты/атомарная запись обязательны.
8. **`story_object`** — парсим `story_id` в `gwe-alife::SpawnObject` и заводим реестр
   story-id → объект.

**Статус подготовки:** LTX writer/editor (`LtxEditor`/`LtxFile`/`AppDataTarget`) сделан
(`ddcf908`, 3030 конфигов GW byte-for-byte); для п.7 добавляется write-target для
`gamedata/configs`; `db` гибрид C+D и 2C-2 руки/offhand — в работе (`4a8fd42d…`, `996d4363…`).

**Подтверждение владельца (повторно, 2026-12-26):** «по записи — нужна возможность писать и в
`gamedata/configs` как GW»: запись через Lua (`ini_file`/`getFS`) обязана уметь целить
`gamedata/configs` наравне с `appdata`, а не только appdata-оверлей; чтение должно сразу видеть
записанное (как в GW). Остальные пункты §10 — по рекомендациям реализации.

**Статус 2026-12-26:** LTX writer/editor + `GamedataConfigsTarget`/`LtxSaveTarget` сделаны
(`ddcf908`, `2dd5805`; 49 тестов, 3030 конфигов byte-for-byte); `db` гибрид C+D сделан (`e4c6ae7`;
`ScriptStore`/`ScriptFields` + 120 mirror-ключей + секция 9 `Script` + Lua `db`-фасад,
`gwe-sim` 76+2, реальный smoke GW); в работе 2C-2 руки/offhand (`996d4363…`). Дальше — W1 Lua
адаптер (`ini_file`/`getFS`/`lfs`/`gwe.level`/`time_global_async`/колбэки), `story_id` в
`gwe-alife`, `ui_*`→`gwe.ui` (`EditBox`/`ComboBox`/`ProgressBar`), интеграция API-2b и оружейного ядра.

**Потоки 2026-12-26 закрыты:** W1 Lua API (`ini_file`/`system_ini`/`getFS`/`lfs`/`time_global_async`,
запись в `gamedata/configs` по умолчанию и в `appdata` по режиму) — `f960266`; `story_id` в
`gwe-alife` — `6a00a5f`; узлы `EditBox`/`ComboBox`/`ProgressBar` в `gwe-ui` — `df26170`; интеграция
API-2b в `gwe-app`/`gwe-headless` (`RegistryCatalog`/`RegistryApp`, `registry_list`/`registry_owner`) —
коммит после `f960266`; перф-пункты плана 51 (порог seq/par, in-place/параллельный хвост
`move_characters_batch`) — `5a80808`. Общий прогон: `cargo test --offline --workspace` —
**2439 passed, 0 failed, 8 ignored** (+44/+1 к 2395/7), release `gwe-app`/`gwe-headless`/`gwe-tools`
зелёный, шейдеры 36/36. Дальше — остальные W1/W2 (`gwe.level.*`, колбэки,
`alife():object/story_object`, `gwe.audio`/`sound_object`, `get_hud`→`gwe.ui`), Lua-привязка новых
узлов `gwe.ui`, `ui_*`-порт в порядке §10.4 и интеграция оружейного ядра в `gwe-app`.

**Сделано (2026-12-26, §10.8 `story_id`):** `gwe-alife` — разбор состояния
`CSE_ALifeObject` в `spawn.rs` (`SpawnObject::{story_id, spawn_story_id, story_name}`,
`story_name_from_spawn_ini`, `SpawnFile::{story_objects, story_object, story_object_by_id}`),
новый `story.rs` (`StoryIndex`, `StoryConflict`), `AlifeRegistries::register_spawn_story_objects`;
тесты `tests/story_tests.rs` — 12 (9 синтетических + 3 по реальным данным), `gwe-alife` зелёный.
Реальный GW `all.spawn`: 369 имён `[story_object]` (уникальны), 18 числовых `m_story_id`, 1 объект с
обоими ключами (386 объектов с story id); 37 `level.spawn`: 381 имя, 43 числовых ида. Документация —
`docs/gameplay.md` §14. Остаётся по §10.8: фолбэк `system_ini()`-ключа `story_id` и динамические
стори-иды (`axr_dynamic_spawn.dynamic_story_id`) — Lua/рантайм W1/W2, связка `alife():story_object(id)`.

**Сделано (2026-12-26, W1 Lua API: §10 п.1, 2, 6, 7 + `gwe.configs`):** `gwe-lua-api` —
`xray_vfs.rs` (716; `XrayVfs`: пути `Config`/`Asset`/`AppData`, алиасы, `update_path`, чтение/запись/
копирование/удаление/листинг `FS_List*`, разбор LTX с `#include`/`[section]:base`),
`xray_fs_lua.rs` (508; `getFS()`, `FS`, `lfs`, `bit_*`), `xray_ini.rs` (681; `IniStore`, кэш, лимит
4096 хэндлов с LRU), `xray_ini_lua.rs` (263; класс-таблица `ini_file`, `system_ini()`/`game_ini()`/
`openxray_ini()`, `create_ini_file`, `reload_system_ini`, `gwe.configs.*`). Запись по умолчанию —
**в `gamedata/configs` как в GW** (`XrayCompat::ini_save_mode = LtxSaveMode::GamedataConfigs`),
режимы `AppData`/`Both` доступны; чтение всегда видит запись. `time_global_async()` = `time_global()`,
`gwe.level.get_time_hours/minutes/days` = 0 (календаря в Lua API нет). Тесты: новый
`tests/xray_ini_lua.rs` (663) — 10 тестов (в т.ч. запись по умолчанию в `gamedata/configs`,
`AppData`/`Both`, path-safety, `getFS`/`lfs`), реальный GW smoke без ошибок (запись только в temp);
`cargo test --offline -p gwe-lua-api -p gwe-script-lua -p gwe-sim` — 0 failed. Документация —
`docs/scripting.md` §6.2/§7/§8/§9, `docs/lua_api.md`/`.en.md` (1:1, 70=70 заголовков, новый раздел
`gwe.configs`). Ограничения: см. `docs/scripting.md` §9 (только VFS-пути, `#include` при записи не
раскрывается, `save_at_end`/`set_override_names` — флаги, `r_clsid`/`r_token` → nil и др.).
Остаётся по W1/W2: `gwe.level.object_by_id`/`vertex_*`/`present`, `gwe.time`/`game.CTime`/
`get_time_factor`, колбэки движка, `alife():object/story_object`, `gwe.audio`/`sound_object`,
`get_hud`→`gwe.ui`; журнал активных потоков — ниже.
