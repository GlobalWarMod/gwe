# 49. Анализ скриптов GlobalWar (`gamedata/scripts`) и план переноса логики в GWE

> **Статус на 28.12.2026 — Реализовано** · [Сводка](README.md#status) · `becdfb2`
>
> Исследование и карта переноса готовы. Есть пространства имён `.script` и `main.lua`, VFS для `require` и `io`, слой W0 и пробный запуск GW.
>
> **Границы реализации**
>
> Остаются перенос `gw_ui`, КПК, редактора и контента W1–W5, мост событий, ALife и замена GW `pstor`.
>
> Проверено по [`script-lua/loader.rs:160`](../crates/gwe-script-lua/src/loader.rs#L160).

Отчёт по задаче «что и как переписывать, чтобы сохранить ± ту же логику, как в GlobalWar».
Правок кода не делалось: прочитаны только источники, создан только этот файл.

**Источники (read-only):**

- эталон GW: `C:\Games\stalker\GW\GlobalWar\gamedata\scripts` (570 файлов);
- тестовый набор: `D:\Games\GlobalWarRust\gamedata\scripts` (582 файла);
- GWE: `C:\Games\stalker\GW\gwe` — `crates/gwe-lua-api/src/**`, `crates/gwe-script-lua/src/{init.rs,lib.rs}`, `crates/gwe-app/src/{main.rs,ui_lua_app.rs}`, `docs/lua_api.md`, `plans/45-addon-plugin-api.md`, `plans/46-xray16-gameplay-brief.md`, `plans/48-hud-viewmodel-integration.md`;
- движок xray-16 (механизм загрузки скриптов и шина событий): `xray-16/src/xrScriptEngine/script_engine.cpp`, `xray-16/src/gw_plugins/events_meta.json`.

**Метод:** SHA-256 по каждому файлу, подсчёт строк/байт/кодировок, частотный анализ вызовов регулярками (комментарии и строковые литералы вырезаны), выборочное чтение ключевых файлов. Все 570 файлов построчно не читались — границы оценок см. §6.

---

## 0. Главные выводы (TL;DR)

1. **Тестовый набор D — это точная копия эталона GW.** Все 570 общих файлов совпадают по SHA-256 (изменённых — 0, отсутствующих — 0, удалённых — 0). «Вперемешку с GWE» — это 12 новых `.lua`-файлов: 11 демо-модулей `gwe.*` (`gwe_demo`, `classes_demo`, `dialogs_demo`, `events_demo`, `hud_demo`, `inventory_demo`, `logic_demo`, `mp_demo`, `trade_demo`, `ui_demo`, `controls_demo`) и байт-в-байт дубль `mp_demo/mp_demo/main.lua`. Ни один из 570 GW-файлов слова `gwe` не содержит — **адаптации под GWE в скриптах ещё не начиналось**.
2. **Объём GW:** 570 файлов, 9 907 773 байта, 275 227 строк (включая пустые). 569 `.script` в плоском корне + 2 подпапки (`gw_ui/` 14 файлов, `gw_faction_editor/` 21 файл) + `.gitattributes`. Кодировки: 313 UTF-8 без BOM, 269 чистый ASCII, **0 CP1251** — перекодировать нечего.
3. **Часть объёма — данные, а не логика:** 21 файл не содержит ни одной функции (24 710 строк, 736 КБ), крупнейший — `sim_tables_faction_names.script` (20 003 строки, 595 КБ). Они переносятся как данные.
4. **Движковых зависимостей мало по числу имён, но они сквозные:** `db.*` (3810 обращений в 290 файлах), `utils.*` (2124/272), `se_obj`/`get_se_obj` (1241/69), `actor` (1147/66), `level.*` (1025/160), `alife()`/`alife_object` (921/126), `xr_logic.*` (754/125), `time_global` (562/158), `RegisterScriptCallback` (406/125). `get_object_by_name` в GW **не используется вообще (0 вызовов)**.
5. **Ключевая архитектурная разница.** xray-16 сам подхватывает `gamedata/scripts/<name>.script` как глобальную таблицу `name` (ленивая загрузка по первому обращению + автозапуск `<name>_initialize`), а `require` обслуживается подменённым `package.loaders` (`script_engine.cpp:1084–1116`). GWE грузит только `<root>/gamedata/scripts/<module>/main.lua` через Rust (`LuaApi::load_module_vfs`, `crates/gwe-app/src/main.rs:127`, `ui_lua_app.rs:261`), а в песочнице `Standard` нет `io`/`package`/`require`/`dofile`/`loadfile` (`crates/gwe-script-lua/src/init.rs:34–39`, `gwe-lua-api/src/api.rs:114`). Без X-Ray-совместимого загрузчика плоские 570 файлов в GWE не заработают.
6. **Покрытие API GWE** (по `docs/lua_api.md:15–32` и разделу «Чего в Lua API ещё нет», строка 1457): ЕСТЬ — `gwe.loc`, `gwe.dialogs.*` (87 XML / 841 диалог / 4445 фраз, info-флаги, хуки предикатов и действий), `gwe.trade.*`, `gwe.items/inventory/actor`, `gwe.classes` (прототипы `cse_*`/`se_*`, фабрика), `gwe.ui`, `gwe.save.*` (данные; хуки движком пока не зовутся), `gwe.net`, `Vector`/`vector`; ЧАСТИЧНО — `gwe.alife`, `gwe.logic`/`gwe.ai`, `gwe.events` (7 именованных событий против **206** событий в шине xray-16 и **97** имён колбэков в GW); НЕТ — `level`, `db`, `story_object`, `system_ini`/`ini_file`, команды консоли, `getFS`/`io`, `sound_object`, `get_hud`/`CScriptXmlInit`, `game.get_game_time`, `pstor`/`set_save_marker`, `require`.
7. **Рекомендация — трёхслойная стратегия** (§4): данные и чистые утилиты оставить как есть; ~30 имён движкового API закрыть тонким X-Ray-совместимым shim-слоем на Lua поверх `gwe.*`/событий; всё, что завязано на движковые подсистемы (ALife-симуляция, логика NPC, HUD, сейвы), переписывать в идиоматичные GWE-модули по плану 45 — и только после появления нужных экспортов (волны 0–2 в §5). P0-путь (оружие/аттачи/HUD) в GW-скриптах почти не описан логикой — он в конфигах и движке (план 46 §3.3–3.5), поэтому начинать перенос надо не с него.

---

## 1. Инвентаризация

### 1.1. Сводка D против эталона

| Показатель | Эталон GW | Тестовый набор D | Разница |
|---|---|---|---|
| Файлов | 570 | 582 | +12 |
| Байт | 9 907 773 | 10 000 723 | +92 950 |
| Строк (включая пустые) | 275 227 | 278 052 | +2 825 |
| `.script` | 569 | 569 | 0 |
| `.lua` | 0 | 12 | +12 |
| прочие (`.gitattributes`) | 1 | 1 | 0 |
| Подпапок | 2 | 13 | +11 |
| Файлов в корне | 535 | 535 | 0 |
| Идентичны по SHA-256 | — | **570 из 570 общих** | изменённых 0 |
| Новых только в D | — | 12 | |
| Отсутствует в D | — | 0 | |

Вывод: **D = эталон + 12 демо-файлов GWE**. Ни один файл GW не изменён, ничего не удалено и не заменено. Проверка «упоминание `gwe` в тексте» по 570 GW-файлам — 0 совпадений.

### 1.2. Файлы, добавленные в D (GWE)

| Файл | Строк | Байт | `gwe.*`-вызовов | Назначение (по первой строке файла) |
|---|---|---|---|---|
| `gwe_demo/main.lua` | 118 | 3 680 | 10 | демо Lua API v0 (единый мир) |
| `classes_demo/main.lua` | 306 | 10 668 | 25 | X-Ray-классы и фабрика спавна ALife |
| `controls_demo/main.lua` | 335 | 9 250 | 32 | экран управления: `gwe.input.*` + `gwe.ui.*` |
| `dialogs_demo/main.lua` | 205 | 8 484 | 36 | `gwe.dialogs.*` |
| `events_demo/main.lua` | 129 | 4 012 | 12 | именованные боевые события и офлайн-ALife |
| `hud_demo/main.lua` | 387 | 11 301 | 19 | HUD на `gwe.actor.*` / `gwe.inventory.*` |
| `inventory_demo/main.lua` | 340 | 10 802 | 44 | HUD + инвентарь (волна 19) |
| `logic_demo/main.lua` | 59 | 1 827 | 9 | слой схем/селекторов NPC (волна 18A) |
| `mp_demo/main.lua` | 185 | 6 378 | 42 | мультиплеер на `gwe.net.*` |
| `mp_demo/mp_demo/main.lua` | 185 | 6 378 | 42 | **точный дубль** `mp_demo/main.lua` (SHA-256 `B397BB89A9D35BBB…`) |
| `trade_demo/main.lua` | 219 | 7 727 | 27 | `gwe.trade.*` (волна 19A) |
| `ui_demo/main.lua` | 357 | 12 443 | 29 | декларативный UI (`gwe.ui.*`, UI-4) |
| **Итого** | 2 825 | 92 950 | | 11 уникальных модулей + 1 дубль (папка `mp_demo` весит 12 756 байт) |

Дубль `mp_demo/mp_demo/main.lua` — артефакт копирования (лишние 6 378 байт), его стоит убрать при следующей правке D-корня (не в этой задаче).

### 1.3. Разбивка по подпапкам

| Папка | Файлов | Байт | Комментарий |
|---|---|---|---|
| корень `scripts/` | 535 (GW) / 535 (D) | — | плоское пространство имён X-Ray: имя файла = глобальная таблица |
| `gw_ui/` | 14 | 255 017 | модовый UI-кит (`native`, `kit`, `controls`, `themes`, `screen`, `draw`, `atlas`, `anim`, `layout`, `item_grid`, `templates`, `theme`, `xml_view`, `native_styles`) — в GW; в D идентичен |
| `gw_faction_editor/` | 21 | 341 101 | редактор фракций/группировок (`main_view`, `state_config`, `actions`, `tab_*`, `popup_*`, `presets`, `public_api`, `pack_context`, `common`, `prompts`, `addon_tabs`) |
| 11 папок `*_demo/` | 12 | 92 950 | только в D (GWE) |

Итого 13 подпапок в D = 2 из GW + 11 папок GWE (в `mp_demo` — вложенная копия).

### 1.4. Кодировки и расширения

| Кодировка | Файлов |
|---|---|
| UTF-8 без BOM (есть не-ASCII) | 313 |
| чистый ASCII | 269 |
| CP1251 / невалидный UTF-8 | **0** |
| UTF-8 с BOM | 0 |

Расширения: `.script` 569, `.lua` 12, `.gitattributes` 1 (в D). Правило проекта «CP1251→UTF-8» для скриптов уже выполнено — конвертация не требуется.

### 1.5. Крупнейшие файлы GW (строк / байт)

| Файл | Строк | Байт | Что это |
|---|---|---|---|
| `sim_tables_faction_names.script` | 20 003 | 595 387 | данные: таблицы имён фракций/сквадов |
| `lua_help.script` | 12 054 | 258 095 | **дамп движкового Lua API** (330 классов + namespaces) — справочник поверхности X-Ray |
| `gw_tasks.script` | 5 741 | 207 695 | квесты аддонов: реестр + рантайм (156 функций) |
| `xr_effects.script` | 5 016 | 151 391 | 342 эффекта логики (`%=name%`) |
| `utils.script` | 4 004 | 139 890 | утилиты: debug/warn, pstor, se_obj, UI-диалоги |
| `ui_gw_spawner.script` | 3 333 | 128 220 | UI дебаг-спавнера |
| `state_mgr_pri_a15.script` | 3 328 | 94 751 | state-менеджер (animpoint/GOAP) |
| `xr_conditions.script` | 3 272 | 98 959 | 274 условия логики (`{=name}`) |
| `_g.script` | 3 097 | 94 531 | глобальные хелперы движка/мода |
| `sim_smart.script` | 3 093 | 139 271 | смарт-террейны симуляции |
| `gw_ui/controls.script` | 3 026 | 129 943 | UI-кит: контролы |
| `ui_mm_opt_main.script` | 2 964 | 124 773 | главное окно опций |
| `gw_registry.script` | 2 731 | 128 562 | реестры точек расширения GW (12 видов) |
| `xr_check_covers.script` | 2 530 | 182 486 | проверка smart covers |
| `alun_utils.script` | 2 442 | 65 125 | CoC-утилиты бинарного сохранения (`w_stpk`/`r_*`) |
---

## 2. Категории скриптов GlobalWar

Классификация — по имени файла и префиксам (скрипты GW однородны по префиксам). Суммы сходятся с §1.1 (570 файлов / 275 227 строк / 9 907 773 байта).

### 2.1. Сводная таблица категорий

| Категория | Файлов | Строк | Байт | Что это |
|---|---|---|---|---|
| ALife-симуляция (`sim_*`, `smart_terrain`, `smart_names`, `gulag_general`, `surge_manager`) | 19 | 37 970 | 1 292 761 | офлайн-мир: сквады, смарт-террейны, гулаг, выброс, `SIMBOARD` |
| Логика `xr_*`/`axr_*` | 60 | 36 969 | 1 378 559 | схемы поведения, действия/условия/эффекты, AXR-каркас |
| Ядро/склейка с движком (`_g`, `utils`, `db`, `class_registrator`, `lua_help`, `level_*`, `actor_*`, `alife_storage_manager`, `game_relations`, отладка, `move_mgr`, реестры релизов) | 41 | 31 590 | 921 034 | глобальные хелперы, движковые таблицы, отладка |
| UI движка (`ui_*`, `pda`, `pda_pda_flagger`) | 54 | 25 763 | 966 835 | меню, опции, PDA, окна диалогов/сохранения |
| Smart covers / animpoint / state-машины (`smart_covers*`, `state_*`) | 66 | 20 606 | 598 079 | укрытия, анимационные точки, state-менеджеры NPC |
| GW: UI/меню/HUD (`gw_ui_api`, `gw_menu*`, `gw_*menu`, `gw_hud*`, `gw_map*`, `gw_notify`, `gw_options*`, `gw_key*`, `gw_meat_*`, `gw_pause*`, `gw_slots`, `gw_timers`, `gw_hooks`, `gw_registry`, …) | 55 | 20 504 | 938 515 | модовый UI и его API |
| GW: спавнер/лейауты/смарты (`gw_spawner`, `gw_level_layout*`, `gw_layout_*`, `gw_routes`, `gw_tasks`, `gw_checkers*`, `gw_dialogs`, `gw_addon_*`, `gw_command*`, …) | 20 | 15 590 | 599 028 | инструменты и раскладка уровней, реестр квестов |
| Схемы объектов уровня (`sr_*`, `mob_*`, `ph_*`, `heli_*`, `zone_*`, новости) | 52 | 13 645 | 479 447 | скрипты, привязанные к объектам через `[logic]` в LTX |
| GW: режимы (`gw_survival_*`, `gw_lastline*`, `gw_last_stand*`, `gw_game_mode*`, `gw_challenges`, `gw_knockout`, …) | 26 | 9 926 | 422 479 | игровые режимы и их UI |
| Диалоги (`dialogs_*`, `dialog_manager`) | 19 | 9 069 | 310 124 | обработчики диалогов по локациям + менеджер |
| GW: редактор фракций (`gw_faction_editor/*`) | 21 | 8 624 | 341 101 | редактор фракций/группировок |
| GW: UI-кит (`gw_ui/*`) | 14 | 5 952 | 255 017 | `native`/`kit`/`controls`/`themes`/`screen` |
| Радио/музыка/звук (`trx_radio*`, `sound_theme`, `xrs_dyn_music*`, `xrs_stereo`, `sound_manager`, `closecaption`, `taunts`, …) | 14 | 5 296 | 180 802 | радио, плейлисты, темы, субтитры |
| Наследие Stalker/CoC (`stpk_utils`, `alun_utils`, `coc_treasure_manager`) | 3 | 4 947 | 142 448 | бинарное сохранение/утилиты CoC |
| Задания/инфопорции (`task_*`, `gm_*`, `info_portions`) | 13 | 4 815 | 166 003 | таск-менеджер, GM-задания фракций |
| `bind_*` | 23 | 4 570 | 159 007 | колбэки движковых объектов (binder'ы) |
| Предметы/торговля/апгрейды/аутфиты (`trade_manager`, `inventory_upgrades`, `itms_manager`, `outfit_marauder`, `mask_hud`, `slot_hud`, …) | 15 | 4 428 | 155 940 | торговля, апгрейды, снаряжение, HUD-слоты |
| GW: достижения (`gw_achievements_*`) | 5 | 4 387 | 193 990 | достижения: определения, источники, хранилище, UI |
| Разное (рендер-твики `ssfx_*`, `cam_effector_sets`, `flashlight`, `dxr_scopes`, `rx_ff`, `SW_patch`, `ajam`, `jam`, `spawner`, `ranks`, …) | 28 | 4 155 | 136 206 | правки движка/шейдеров, легаси |
| `se_*` (серверные классы объектов) | 12 | 2 002 | 76 650 | `se_actor`, `se_stalker`, `se_item`, `se_monster`, `se_zones`, `se_heli`, … |
| API аддонов (`addons.script`) | 1 | 1 789 | 106 240 | фасад аддонов: хуки + реестры |
| Достижения/энциклопедия `dxr_*` | 2 | 1 096 | 33 376 | наследие DXR |
| Прочее (`azazel_mode`, `death_manager`, `phantom_manager`, `trx_text_input_full`, `loadscreen`, `check_bip01_spine`, `.gitattributes`) | 7 | 1 534 | 54 132 | — |

### 2.2. Назначение и точки входа по категориям

**Ядро и склейка с движком (41 файл).**
`_g.script` (3 097 строк) — глобальные хелперы, которые в X-Ray ожидаются «из ниоткуда»: `strformat` (993), `printf` (1018), `GetString` (535), `alife_object` (358), `alife_release` (367), `RegisterScriptCallback` (387) / `UnregisterScriptCallback` (395) / `SendScriptCallback` (407), `has_alife_info` (1163), `IsMonster` (1544) / `IsStalker` (1574) / `IsSquad` (1581) / `IsSmart` (1702), `character_community` (1905), `abort` (1951), `give_info` (2042), `set_save_marker` (2104), `get_story_object` (2201) / `get_story_object_id` (2218), `empty_table` (1304), профилирование `npc_update_profile_*` (126–173).
`utils.script` (4 004) — `debug`/`warn`/`error` (1431/1538/1529), `save_var` (969) / `load_var` (1000) — запись в `db.storage[id].pstor`, `se_obj_save_var`/`se_obj_load_var` (1043/1050), `protect_addon_fn` (1574), `show_menu_dialog` (10), `clamp` (17), `smart_title` (1827), `level_vertex_position` (2127).
`db.script` — глобальная таблица состояния: `db.actor` (2 328 обращений в 240 файлах), `db.storage` (1 064/140), `db.offline_objects`, `db.zone_by_name`, `db.anomaly_by_name`, `db.actor_binder`, `db.used_level_vertex_ids`, `db.dynamic_ltx`.
`class_registrator.script` (133 строки) — см. §2.3. `game_registrator.script` — `register(object_factory)` + `get_game_clsid`. `ui_registrator.script`. `lua_help.script` — дамп движкового API (330 классов, namespaces; 11 886 строк документации), полезен как эталон списка экспортов X-Ray. Отладка: `debug_cmd_list.script` (1 920 строк — консольные команды), `xrs_debug_tools.script`, `profiler.script`, `memusage.script`, `utf8_utils.script`, `modules.script` (реестр схем, 64 `LoadScheme`).

**`xr_*`/`axr_*` (60 файлов, 36 969 строк).** Ядро игровой логики X-Ray: `xr_logic.script` (1 342 строки; `configure_schemes`, `activate_by_section`, `switch_to_section`, `try_switch_to_another_section`, `pick_section_from_condlist`, `parse_condlist`, `pstor_save_all` (1252) / `pstor_load_all`, `issue_event`, `check_action`), `xr_effects.script` (342 эффекта), `xr_conditions.script` (274 условия), `xr_actions_id.script` (94 id), `xr_evaluators_id.script`. Каркас AXR: `axr_main.script` (30 КБ) — реестр колбэков и мост к шине событий движка (`callback_set` 478, `callback_unset` 489, `make_callback` 498, `is_declared` 358, `event_source` 392, `engine_event_supported` 421; список 60+ имён событий в строках 366–380; `event_bus.subscribe` 439–440; `_gw_internal.event_bus_set_lua_adapter` 445–464; `on_game_start` 508; хуки меню 546–579), `axr_main_options.script`, `axr_trade_manager`, `axr_task_manager`, `axr_dynamic_spawn`, `axr_companions`, `axr_keybind`, `axr_logic`, `axr_beh`, `xr_meet/wounded/danger/abuse/gather_items/help_wounded/corpse_detection/cover/smartcover/sleeper/walker/camper/remark/animpoint/patrol/combat*`, `xr_sound`, `xr_hit`, `xr_death`, `xr_dialogs`, `xr_info`, `xr_zones`, `xr_gulag`, `xr_statistic`, `xr_check_covers`.

**`bind_*` (23 файла).** Точки входа движка: `bind_stalker.script` — главный binder актора (`init` 23, `actor_binder:__init` 34, `net_spawn` 55, `net_destroy` 85, `reinit` 144, `update` 178, `save` 339, `load` 382, `save_state` 427, `load_state` 469), `bind_stalker_ext.script`, `bind_monster`, `bind_item`, `bind_artefact`, `bind_trader`, `bind_restrictor`, `bind_smart_terrain`, `bind_smart_cover`, `bind_anomaly_field`, `bind_anomaly_zone`, `bind_camp`, `bind_campfire`, `bind_car`, `bind_container`, `bind_crow`, `bind_door_labx8`, `bind_faction`, `bind_heli`, `bind_level_changer`, `bind_physic_object`, `bind_red_forest_bridge`, `bind_signal_light`.

**`se_*` (12 файлов).** Серверные классы объектов, которые фабрика движка создаёт по `script_clsid`: `se_actor`, `se_stalker`, `se_trader`, `se_item` (в нём `se_physic`, `se_lamp`, `se_bolt`, `se_item_torch`, `se_detector`, `se_weapon*`, `se_outfit`, `se_helmet`), `se_monster`, `se_zones`, `se_artefact`, `se_car`, `se_heli`, `se_level_changer`, `se_smart_cover`, `se_new_attachable_item`, `se_squad_group`. В них `net_spawn`/`net_destroy`/`net_import`/`net_export`/`save_state`/`load_state`/`update`.

**ALife-симуляция (19 файлов, 37 970 строк).** `sim_smart.script` (3 093), `sim_squad.script` (1 381), `sim_squad_scripted.script` (1 887), `sim_board.script` (`SIMBOARD`), `sim_brain`, `sim_combat_manager`, `sim_factions`, `sim_garrison_pack`, `sim_offline_control`, `sim_offline_to_online`, `sim_smart_capture`, `sim_tables`, `sim_tables_faction_names` (данные, 20 003 строки), `sim_zombify`, `sim_script_to_text`, `smart_terrain.script` (1 866; `se_smart_terrain`), `smart_names`, `gulag_general.script` (1 611), `surge_manager.script` (1 912).

**Схемы объектов уровня (52 файла).** `sr_*` (`sr_camp`, `sr_timer`, `sr_light`, `sr_particle`, `sr_teleport`, `sr_cutscene`, `sr_postprocess`, `sr_psy_antenna`, `sr_deimos`, `sr_monster`, `sr_silence`, `sr_idle`, `sr_crow_spawner`, `sr_no_weapon`), `mob_*` (`mob_walker`, `mob_camp`, `mob_trader`, `mob_home`, `mob_jump`, `mob_remark`, `mob_sound`, `mob_trade`, `mob_death`, `mob_combat`, `mob_state_mgr`), `ph_*` (физика: `ph_car`, `ph_door`, `ph_minigun`, `ph_button`, `ph_code`, `ph_hit`, `ph_on_hit`, `ph_idle`, `ph_oscillate`, `ph_sound`, `ph_death`, `ph_appforce`), `heli_*` (7 файлов), `zone_*` + `news_manager`, `dynamic_news_manager/helper`, `zone_news_main`, `zone_surge_news`, `psi_storm_manager`.

**Диалоги (19 файлов).** `dialogs.script` (1 528) — каркас и хелперы, `dialogs_zaton` (1 408), `dialogs_jupiter` (1 158), `dialogs_pripyat`, `dialogs_bar`, `dialogs_escape`, `dialogs_marsh`, `dialogs_yantar`(+`_transmutation*`), `dialogs_darkvalley`, `dialogs_warlab`, `dialogs_actor_hunter`, `dialogs_axr_companion`, `dialogs_buy_squads`, `dialogs_common_logic`, `dialogs_explorer`, `dialogs_spawn_trader_on_smart`, `dialog_manager.script` (947).

**Задания (13 файлов).** `task_manager.script` (317) + `task_functor` (682) + `task_status_functor` (476) + `task_objects` (479) + `info_portions` (90), `gm_*` (`gm_orders`, `gm_armament`, `gm_reward`, `gm_actor_hunter`, `gm_faction_leaders*`, `gm_find_tardets_for_smarts`).

**Предметы/торговля/апгрейды (15 файлов).** `trade_manager` (539), `inventory_upgrades` (636), `itms_manager` (711), `outfit_marauder` (737), `mask_hud` (537), `slot_hud`, `quickdraw`, `artefact_degradation`, `plastin_degradation`, `ammo_aggregation`, `lootmoney`, `money`, `spawn_nimble_items`, `yantar_transmutation_recipes`, `npc_storage_bridge`.

**UI движка (54 файла).** `ui_mm_opt_main` (2 964) и 16 подокон `ui_mm_opt_*`, `ui_main_menu`, `ui_mm_faction_select*`, `ui_mm_faction_editor`, `ui_mm_appearance`, `ui_pda_*_tab`, `pda` (588), `ui_itm_backpack`, `ui_itm_repair`, `ui_load_dialog`, `ui_save_dialog`, `ui_sleep_dialog`, `ui_gw_spawner*`, `ui_debug_main`, `ui_hitmark`, `ui_enemy_health`, `ui_smart_*`, `ui_scenes`, `ui_sr_teleport`, `ui_wpn_params`, `ui_numpad`, `ui_dyn_msg_box`, `ui_freeplay_dialog`, `ui_addon_*`.

**GW-системы (104 файла `gw_*` + 14 `gw_ui/*` + 21 `gw_faction_editor/*`).** Крупные: `gw_tasks` (5 741; реестр квестов аддонов + рантайм, 156 функций), `gw_game_modes` (2 217; 53 функции), `gw_level_layout` (2 018), `gw_spawner` (1 941), `gw_achievements_sources` (1 349), `gw_mode_panel` (1 282), `gw_options` (1 068), `gw_achievements_main` (810), `gw_achievements_store` (649), `gw_notify` (757), `gw_hooks` (616), `gw_survival_*` (11 файлов), `gw_lastline*`, `gw_last_stand*`, `gw_meat_*` (6 файлов), `gw_bodycam*`, `gw_map_*`, `gw_checkers*`, `gw_ui_api` (109; публичный вход `addons.ui`).

### 2.3. Как в GW устроены загрузка, классы, реестры, колбэки и сохранение

**(а) Загрузка скриптов (движковая, xray-16).** `CScriptEngine::process_file_if_exists` (`xray-16/src/xrScriptEngine/script_engine.cpp:1207–1231`) берёт `$game_scripts$/<name>.script`, грузит в namespace `<name>` (глобальная таблица) при первом обращении (лениво, с кэшем `no_file_exists`) и при наличии вызывает `<name>_initialize` (`load_file`, 1187–1205). `require("scripts.gw_ui.kit")` → `gamedata/scripts/gw_ui/kit.script` через подменённый `package.loaders` (1084–1116; поддерживаются `$game_data$` и `$game_scripts$`, `.script` и `.lua`). Это даёт GW плоское пространство имён из 535 файлов и подпапки по `require`. В GW `require` — 165 вызовов в 97 файлах, из них `scripts.gw_ui.native` 50, `scripts.gw_ui.kit` 34, `scripts.gw_ui.themes` 13, `scripts.gw_ui.screen` 8, `lfs` 3, `scripts.gw_faction_editor.*` 6; `dofile` — 0.

**(б) Динамические классы.** `class_registrator.script`: 82 регистрации (`cs_register` 80, `c_register` 1, `s_register` 1) через `object_factory:register(client_class, server_class, clsid, script_clsid)`; каждая дополнительно пишется в `gw_registry.note_base_class(clsid, script_clsid)`, чтобы аддон не мог занять чужой `clsid`. Клиентские классы — движковые (`CAI_Stalker`, `CWeaponAK74`, `CMosquitoBald`, …), серверные — `se_*.script`. Фабрика движка по `clsid` создаёт объект и вызывает `se_*`-методы. У `c_register` есть обход `editor() == false` (в редакторе клиентские классы не регистрируются).

**(в) Реестры точек расширения (GW уже строит реестры).** `gw_registry.script` (2 731 строки, 12 функций `register_*`): `register_pda_tab`, `register_menu_button`, `register_menu_track`, `register_faction_editor_tab`, `register_appearance_panel`, `register_condition`, `register_effect`, `register_task_functor`, `register_task_status_functor`, `register_scheme`, `register_keybind`, `register_class` + журнал `get_registrations(kind)`. Фасад для аддонов — `addons.script` (1 789 строк): `hook`/`hook_before`/`hook_after`/`unhook`/`unhook_owner`/`list_hooks`, `register_*`, `lua_entries()`, `loading_addon()`, `is_loaded/is_failed`, `pda_open_tab`, `encyclopedia_*`, `map_spot_hint_provider`, `register_game_mode`/`game_modes`. Плюс `gw_hooks.script` (616; цепочки хуков на функции Lua-модулей), `gw_slots.script` (321; слоты с одним активным провайдером), `gw_options.script` (1 068; реестр опций), `gw_tasks.script` (реестр квестов), `gw_hud_widgets.script`, `gw_item_menu.script`, `gw_companion_menu.script`.

**(г) Апдейты и колбэки.** Регистрация — `RegisterScriptCallback(name, fn, throttle_ms)` (`_g.script:387`) → `axr_main.callback_set` (478) с необязательным троттлингом по `time_global`; рассылка — `SendScriptCallback(name, ...)` (407), с профилированием `actor_on_update_*`/`npc_on_update`. Всего 410 регистраций, **97 уникальных имён**, 39 `UnregisterScriptCallback`; 94 `SendScriptCallback` (86 уникальных имён). Частые имена: `save_state` (40), `load_state` (40), `actor_on_net_destroy` (20), `actor_on_first_update` (20), `on_game_load` (19), `actor_on_update_fast/slow` (15/15), `on_save_objects_skipped` (14), `npc_on_death_callback` (13), `actor_on_update` (10), `actor_on_item_use` (9), `squad_on_npc_death` (8), `npc_on_hit_callback` (7), `actor_on_before_death` (7), `monster_on_death_callback` (7), `actor_on_before_hit` (6), `on_level_changing` (6), `on_key_press` (6), `opt_menu_on_accepted` (6), `actor_on_item_take` (5), `squad_on_update` (5), `npc_on_net_spawn` (5). Имена «движковых» событий объявлены в `axr_main.script:366–380` и мостятся на шину (`event_bus.subscribe`, `_gw_internal.event_bus_set_lua_adapter`); на стороне xray-16 шина описана в `xray-16/src/gw_plugins/events_meta.json` — **206 событий**. Апдейт-цикл: `actor_binder:update(delta)` (`bind_stalker.script:178`) и `update()` у `se_*`/`bind_*` (412 определений в 161 файле).

**(д) Сохранение.** Два пути, переключаются флагом `USE_MARSHAL`:
- *маршал-путь*: `actor_binder:save_state(m_data)` (427) / `load_state(m_data)` (469) — таблицы Lua через `marshal` (`alife_storage_manager.get_state()`, `get_game_object_state` 527, `get_se_obj_state` 546; `alife_storage_manager.script` — 496 строк, хуки `CALifeStorageManager_before_save` 313 / `_save` 384 / `_load` 389 / `_after_load` 476 / `_on_objects_skipped` 444; чистка несериализуемого — `saveable` 104, `unsaveable` 167, `drop_unsaveable` 229);
- *ручной бинарный путь*: `actor_binder:save(package)` (339) / `load(reader)` (382) — `set_save_marker(package,"save",…)` (148 использований в 35 файлах), `package:w_*` / `reader:r_*`, обёртки `alun_utils.w_stpk`/`utils.r_CTime`. Туда же пишут: `xr_logic.pstor_save_all` (1252) — pstor всех online-объектов через `alun_utils.w_stpk` (строки 1276–1281), `level_weathers`, `sr_psy_antenna`, `xr_sound.actor_save`, `task_manager`, `inventory_upgrades.save_state`, `surge_manager`, `psi_storm_manager`, `SIMBOARD.simulation_started`.
- *pstor* — per-object хранилище Lua-данных: `utils.save_var` (`utils.script:969`) кладёт в `db.storage[id].pstor[varname]` с проверкой `pstor_is_registered_type`; читается `load_var` (1000). 54 упоминания `pstor` в 9 файлах, `save_state`/`load_state` — 197 в 50 файлах.

**(е) Что ещё важно для переноса.** `xr_conditions` (274 функции) и `xr_effects` (342) — это **таблицы по имени**, к которым обращаются condlist-строки логики (`{=cond}`, `%=effect%`); `modules.script` — 64 `LoadScheme(module, scheme, stype)` (типы `stype_stalker/mobile/item/heli/restrictor/trader`), то есть в GW уже есть реестр схем с типами объектов.
---

## 3. Зависимости от X-Ray API

### 3.1. Частотный анализ: top-50 движковых/глобальных обращений

Считались вызовы и обращения к «глобальному корню» (идентификатор не после `.`/`:`) по 569 GW-файлам `.script`; комментарии и строки вырезаны. `hits` — число вхождений, `files` — в скольких файлах. Статус — см. §3.3.

| # | API | hits | files | Статус в GWE |
|---|---|---|---|---|
| 1 | `db.*` (в т.ч. `db.actor` 2328/240, `db.storage` 1064/140) | 3810 | 290 | НЕТ |
| 2 | `utils.*` | 2124 | 272 | это скриптовый слой GW (не движок) |
| 3 | `se_obj` / `get_se_obj` | 1241 | 69 | ЧАСТИЧНО |
| 4 | `actor` (глобал) | 1147 | 66 | ЧАСТИЧНО |
| 5 | `level.*` | 1025 | 160 | НЕТ |
| 6 | `vector()` / `vector2()` | 954 | 211 | ЧАСТИЧНО |
| 7 | `xr_logic.*` | 754 | 125 | ЧАСТИЧНО |
| 8 | `time_global` / `time_global_async` | 562 | 158 | ЧАСТИЧНО |
| 9 | `alife_object` / `alife_create` / `alife_release` | 511 | 109 | ЧАСТИЧНО |
| 10 | `has_alife_info` / `give_info` / `disable_info` / `enable_info` | 502 | 38 | ЕСТЬ (`gwe.dialogs.has_info/set_info`) |
| 11 | `alife()` | 410 | 126 | ЧАСТИЧНО |
| 12 | `RegisterScriptCallback` | 406 | 125 | ЧАСТИЧНО |
| 13 | `game.*` (`translate_string` 158, `get_game_time` 139) | 356 | 100 | ЧАСТИЧНО |
| 14 | `world_property` | 322 | 37 | НЕТ |
| 15 | `CSightParams` | 290 | 6 | НЕТ |
| 16 | `state_mgr.*` | 279 | 42 | GW-скрипт |
| 17 | `system_ini()` | 244 | 77 | НЕТ |
| 18 | `give_game_news` / `news_manager` / `send_tip` | 235 | 41 | НЕТ |
| 19 | `string.format` | 217 | 70 | ЕСТЬ (stdlib) |
| 20 | `sound_object` | 205 | 38 | НЕТ |
| 21 | `save_state` / `load_state` | 197 | 50 | ЧАСТИЧНО |
| 22 | `Fvector` / `Fmatrix` / `Frect` / `fcolor` | 168 | 60 | ЧАСТИЧНО (только `Vector`) |
| 23 | `device()` | 163 | 69 | НЕТ |
| 24 | `require` | 162 | 97 | НЕТ (в песочнице нет `package`) |
| 25 | `set_save_marker` | 148 | 35 | ЧАСТИЧНО |
| 26 | `get_console()` | 143 | 57 | ЧАСТИЧНО (`gwe.cvars`) |
| 27 | `ini_file` | 130 | 75 | НЕТ |
| 28 | `get_story_object` / `get_story_object_id` | 118 | 24 | НЕТ |
| 29 | `game_graph()` | 113 | 52 | НЕТ |
| 30 | `patrol()` | 106 | 39 | НЕТ |
| 31 | `SendScriptCallback` | 106 | 51 | ЧАСТИЧНО |
| 32 | `xr_effects.*` | 97 | 19 | GW-скрипт |
| 33 | `xr_conditions.*` | 95 | 28 | GW-скрипт |
| 34 | `getFS()` | 94 | 44 | НЕТ |
| 35 | `xr_actions_id` | 85 | 32 | GW-скрипт |
| 36 | `get_hud()` | 84 | 40 | НЕТ |
| 37 | `properties_helper` | 77 | 2 | НЕТ |
| 38 | `CScriptXmlInit` | 67 | 59 | НЕТ (`gwe.ui` декларативный) |
| 39 | `actor_binder` | 62 | 9 | GW-скрипт |
| 40 | `relation_registry` | 59 | 11 | НЕТ (план 46 §3.12) |
| 41 | `pstor` | 54 | 9 | НЕТ |
| 42 | `io.*` (`io.open`/`lines`/`write`) | 35 | 19 | НЕТ (песочница) |
| 43 | `os.*` | 30 | 14 | НЕТ |
| 44 | `marshal` | 12 | 5 | НЕТ (есть `gwe.save` `w:table`/`r:table`) |
| 45 | `bit.*` | 9 | 5 | ЕСТЬ (StdLib `BIT`) |
| 46 | `loadfile` / `loadstring` | 6 | 4 | НЕТ |
| 47 | `cjson` | 0 | 0 | не используется (в GWE тоже нет) |
| 48 | `dofile` | 0 | 0 | — |
| 49 | `get_object_by_name` | **0** | 0 | НЕТ, но и не нужен |
| 50 | `get_object_by_id` | 0 | 0 | НЕТ (в GW заменён на `alife():object(id)`) |

Прочее по частоте: `self:` — 3 396 в 168 файлах (методы `se_*`/`bind_*`), `math.*` 1 856/256, `string.*` 886/179, `table.*` 320/109, `net_*` (пакеты X-Ray) — 249 в **одном** файле, `add_dialog` 145 в 6 файлах, `math_random` 177, `vector`-методы 836/146, `get_object_by_name` — ноль.

**Что именно зовут у частых таблиц (top):**

- `level.<method>`: `object_by_id` 146, `name` 78, `get_time_hours` 55, `present` 54, `map_has_object_spot` 51, `map_remove_object_spot` 42, `vertex_id` 38, `add_cam_effector` 30, `add_pp_effector` 29, `vertex_in_direction` 25, `vertex_position` 24, `map_add_object_spot` 23, `get_time_factor` 22, `remove_pp_effector` 17, `remove_cam_effector` 16, `set_pp_effector_factor` 15, `high_cover_in_direction` 14, `get_time_minutes` 13, `ray_pick` 12, `get_target_dist` 11, `map_add_object_spot_ser` 10, `show_weapon` 10, `get_target_obj` 9, `get_bounding_volume` 9, `map_set_spot_hint_provider` 9.
- `db.<field>`: `actor` 2 328, `storage` 1 064, `offline_objects` 74, `used_level_vertex_ids` 63, `OnlineStalkers` 46, `zone_by_name` 23, `actor_binder` 22, `spawned_vertex_by_id` 20, `sound` 19, `anomaly_by_name` 14, `del_obj` 14, `campfire_table_by_smart_names` 11, `add_obj` 11, `signal_light` 10, `camp_storage` 10.
- `game.<field>`: `translate_string` 158, `get_game_time` 139, `time` 19, `side` 10, `CTime` 9, `board` 5, `start_tutorial` 4.
- `utils.<func>`: `debug` 317, `warn` 269, `load_var` 146, `save_var` 86, `error` 74, `show_menu_dialog` 56, `level_vertex_position` 55, `send_to_nearest_accessible_vertex` 50, `level_patrol_path_exists` 42, `smart_title` 40, `protect_addon_fn` 40, `se_obj_save_var` 39, `actor_base_faction` 37, `table_drop_keys` 26, `clamp` 26, `vector_copy_by_val` 25, `se_obj_load_var` 22.
- `actor:<method>`: `object` 179, `id` 139, `give_info_portion` 132, `position` 115, `money` 80, `item_in_slot` 70, `alive` 54, `game_vertex_id` 44, `level_vertex_id` 37, `has_info` 32, `iterate_inventory` 32, `give_money` 27, `is_talking` 22, `disable_info_portion` 20, `set_actor_position` 17, `active_slot` 17, `active_item` 16, `transfer_item` 16, `activate_slot` 15, `hit` 10.

### 3.2. По категориям (hits движковых обращений)

| Категория | `db.` | `level.` | `alife(` | `RegisterScriptCallback` | `utils.` | `se_obj` | `xr_logic.` | `actor` | `vector(` | `time_global` | `get_console` | `system_ini` |
|---|---|---|---|---|---|---|---|---|---|---|---|---|
| `xr_*`/`axr_*` | 1165 | 182 | 75 | 47 | 369 | 297 | 292 | 614 | 168 | 152 | 12 | 37 |
| ядро/прочее | 1056 | 257 | 120 | 122 | 509 | 265 | 80 | 58 | 66 | 103 | 28 | 68 |
| `gw_*` системы | 246 | 301 | 97 | 154 | 520 | 125 | 18 | 142 | 188 | 94 | 35 | 70 |
| `ui_*` | 124 | 73 | 27 | 27 | 187 | 221 | 6 | 10 | 193 | 16 | 59 | 36 |
| `sim_*` | 202 | 107 | 45 | 36 | 279 | 199 | 37 | 14 | 15 | 25 | 3 | 10 |
| схемы `sr_/mob_/ph_/heli_/zone_` | 286 | 49 | 8 | 5 | 85 | 91 | 221 | 34 | 52 | 64 | 0 | 2 |
| `dialogs_*` | 465 | 19 | 16 | 11 | 42 | 3 | 2 | 236 | 3 | 1 | 0 | 8 |
| `bind_*` | 196 | 21 | 16 | 3 | 33 | 37 | 96 | 0 | 10 | 25 | 6 | 5 |
| covers/state | 28 | 3 | 4 | 0 | 30 | 0 | 0 | 36 | 226 | 13 | 0 | 1 |
| `se_*` | 41 | 12 | 3 | 1 | 0 | 0 | 2 | 3 | 11 | 0 | 0 | 1 |
| `gw_faction_editor` | 0 | 0 | 0 | 0 | 47 | 0 | 0 | 0 | 11 | 0 | 0 | 6 |
| `addons.script` | 1 | 1 | 0 | 0 | 18 | 3 | 0 | 0 | 0 | 0 | 0 | 0 |
| `gw_ui` kit | 0 | 0 | 0 | 0 | 5 | 0 | 0 | 0 | 11 | 0 | 0 | 0 |

Читается так: `xr_*`/ядро/`sim_*` — самые «движковые»; `gw_ui` kit, `gw_faction_editor` и `addons.script` — почти чистый Lua (их можно портировать первыми и без движковых экспортов, если есть UI-слой).

### 3.3. Сопоставление с текущим Lua API GWE

Проверено по `gwe/docs/lua_api.md` (таблица состава API, строки 15–32; раздел «Чего в Lua API ещё нет», строка 1457), `gwe/crates/gwe-lua-api/src/**` и `gwe/crates/gwe-script-lua/src/init.rs:34–39`.

| GW API | Нужно (hits/files) | GWE | Чем закрывать |
|---|---|---|---|
| `db.actor`, `db.storage` | 3810 / 290 | **НЕТ** | shim: `db.actor` → `gwe.actor` + прокси; `db.storage[id]` — Lua-таблица shim'а + `gwe.save` секция |
| `utils.*` | 2124 / 272 | н/п | это скрипт GW; портируется как Lua-модуль (зависит от `db`, `printf`, `system_ini`) |
| `se_obj` / `get_se_obj` | 1241 / 69 | **ЧАСТИЧНО** (`gwe.classes` прототипы `cse_*`/`se_*`, диспетчер, фабрика) | shim `se_obj(id)` → `gwe.classes` + объект из мира |
| `actor` (глобал) | 1147 / 66 | **ЧАСТИЧНО** (`gwe.actor.state()`, `gwe.inventory.*`, `gwe.actor.equip/unequip/equipment_stats/apply_upgrade`) | shim-объект актора (методы `id/position/money/give_info_portion/item_in_slot/iterate_inventory/…`) |
| `level.*` (≈40 методов) | 1025 / 160 | **НЕТ** (нет `gwe.world.*`; есть только `gwe.entity`/`gwe.entity_pos`) | экспорты движка: `gwe.level.name()`, `get_time_*`, `object_by_id`, `vertex_*`, `map_*_spot`, `add/remove_cam_effector`, `add_pp_effector`, `ray_pick` |
| `vector()`/`vector2()` | 954 / 211 | **ЧАСТИЧНО** (`Vector`/`gwe.vector`; `vector2` не подтверждён) | shim `vector` → `Vector`; добавить `vector2`/`Fvector` при необходимости |
| `xr_logic.*` | 754 / 125 | **ЧАСТИЧНО** (`gwe.logic.*`, `gwe.ai.*`: 8 семейств схем, 7 встроенных селекторов, правила секций из LTX) | переписать на `gwe.logic`/`gwe.ai`; схемы GW, которых нет (remark, cover, smartcover, abuse, gather_items, help_wounded, corpse_detection, gulag, facer, kill_wounded, rx_ff, npc_vs_box/heli), — через `gwe.ai.register_selector`/`bind_selector` и новые семейства в движке |
| `time_global` | 562 / 158 | **ЧАСТИЧНО** (`gwe.time()` — секунды с открытия VM, `gwe.tick()`) | shim `time_global()` = `gwe.time()*1000` (или экспорт абсолютного ms) |
| `alife()`, `alife_object/create/release` | 921 / 126 | **ЧАСТИЧНО** (`gwe.alife.squads()`, `gwe.alife.terrain_count()`, `gwe.classes` фабрика, офлайн-джобы) | экспорты: `gwe.alife.object(id)`, `objects()`, `spawn(section, pos, lvid, gvid)`, `release(id)` |
| `has_alife_info`/`give_info`/`disable_info` | 502 / 38 | **ЕСТЬ** (`gwe.dialogs.has_info` / `set_info`) | shim-обёртки 1:1 |
| `RegisterScriptCallback`/`SendScriptCallback` | 512 / 125 (97 имён) | **ЧАСТИЧНО** (`gwe.on` события адаптера: `sim_tick`, `goal_reached`, `entity_moved`, `damage`, `timer`; `gwe.events.on`: `hit`, `actor_damaged`, `death`, `hear`, `squad_alert`, `scheme_switched`, `item_picked`, `player_damaged`, `money_changed`) | shim-реестр колбэков + экспорт «типизированных хуков» (план 46 §3.18); нужно ≥ 30 имён из 97, см. §4.2 |
| `game.translate_string` | 158 | **ЧАСТИЧНО** (`gwe.loc(id[,fallback])`) | shim 1:1 |
| `game.get_game_time` / `game.time` | 158 | **НЕТ** | экспорт игрового времени (`gwe.time.game()` / `gwe.time.now()`) |
| `world_property`, `properties_helper`, `CSightParams` | 689 / ~45 | **НЕТ** | переписать на Lua-таблицы/`gwe.actor`/`gwe.ai` (это оценки важности в GOAP/восприятии) |
| `system_ini()`, `ini_file` | 374 / ~110 | **НЕТ** (конфиги читает Rust `gwe-configs`, из Lua не читаются) | экспорт чтения LTX из Lua (`gwe.configs.*` — помечено «нет») или предзагрузка в Lua-таблицы |
| `give_game_news`, `news_manager`, `send_tip` | 235 / 41 | **НЕТ** | аддон/модуль на `gwe.ui` + `gwe.save` |
| `sound_object` | 205 / 38 | **НЕТ** (звук — Rust `gwe-audio`/`gwe-sound`) | экспорт `gwe.audio.*` (план 46 §3.16) |
| `Fvector/Fmatrix/Frect/fcolor` | 168 / 60 | **ЧАСТИЧНО** (`Vector`; цвет `{r,g,b}` в UI-пропсах) | shim-конструкторы |
| `device()` | 163 / 69 | **НЕТ** | не нужно: заменить на `gwe.input.*` (действия/привязки) |
| `require` | 162 / 97 | **НЕТ** (Standard-sandbox без `package`) | загрузчик модулей в движке (см. §4.2) либо `Trusted`-песочница для совместимого слоя |
| `set_save_marker`, `pstor`, `save_state/load_state` | 399 / ~60 | **ЧАСТИЧНО** (`gwe.save.on_save/on_load`, `w`/`r`, `w:table`/`r:table`; хуки движком ещё не зовутся — `lua_api.md:1457`) | довести 44E + секции сейва (план 45 §8) |
| `get_console()` | 143 / 57 | **ЧАСТИЧНО** (`gwe.cvars.get/set`; произвольные команды — нет) | shim для `execute("g_...")` → `gwe.cvars.set`; остальное — по месту |
| `get_story_object(_id)` | 118 / 24 | **НЕТ** (план 46 §3.13: стори-ид не реализованы) | экспорт стори-ид в `gwe.alife` |
| `game_graph()` | 113 / 52 | **НЕТ** | экспорт графа переходов (нужен для `sim_*`, `gulag`, `move_mgr`) |
| `patrol()` | 106 / 39 | **ЧАСТИЧНО** (пути/`path_walk` читаются `gwe-configs`, агенты идут по цели) | экспорт патрульных путей в Lua |
| `getFS()`, `io.*`, `os.*`, `loadfile` | 165 / ~65 | **НЕТ** (песочница; VFS только у Rust) | экспорт чтения/записи файлов из Lua (нужен для `lfs`, конфигов аддонов, логов) |
| `get_hud()`, `CScriptXmlInit` | 151 / ~65 | **НЕТ** (`gwe.ui` — декларативные экраны; HUD рисует Rust) | переписать UI на `gwe.ui` (в GW уже есть свой кит `gw_ui`, его и переносить) |
| `relation_registry` | 59 / 11 | **НЕТ** (план 46 §3.12) | `RelationRegistry` в движке + `gwe.relations.*` |
| `marshal` | 12 / 5 | **НЕТ** | `gwe.save` `w:table`/`r:table` |
| `bit.*` | 9 / 5 | **ЕСТЬ** (StdLib `BIT`) | — |
| `net_*` пакеты X-Ray | 249 / 1 | **НЕТ** (у GWE свой `gwe.net`: роль, пиры, RPC, именованные события) | не тащить; тот один файл переписать |

### 3.4. Что критично и чего не хватает (с примерами вызовов)

1. **Загрузчик скриптов и `require`.** GW: 569 файлов в плоском namespace + `require("scripts.gw_ui.kit")` (50+34+13+8 обращений к `scripts.gw_ui.*`). GWE: только `load_module_vfs("mod", "scripts/mod/main.lua")`, `package` в песочнице вырезан. **Нужно:** либо X-Ray-совместимый загрузчик в `gwe-script-lua` (метатаблица на `_G`, ленивая загрузка `gamedata/scripts/<name>.script`/`.lua` по первому обращению + `require`-лоадер через VFS), либо предзагрузка манифеста модулей и `gwe.require(name)`.
2. **`level.*`** — 160 файлов, 40 методов. Без него не работают зоны, спавн, карта, эффекторы, время суток: `level.object_by_id(id)` (146), `level.vertex_id(pos)` (38), `level.map_add_object_spot(id, type, hint)` (23), `level.get_time_hours()` (55), `level.add_cam_effector(...)` (30).
3. **`db`** — 290 файлов. `db.actor:give_info_portion(id)` (132), `db.actor:money()` (80), `db.actor:item_in_slot(n)` (70), `db.storage[id].pstor`. Это «шина состояния», на которую завязано почти всё; shim обязателен и должен быть тонким (без копирования состояния — только прокси на `gwe.actor`/`gwe.inventory`/`gwe.dialogs`).
4. **ALife-объекты по id** — `alife():object(id)` (410), `alife_object(id)` (511): `gwe.alife` сейчас даёт только сводку (`squads()`, `terrain_count()`). Нужны `object(id)`, `objects()`, `spawn`, `release`, `story_object`.
5. **Колбэки** — 97 имён, из них GWE покрывает ~10. Приоритетные для P0-пути: `actor_on_first_update`, `actor_on_update*`, `on_game_load`, `save_state`, `load_state`, `actor_on_item_use/take/drop`, `actor_on_before_hit`/`actor_on_hit_callback`, `npc_on_hit_callback`, `npc_on_death_callback`, `actor_on_weapon_reload/jammed/zoom_*`, `on_key_press/release/hold`, `opt_menu_on_accepted`, `on_level_changing`.
6. **Игровое время и таймеры** — `game.get_game_time()` (139), `level.get_time_hours/minutes`, `time_global` (562): в GWE есть только `gwe.time()` (секунды с открытия VM) и один таймер через `gwe.command("set_timer", …)`.
7. **Чтение LTX из Lua** — `system_ini()` (244) + `ini_file` (130): GW читает логику, торговлю, профили NPC из конфигов напрямую. В GWE конфиги разбирает Rust (`gwe-configs`), наружу их не отдают.
---

## 4. Стратегия переноса: как сохранить ± ту же логику

### 4.1. Четыре уровня

**(1) Оставить как есть — данные, шаблоны, почти чистый Lua.**
- 21 файл без единой функции (24 710 строк, 736 КБ): `sim_tables_faction_names` (20 003), `state_mgr_animation_list`, `state_lib`, `sim_script_to_text`, `ssfx_weapons_dof_settings`, `gw_keybinding_data`, `cam_effector_sets`, `xr_actions_id`, `xr_evaluators_id`, `xrs_dynamic_music_themes`, `gw_options_engine_rows`, `state_mgr_animstate_list`, `ssfx_*_settings`, `gw_menu_music_tracks`. Переносятся без правок логики (только переименование `.script` → `.lua` или загрузчик, понимающий `.script`).
- `gw_ui/*` (14 файлов, 5 952 строки): 0 обращений к `db`/`level`/`alife`, 5 `utils.`, 11 `vector`; зависимость — только `require` и `scripts.gw_ui.native` (обёртка движковых окон). Кит переносится как есть при наличии слоя окон (`gwe.ui`/новый native-слой).
- `gw_faction_editor/*` (21 файл, 8 624 строки): 0 `db`/`level`/`alife`, 47 `utils.`, 6 `system_ini`, 11 `vector` — самый «чистый» крупный блок, кандидат на ранний перенос.
- Реестры и хуки: `addons.script`, `gw_registry.script`, `gw_hooks.script`, `gw_slots.script`, `gw_options.script`, `gw_ui_api.script`, `gw_achievements_store.script` — почти чистый Lua; переносятся в модель плана 45 (манифест + реестры + хуки) с сохранением имён API аддонов.

**(2) Обернуть тонким X-Ray-совместимым shim-слоем.** Это ~30 имён; всё остальное — Lua GW без изменений. Shim — Lua-модуль (не Rust), кроме двух мест (загрузчик и, возможно, `io`/конфиги).

| Shim (Lua) | На чём в GWE |
|---|---|
| `printf`, `strformat`, `GetString`, `utils.debug/warn/error` | `gwe.log` + Lua-форматирование (портируется из `_g.script`/`utils.script`) |
| `time_global()`, `time_global_async()` | `gwe.time()*1000`; при необходимости — новый экспорт абсолютного ms |
| `vector`, `Fvector`, `Fmatrix`, `Frect`, `fcolor` | `Vector`/`gwe.vector`; остальное — Lua-таблицы |
| `alife()`, `alife_object(id)`, `alife_create`, `alife_release`, `get_story_object(_id)`, `game_graph()`, `patrol()` | новые экспорты `gwe.alife.*` (нужны движковые: объекты по id, спавн, стори-ид, граф, пути) |
| `db.actor`, `db.storage`, `db.actor_binder` | прокси на `gwe.actor.*` / `gwe.inventory.*` / `gwe.dialogs.has_info`; `db.storage[id]` — таблица shim'а + секция `gwe.save` |
| `level.*` (40 методов) | новые экспорты движка (`gwe.level.*`): `name`, `object_by_id`, `get_time_*`, `vertex_*`, `map_*_spot`, `add/remove_cam_effector`, `add/remove_pp_effector`, `ray_pick`, `present`, `get_target_*`, `show_weapon` |
| `RegisterScriptCallback` / `SendScriptCallback` / `UnregisterScriptCallback` | shim-реестр поверх `gwe.on` + `gwe.events.on`; «типизированные хуки» в движке (план 46 §3.18) |
| `has_alife_info` / `give_info` / `disable_info` / `enable_info` | `gwe.dialogs.has_info` / `set_info` (1:1) |
| `game.translate_string`, `game.time` | `gwe.loc`; игровое время — новый экспорт |
| `get_console():execute(...)` | `gwe.cvars.set/get` для `g_*`-переменных; произвольные команды — по месту |
| `set_save_marker`, `pstor` (`utils.save_var/load_var`), `save_state/load_state` | `gwe.save.on_save/on_load`, `w`/`r`, `w:table`/`r:table`; довести 44E, чтобы движок звал хуки |
| `bit.*`, `string.*`, `table.*`, `math.*` | stdlib (есть); `bit` — `StdLib::BIT` |
| `se_obj(id)`, `get_se_obj(id)` | `gwe.classes` (прототипы `se_*`/`cse_*`, диспетчер) |
| `require("scripts.…")` | загрузчик модулей в движке (VFS) либо `Trusted`-песочница для совместимого слоя |

Чего **нельзя** сделать shim'ом на Lua и что требует экспортов движка: `level.*`, ALife-объекты и спавн, стори-ид, граф, патрули, игровое время, чтение LTX, файловый ввод-вывод (`io`/`getFS`/`lfs`), звук, восприятие/GOAP (`CSightParams`, `world_property`, `properties_helper`), `relation_registry`, HUD-объекты (`get_hud`), загрузчик `.script`.

**(3) Переписать в идиоматичный GWE-модуль/аддон (план 45).** Всё, что завязано на движковые подсистемы и на «событийный» цикл:
- ALife-симуляция (`sim_*`, `smart_terrain`, `gulag_general`, `surge_manager`) → `gwe.alife` + `gwe-jobs` (план 46 §3.13);
- логика NPC (`xr_logic`, `xr_conditions` 274, `xr_effects` 342, схемы `sr_/mob_/ph_/heli_/zone_`) → `gwe.logic`/`gwe.ai` (8 семейств схем + `register_selector`/`bind_selector`);
- `bind_*`/`se_*` → прототипы `gwe.classes` + именованные события;
- UI движка (`ui_*`, 54 файла, 25 763 строки) → `gwe.ui` (декларативные экраны);
- HUD (`mask_hud`, `slot_hud`, `ui_hitmark`, `ui_enemy_health`, `gw_hud_widgets`, `gw_bodycam*`) → `gwe.ui` HUD-виджеты + Rust-HUD;
- торговля/инвентарь/апгрейды → `gwe.trade` / `gwe.items` / `gwe.actor` (план 46 §3.2, §3.8);
- диалоги → `gwe.dialogs` (графы уже грузятся, хуки предикатов/действий есть);
- квесты (`gw_tasks`, `task_*`, `gm_*`, `info_portions`) → новый `QuestRegistry` (в GWE отсутствует, план 46 §3.10);
- достижения/статистика → аддон на `gwe.save` + `gwe.ui`;
- радио/музыка/звук → `gwe.audio` (план 46 §3.16).

**(4) Не тащить.**
- `net_*`-пакеты X-Ray (249 обращений в одном файле) — у GWE свой `gwe.net` (роль, пиры, RPC, именованные события).
- `ui_*` на `CScriptXmlInit`/XML-вёрстке (67 обращений в 59 файлах) — если UI переезжает на `gwe.ui`, XML-окна движка не переносить.
- `state_mgr_*`/`smart_covers_*` (66 файлов, 20 606 строк) — это «движок в Lua» (GOAP/animpoint/smart covers); переносить только данные (`state_lib`, `state_mgr_animation_list`), логику — в движок (план 46 §3.14).
- X-Ray-обходы: `device()` (163/69 — заменяется на `gwe.input`), `getFS()`/`io`-костыли, `lfs`, `loadstring`, `get_console():execute` как «API».
- Легаси: `dxr_*`, `alun_utils`/`stpk_utils` (бинарные сериализаторы — заменяются `gwe.save`), `SW_patch`, `ajam`/`jam`, `rx_ff`, `ssfx_*` (правки шейдеров/рендера движка — не скриптовая зона).
- Дубли/артефакты в D: `mp_demo/mp_demo/main.lua` (побайтовый дубль).

### 4.2. Матрица по подсистемам

Сложность: `S` ≤ 1 волны, `M` 1–2 волны, `L` 2–4 волны, `XL` > 4 волн (шкала плана 46).

| Подсистема (файлов/строк) | Подход | Нужные API/экспорты GWE | Слож. | Риски | Что проверять |
|---|---|---|---|---|---|
| Данные и таблицы (21 / 24 710) | оставить | нет | S | формат таблиц, дубли id | модуль грузится; число записей совпадает с GW |
| UI-кит `gw_ui` (14 / 5 952) | оставить + адаптер `native` | слой окон: `gwe.ui` или новый native-API | M | `native` опирается на движковые окна/XML | рендер демо-экрана (`--ui-lua`), сравнение с GW-скриншотом |
| Редактор фракций (21 / 8 624) | оставить + доступ к конфигам | чтение/запись LTX из Lua (`gwe.configs.*`) | M | пишет в `faction_editor_config.ltx` | round-trip конфига, запуск окна |
| Реестры/хуки аддонов (≈12 / ~8 000) | оставить, перенести в модель плана 45 | реестры и хуки плана 45 §4–§5 | L | совместимость API аддонов GW | тесты реестров; `addons.*`-вызовы из демо |
| Диалоги (19 / 9 069) | переписать на `gwe.dialogs` | хуки предикатов/действий (есть), исполнение `<script_text>` (нет) | M | `dialogs_*.script` содержат Lua-логику фраз | прогон 841 диалога из XML; сверка доступности/ответов |
| Квесты/задания (13 / 4 815 + `gw_tasks` 5 741) | переписать | `QuestRegistry`, цели, награды, карта (план 46 §3.10) | XL | в GWE системы нет; объём 10 000+ строк | реестр квестов, цепочка целей на headless-симуляции |
| Торговля (3 / ~1 200) | переписать поверх `gwe.trade` | репутация в цене, лимиты, ремонт (план 46 §3.8) | M | цены/ассортимент считает Rust | `gwe.trade.price/buy/sell` vs GW-формулы |
| Инвентарь/апгрейды/аутфит (15 / 4 428) | переписать | `ItemInstance`, апгрейды, вес-модификаторы (план 46 §3.2) | L | нет инстансов предметов | `inventory_upgrades`-сценарий: установка/эффект апгрейда |
| Оружие/аттачи | в Lua GW логики нет (0 файлов с `player_hud`) — движковая работа | `WeaponDef`/`AttachmentTree`/`HudRig` (план 46 §3.3–3.5, 47, 48) | XL | P0-путь; скрипты не помогут | движковые тесты оружия/аттачей |
| HUD (`mask_hud`, `slot_hud`, `ui_hitmark`, `ui_enemy_health`, `gw_hud_widgets`, `gw_bodycam*`) | переписать | `gwe.ui` HUD-виджеты, `gwe.actor.state()` | M | `get_hud()`-объекты, шлем-эффекты | HUD-виджеты на событиях `item_picked`/`player_damaged` |
| UI движка (54 / 25 763) | переписать (или оставить на xray-16) | `gwe.ui` + экраны плана 45 §6 | XL | XML-вёрстка, локализация, 16 подокон опций | открытие каждого экрана, скриншот-тесты |
| ALife-симуляция (19 / 37 970) | переписать | `gwe.alife`: `object(id)`, `objects()`, `spawn`, `release`, стори-ид, jobs, граф, патрули | XL | детерминизм, online/offline-переходы | `gwe-headless` офлайн-прогон: число сквадов/террейнов, захваты |
| Логика NPC `xr_*` (60 / 36 969) | переписать на `gwe.logic`/`gwe.ai` | 8 семейств схем + новые (remark, cover, smartcover, gather_items, help_wounded, corpse_detection, gulag, facer) | XL | 274 условия + 342 эффекта — это DSL, а не код | `scheme_switched`, сравнение переходов секций |
| `bind_*` / `se_*` (35 / 6 572) | переписать | `gwe.classes` прототипы + именованные события | L | жизненный цикл объектов (`net_spawn`/`save_state`) | спавн объекта, `net_export/import`, `save_state` |
| Smart covers / animpoint / `state_mgr_*` (66 / 20 606) | данные оставить, логику — в движок | планировщик/GOAP (план 46 §3.14) | XL | это «движок в Lua» | анимационные переходы, покрытия |
| Сейвы (pstor, `set_save_marker`, `save_state/load_state`) | shim + секции `gwe.save` | довести 44E (движок зовёт хуки), секции сейва (план 45 §8) | L | `USE_MARSHAL` — два формата; несериализуемые данные | save→load→сравнение состояния, версии секций |
| Звук/радио/музыка (14 / 5 296) | переписать | `gwe.audio.*`, звуковые события (план 46 §3.16) | M | банк OGG vs `sound_object` | плейлист/радио-трек, звук события |
| Достижения/статистика (7 / 5 483) | переписать как аддон | `gwe.save` + `gwe.ui` + события | M | прогресс в профиле (свой формат `progress.ltx`) | слияние прогресса, UI раздела |
| Погода/время (`level_weathers`, `surge_manager`, `psi_storm_manager`) | переписать | `gwe.weather.*` (нет, план 38) / `gwe.cvars` | L | нет погодного API | смена погоды/выброса |
| Сеть | не тащить | `gwe.net` (свой) | S | X-Ray `net_*` несовместим | `mp_demo` как референс |
| Отладка/спавнер (`gw_spawner`, `ui_gw_spawner`, `debug_cmd_list`) | переписать | `gwe.cvars`, консоль (план 40) | M | 3 333 строки UI + 1 941 строк спавнера | команда спавна, консольная команда |
---

## 5. Дорожная карта волн

Порядок — под текущий P0-путь (оружие/аттачи/HUD), но с учётом того, что в GW-скриптах этого пути почти нет: он в конфигах и движке (план 46 §3.3–3.5, планы 47/48). Поэтому волна 0–1 — фундамент совместимости (без него нельзя переиспользовать вообще ничего), волна 2 — точечно под P0 (инвентарь/апгрейды/HUD-виджеты), волна 3 — контент (диалоги/торговля/квесты/PDA), волна 4 — ALife/окружение, волна 5 — сейвы/сеть.

| Волна | Цель | Скрипты GW | Точки расширения GWE, нужные ДО старта | Стенд / критерий приёмки | Слож. |
|---|---|---|---|---|---|
| **W0. Фундамент совместимости** | Загрузить GW-скрипты в GWE и дать им ~30 имён движкового API | `_g`, `utils`, `db`, `class_registrator`, `lua_help` (как чек-лист) | (а) загрузчик `gamedata/scripts/<name>.script`/`.lua` по первому обращению + `require` через VFS (или `Trusted`-песочница для слоя совместимости); (б) экспорты: `gwe.level.*` (минимум `name`, `object_by_id`, `get_time_hours`, `vertex_id`, `vertex_position`), `gwe.alife.object(id)`, `gwe.time` в ms, `gwe.configs.read` (LTX); (в) шим-реестр колбэков на `gwe.on`/`gwe.events.on` | headless VM: `_g.script` + `utils.script` + `db.script` загружаются без ошибок; smoke: `printf`/`strformat`, `time_global()`, `vector()`, `db.actor:id()`, `RegisterScriptCallback("x")` + `SendScriptCallback("x")` доходит до подписчика; `level.name()` возвращает имя уровня | M |
| **W1. Данные, кит, реестры** | Перенести всё, что не требует движка | 21 data-файл, `gw_ui/*` (14), `gw_faction_editor/*` (21), `addons.script`, `gw_registry`, `gw_hooks`, `gw_slots`, `gw_options`, `gw_ui_api` | адаптер `gw_ui.native` → `gwe.ui`/новый слой окон; доступ к конфигам на запись (редактор фракций) | сверка числа записей таблиц с GW; `--ui-lua`/`ui_lua_bench` рисует демо-экран кита; round-trip `faction_editor_config.ltx` | M |
| **W2. P0-путь: предметы, апгрейды, HUD** | Подключить то из скриптов, что относится к оружию/инвентарю/HUD | `itms_manager`, `inventory_upgrades`, `ammo_aggregation`, `quickdraw`, `mask_hud`, `slot_hud`, `ui_wpn_params`, `gw_hud_widgets`, `gw_item_menu`, `gw_bodycam*` | движковые: `ItemInstance`/апгрейды, `AttachmentTree`, `HudRig` (план 46 §3.2–3.5, 47, 48); события `item_picked`/`actor_damaged` (есть), `actor_on_weapon_*` (нужны) | сценарий: взять/экипировать оружие, поставить апгрейд, увидеть HUD-виджет и патроны; сравнение с GW-поведением | L |
| **W3. Контент: диалоги, торговля, квесты, PDA, достижения** | Перевести контентные подсистемы | `dialogs_*` (19), `dialog_manager`, `trade_manager`, `axr_trade_manager`, `gw_tasks` + `task_*` + `gm_*` + `info_portions`, `pda`, `ui_pda_*_tab`, `gw_achievements_*`, `dxr_*`, `gw_meat_pda` | `gwe.dialogs` (есть; нужно исполнение `<script_text>` и связь действий с миром); `QuestRegistry` (нет — план 46 §3.10); карта/PDA (`MapSpot`, контакты, энциклопедия — нет); `gwe.save` для прогресса достижений | прогон всех 841 диалога из XML (доступность/ответы/действия); квестовая цепочка на headless; прогресс достижений переживает save→load | L |
| **W4. ALife и окружение** | Офлайн-мир, схемы, зоны, погода | `sim_*` (19), `smart_terrain`, `gulag_general`, `surge_manager`, схемы `sr_/mob_/ph_/heli_/zone_`, `xr_logic` + `xr_conditions`/`xr_effects` + `modules` (64 схемы) | `gwe.alife`: объекты/спавн/стори-ид/граф/патрули; `gwe-jobs`; новые семейства схем в `gwe.logic`/`gwe.ai`; зоны/аномалии (план 46 §3.6); `gwe.weather.*` (план 38) | `gwe-headless` офлайн-прогон: число сквадов/террейнов, захваты, выброс; `scheme_switched` по секциям LTX | XL |
| **W5. Сейвы и сеть** | Полный цикл сохранения и MP | `bind_stalker` (`save`/`load`/`save_state`/`load_state`), `alife_storage_manager`, `utils.save_var/load_var`, `xr_logic.pstor_*`, `savegame_*`, `ironman_manager` | довести 44E (движок зовёт `gwe.save`-хуки), секции сейва (план 45 §8), версионирование; `gwe.net` — для MP (свой, X-Ray `net_*` не тащить) | save→load→сравнение состояния (pstor, сейв-секции), прогон 2 клиентов в MP | L |

**Что даёт каждая волна для «± той же логики»:** после W0–W1 в GWE работает *весь* Lua-слой GW, не зависящий от движковых подсистем (данные, UI-кит, редактор фракций, реестры аддонов) — это примерно 60 файлов / ~45 000 строк. После W3 закрывается контентная логика (диалоги/торговля/квесты/PDA). ALife и схемы (W4) — самая большая и самая «движковая» часть (≈120 файлов / ~75 000 строк), её переносить последним и только на готовые экспорты.

### 5.1. Минимальный проверочный стенд

**Что уже есть в GWE:**
- Rust-тесты Lua API: `crates/gwe-lua-api/tests/{lua_api,classes_lua,dialogs_lua,gameplay_lua,input_lua,logic_lua,net_lua,save_lua,trade_lua,ui_lua,cvars_lua}.rs` — VM + модули + события без окна;
- бинарники `gwe-lua-api` `lua_api_demo` и `ui_lua_bench` (бенч/демо Lua-UI);
- `gwe-app --ui-lua <module>` — загружает `gamedata/scripts/<module>/main.lua` и рисует экран (`gwe-app/src/main.rs:127`, `ui_lua_app.rs:261`);
- `gwe-headless` — офлайн-симуляция ALife/сети (там же лежит `tests/alife_reactions.rs`);
- эталон для сверки: `GlobalWar` на xray-16 + `GlobalWar/appdata/logs/openxray_ruut.log`.

**Чего не хватает для проверки GW-скриптов:**
1. загрузчика `gamedata/scripts/*.script` (плоский namespace) — без него ни один из 570 файлов не поднимется;
2. манифеста «какие GW-модули грузим в этом прогоне» (иначе `_g`/`utils`/`db` тянут за собой пол-мода);
3. smoke-харнесса: загрузить подмножество, вызвать `SendScriptCallback("on_game_start")`/`actor_on_first_update`, собрать `gwe.log` и сравнить с эталонным списком ошибок;
4. «золотых» ожиданий: снимки `db`/`pstor`/списка диалогов до и после прогона (часть уже можно снять из xray-16 лога).

**Предлагаемый минимальный стенд по волнам:**
- W0–W1: Rust-тест `gw_scripts_load.rs` — открыть `LuaApi` на корне, загрузить `_g`, `utils`, `db`, `addons`, `gw_registry`, `gw_ui/*` и 21 data-файл, проверить отсутствие ошибок и число записей; плюс smoke-скрипт на колбэки.
- W2: `--ui-lua` c HUD-демо на `gwe.events` + headless-сценарий «взять оружие → апгрейд → HUD».
- W3: headless-прогон диалогового графа (841 диалог) и квестовой цепочки; сверка с `dialogs_*.script` GW.
- W4: `gwe-headless` офлайн-мир (сквады/террейны/захваты) + сравнение агрегатов с GW-логом.
- W5: save→load round-trip по секциям + 2-клиентный MP.

---

## 6. Риски и ограничения анализа

1. **Построчно прочитано ~20 ключевых файлов** (`_g`, `utils`, `db` частично, `class_registrator`, `modules`, `xr_logic` частично, `bind_stalker` (save/load), `alife_storage_manager` частично, `gw_registry` (шапка), `addons` (список функций), `axr_main` (реестр колбэков), `gw_ui_api`, `gw_hooks`/`gw_slots`/`gw_tasks`/`gw_notify`/`gw_item_menu` (шапки)). Остальные 550 файлов — только метрики (размер/строки/кодировка/SHA-256) и частотный анализ. Поэтому:
   - не оценены по сложности конкретные файлы-гиганты `sim_smart`, `sim_squad_scripted`, `state_mgr_*`, `xr_check_covers`, `xr_effects`/`xr_conditions` (только их роль);
   - не анализировались XML-вёрстка UI, конфиги LTX, `all.spawn`, локализация — они вне области задачи, но влияют на объём W2–W4.
2. **Частотный анализ — регулярками.** Комментарии и строковые литералы вырезаны грубо (`--[[ ]]`, `--…`, `"…"`, `'…'`), поэтому: однобуквенные локальные переменные (`gs`, `wp`, `st`, `tr`, `u`, `a`, `e`) и `self`/`self:` попадают в счёт как «глобальные» корни; строковые аргументы (`RegisterScriptCallback("name", …)`) считались по отдельному проходу без вырезания строк. Погрешность — единицы процентов, на выводы не влияет.
3. **Статусы GWE (ЕСТЬ/ЧАСТИЧНО/НЕТ)** взяты из `docs/lua_api.md` (таблица состава API и раздел «Чего в Lua API ещё нет») и беглого чтения `gwe-lua-api`/`gwe-script-lua`; полного аудита всех `register_fn` не делалось. Исключение: в `docs/lua_api.md` источник `gwe.alife` указан как `crates/gwe-headless/src/lua_bridge.rs`, но такого файла в репозитории **нет** (папка `gwe-headless/src` содержит `lib.rs`, `main.rs`, `dedicated/**`) — где именно регистрируется `gwe.alife`, надо уточнить у владельца.
4. **Оценки сложности (S/M/L/XL)** — экспертные, по объёму строк и числу движковых зависимостей из §3.2, без прототипирования. Для `ui_*` (25 763 строки), `xr_*` (36 969) и `sim_*` (37 970) оценка XL может быть занижена: это не «портирование», а переписывание подсистем.
5. **P0-путь (оружие/аттачи/HUD) в GW-скриптах не описан**: 0 вхождений `player_hud`/`model_2`/`model_3`/`hud_model`; HUD-скрипты (`mask_hud`, `slot_hud`, `ui_hitmark`, `ui_enemy_health`) — это `get_hud()`-эффекты и окна на `gw_ui.native`. Значит, ожидать от переноса скриптов ускорения P0 не стоит — там нужны движковые работы плана 46 §3.3–3.5/47/48.
6. **Решения, которые нужны от владельца:**
   - (а) загрузчик: делать X-Ray-совместимый (плоский namespace `.script` + `require` через VFS) или переводить GW-модули в `gamedata/scripts/<name>/main.lua`?
   - (б) песочница: разрешать `Trusted` (с `io`/`package`) для слоя совместимости или дать Lua-экспорты файлового ввода-вывода?
   - (в) судьба `ui_*` (54 файла / 25 763 строки) — переписывать на `gwe.ui` или оставлять UI на xray-16 до поры?
   - (г) сколько из 97 имён колбэков нужно на самом деле (сейчас в GWE 7 именованных событий + 5 событий адаптера); минимальный набор для W0 — §3.4 п.5;
   - (д) убрать ли дубль `mp_demo/mp_demo/main.lua` из D-корня (6 378 байт, SHA-256 совпадает с `mp_demo/main.lua`).
7. **Не проверялось:** работоспособность текущего D-корня под GWE (демо-модули не запускались), совпадение версий `GlobalWar` и xray-16 `globalwar` (сверялись только файлы скриптов), наличие тех же 570 файлов в других ветках/релизах.

## 7. Решения владельца (2026-12-26) и статус

1. **Загрузчик/раскладка:** добавляем X-Ray-совместимый `.script`-namespace, но организуем
   скрипты как настоящий Lua: `scripts/<name>/main.lua` (группировка по папкам). Начат перевод
   тестового корня `D:\Games\GlobalWarRust\gamedata\scripts` в эту раскладку; legacy
   `.script`/`.lua`namespace остаётся для совместимости.
2. **Lua-возможности:** нужны свои реализации `io`/`package`/`require`/`dofile`/`loadfile`,
   покрывающие все возможности (не обязательно 1:1 xray), безопасно через VFS/песочницы.
3. **`ui_*`:** портировать на наш UI `gwe.ui` (не оставлять на XML xray).
4. **Колбэки:** сейчас достаточно минимального набора из 97 (приоритетные имена §3.4 п.5,
   инфраструктура регистрации/вызова/удаления), остальные — позже.
5. **Волна W0/W1 запущена:** субагент `e7ea560e…` — совместимый загрузчик + shim/экспорты
   (`gwe-script-lua`/`gwe-lua-api`, доки); `eafa307b…` — миграция D-скриптов в
   `scripts/<name>/main.lua` с картой/SHA-проверкой; параллельно `cd4fcd1d…` — интеграция
   свечения ЛЦУ в `gwe-app` (не пересекается по файлам).

**Статус миграции D (2026-12-26):** выполнено — 569 `.script` перенесены в `<name>/main.lua`
(534 корневых + `gw_ui/` 14 + `gw_faction_editor/` 21), 0 конфликтов/пропусков, все SHA-256 и
размеры до/после совпали; итого 582 файла / 10 000 723 Б, `main.lua` 581, папок 583; в корне
`.gitattributes`; демо-модули не тронуты, дубль `mp_demo/mp_demo/main.lua` оставлен кандидатом
на удаление. Отчёт/карта/скрипты отката — `scripts_migration_report.md`,
`scripts_migration_map.tsv`, `rollback.ps1` в scratch-папке сессии.

**Статус W0/W1 (2026-12-26):** сделано и проверено — X-Ray namespace + `scripts/<name>/main.lua`,
`require/package/io/dofile/loadfile` через VFS, песочницы, W0-шим (`_g`/`utils`/`db` smoke на
реальных GW-скриптах: `printf/strformat/time_global/vector/db.actor:id()/GetString/utils.*/
RegisterScriptCallback+SendScriptCallback/level.name()`, `script_errors()` пуст). 39 имён
`axr_main`, guard-паттерны `level.*` (nil для отсутствующих), `sound_object`-заглушка,
`marshal`/`.scoc` не эмулируются, `USE_MARSHAL=false`. Тесты `gwe-script-lua` 9+15+11,
`gwe-lua-api` +`scripts_lua` 6, полный workspace 2334/0/7. Документация — `docs/scripting.md`.
Осталось (W1/W2): `gwe.configs.*`/`ini_file`, `gwe.level` методы, события движка → колбэки,
`gwe.alife.object`/`gwe.audio`, `get_hud`→`gwe.ui`, свой адаптер сейвов.