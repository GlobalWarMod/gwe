# Симуляция мира и игровая логика GWE

Документ описывает **симуляцию мира** (WorldSim), навигацию, планирование ИИ, ALife,
снапшоты, классы/конфиги, предметы и диалоги, анимацию NPC и контракт физики.
Скриптовые функции этих подсистем (`gwe.items.*`, `gwe.alife.*`, `gwe.logic.*` и т.д.)
здесь не дублируются — см. [lua_api.md](lua_api.md) (§ `gwe.classes` — строка 311,
`gwe.logic`/`gwe.ai` — 463, `gwe.alife` — 555, `gwe.trade` — 605, `gwe.dialogs` — 714).
CVar'ы и флаги консоли — [console.md](console.md), рендер — [render.md](render.md).

## 1. Тик мира: `WorldSim`

**Роль.** Единый детерминированный шаг игровой логики: ECS-агенты, GOAP-планирование,
навигация по `level.ai`, движение капсул через Rapier, офлайн-ALife и Lua-слой.

**Где:** `crates/gwe-headless/src/sim.rs` (`WorldSim`, `SimConfig`, `TickCounters`,
`PhaseTimes`), бандлы-подмодули `combat.rs`, `alife_bridge.rs`, `lua_bridge.rs`,
`sim_snapshot.rs`. В оконном приложении владелец симуляции —
`crates/gwe-app/src/sim_app.rs` (`SimRuntime`).

**Фиксированный шаг 60 Гц.** `SimConfig { hz: 60 }` (умолчание `SimConfig::default`,
`sim.rs:380-410`), `dt = 1/hz`. В `WorldSim::new` (`sim.rs:1018`) строится:

1. чтение/парсинг `levels/<level>/level.cform` → классификация листвы
   (`gwe_assets_xray::classify_cform`: материалы `materials\bush` / `materials\bush_sux`
   из `gamemtl.xr`, при его отсутствии fallback-id 37/95 с геометрической проверкой) →
   статический trimesh-коллайдер только из solid-граней
   (`BodyDesc::static_body(ColliderShape::trimesh(..))`, `sim.rs:1144`), а карточки
  кустов/листвы остаются в `FoliageField` (`sim.rs:836-839`, `WorldSim::foliage`) для
  замедления игрока (см. [player.md](player.md), §6) без блокировки движения; вода
  уровня — в `LevelAssets.water` (`WaterField`) для замедления при броде (§7);
2. выборка проходимых точек и спавн `agents` капсул
   (`CharacterControllerDesc::human(pos)`, `max_step_height = 0.35`,
   `snap_to_ground = 0.25`, `mode = ControllerMode::Fast`, `sim.rs:1295-1298`;
   центр капсулы `CAPSULE_CENTER = 0.90` м над полом, `sim.rs:50`);
3. граф навигации `levels/<level>/level.ai` (если не задан `--no-nav`);
4. опционально: `AlifeBridge` (`--alife`), `LuaBridge` (`--lua <module>`),
   `CombatCtx` (`--combat`), `LogicDb`/`SchemeRuntime` (схемы X-Ray).

**Фазы тика** (`WorldSim::tick`, `sim.rs:1585-1750`) — строго в этом порядке,
профиль-зоны `gwe-profiler` в скобках:

| # | Фаза | Что делает |
|---|---|---|
| a | `sim/sensors` | дистанция до цели каждого агента + «срез» (`SENSOR_STRIDE = 32`) восприятия/ранений по RNG агента (`ALERT_CHANCE = 0.03`, `WOUND_CHANCE = 0.01`, `WOUND_DAMAGE = 70`) |
| a2 | `sim/combat_sensors`, `sim/combat_fire` | только при `--combat`: восприятие и выстрелы (§6) |
| a3 | `sim/schemes` | схемы/селекторы X-Ray: оценка `SCHEME_EVAL_STRIDE = 8`, бюджет `SCHEME_EVENT_BUDGET = 16` (§4) |
| b | `sim/planning` | `BrainSet::plan_tick` — GOAP для «грязных» мозгов в рамках `PlanBudget` |
| c | `sim/nav_request`, `sim/nav_paths` | сбор запросов пути и батчи A* (`NavGraph::find_paths_nodes_batch`) в рамках nav-бюджета |
| d | `sim/nav_follow`, `sim/moves` | сдвиг курсора пути, желаемая скорость агента (шаг по узлам, `NAV_TURN_RATE = 12.0`; без графа — прямая линия) |
| d2 | `sim/move_batch` | `PhysicsWorld::move_characters_batch` — параллельные ходы капсул |
| e | `sim/world_step` | `PhysicsWorld::step(dt)` |
| f | `sim/resnap`, `sim/commit` | возврат на пол при потере опоры, запись результатов в ECS (`Position`, `Velocity`), прибытия/stuck, шаги плана |
| g | `alife/step` | офлайн-ALife каждые `alife_rate` тиков (`--alife-rate`, умолчание 60 → 1 Гц) |
| h | `lua` | события/команды Lua-слоя (`--lua`, бюджет событий на тик) |

ECS-мир — единственный источник правды по позициям агентов; физика владеет только
капсулами персонажей и статическим тримешем уровня (`sim.rs:23-24`).
Скорость ходьбы берётся из `configs/creatures/m_stalker.ltx`
(`stalker_movement_speeds` / `[stalker]`, `MovementSpeeds`, `sim.rs:60-160`); при
отсутствии конфига — `MovementSpeeds::FALLBACK` (`WALK_SPEED = 3.5` м/с). Разгон —
`SIM_ACCEL = 6.0` м/с² (`sim.rs:173`), скорость хранится в целых «шагах» сетки
(`cur_steps`), поэтому снапшот точен побитово.

**Бюджеты планирования и навигации** (`SimConfig`, `sim.rs:324-378`): по умолчанию
`plan_budget = 32` агента и `plan_budget_us = 500` мкс на тик; `nav_budget = 32`
запроса и `nav_budget_us = 500` мкс. Необработанные «грязные» агенты ждут следующего
тика (`deferred`), запросы пути — `nav_backlog`. A* ограничен
`NAV_MAX_EXPANSIONS = 15_000`, `NAV_MAX_PATH_NODES = 512`, вес эвристики 1.5.
Бюджеты делают тик адаптивным: результат зависит от времени, если бюджеты не
отключены нулями (для детерминированных прогонов — `--plan-budget-us 0 --nav-budget-us 0`).

### 1.1 Встраивание в приложение

`crates/gwe-app/src/sim_app.rs`:

- `SimRuntime::new(root, level, agents)` / `new_with_combat(..., combat)` — строит
  `WorldSim` с `hz = 60`, `dt = 1/60`;
- `tick_once()` — один фиксированный тик, замер wall-time в кольцо `SAMPLE_RING = 4096`
  (память не растёт, `sim_app.rs:16-93`);
- `advance(frame_dt)` — накопитель: `frame_dt` зажимается в `0..=0.25`, шаги идут пока
  накопитель покрывает шаг, максимум `MAX_STEPS_PER_FRAME = 4` (`sim_app.rs:16,164-183`);
  при упоре в лимит излишек отбрасывается (`acc = min(acc, step)`);
- `report_lines()` / `build_lines()` — строки отчёта: среднее/p95/p99/max тика, фазы,
  grounded %, resnapped, arrivals, builders cform/nav.

В `main.rs` симуляция тикается только когда не на паузе и курсор захвачен
(`if !paused { rt.advance(dt) }`, `main.rs:3703-3708`); пауза вызывается Escape в `--play`
или потерей фокуса.

### 1.2 Флаги CLI и cvar'ы

| Флаг | cvar ([console.md](console.md)) | Смысл |
|---|---|---|
| `--sim` | `g_sim` | тикать `WorldSim` и рисовать его агентов скиннинговыми NPC (`--play --sim` делит один trimesh с игроком) |
| `--sim-agents N` | `g_sim_agents` (умолч. 200) | число агентов (`SimRuntime` — 200, `gwe-headless` — 1000) |
| `--sim-render N` | `g_sim_render` (64) | максимум отрисовываемых агентов |
| `--sim-distance M` | `g_sim_distance` (100) | дистанция отсева агентов от камеры |
| `--combat` | `g_sim_combat` | боевой домен (здоровье/урон/восприятие) |
| — | `g_fixed_time` | задел (симуляция всегда на фиксированном шаге) |

`gwe-headless` (`crates/gwe-headless/src/main.rs`) — отдельный CLI с двумя режимами:
без `--level` — демо-бенч ECS (`gwe_world::demo`, `DEFAULT_AGENTS = 1000`,
`DEFAULT_TICKS = 300`); с `--level <name>` — полный `WorldSim`. Доп. флаги:
`--plan-budget[-us]`, `--nav-budget[-us]`, `--no-nav`, `--nav-floor`,
`--nav-forbid-steep`, `--nav-angle-steep`, `--nav-pick-cheap`, `--alife`,
`--alife-squads` (200), `--alife-rate` (60), `--lua`, `--lua-events` (200),
`--lua-tick-interval` (60), `--combat-range`, `--combat-damage`, `--heal-threshold` (40),
`--save-snapshot`, `--load-snapshot`, `--snapshot-tick`, `--warmup` (1), `--root`
(умолчание `D:\Games\GlobalWarRust`), `--profile`, `--metrics-out`, `--cvar`, `--exec`.

### 1.3 Замеры

Бюджет 60 Гц — **16.667 мс/тик**. Замеры на `D:\Games\GlobalWarRust`, уровень `factory`
(cform 62 898 424 Б / 60 МБ, 1 542 147 вершин, 2 774 539 граней;
`level.ai` 5 137 566 Б, 223 370 узлов, 843 746 ссылок; сборка trimesh ~36 мс,
добавление тела ~0.92 с, спавн ~0.38 с на 1000 агентов):

| Прогон | avg мс/тик | p95 | max | grounded |
|---|---|---|---|---|
| `gwe-headless --level factory --agents 1000 --ticks 150 --warmup 30` | **1.240** | 1.488 | 2.459 | 99.6 % (7.4 % бюджета) |
| `gwe-headless --level factory --agents 10000 --ticks 60 --warmup 20` | **6.383** | 7.431 | 7.944 | 99.7 % (38.3 % бюджета) |
| `plans/37-wave20.md:106-107` | 1.151 / 5.387 | 1.618 / 6.226 | — | 99.8 / 99.9 % |
| `plans/34-wave19.md:128` (10k) | 5.574 | 6.616 | 7.080 | 99.7 % |
| `docs/changelog.md:11` (`--sim-agents 1000`) | 1.162 | — | — | — |

Профиль фаз 1000 агентов (`factory`): `move_batch 0.402`, `world_step 0.467`,
`commit 0.120`, `nav_paths 0.084`, `sensors 0.062`, `moves 0.041`, `planning 0.034`,
`nav_follow 0.019`, `nav_request 0.005` мс/тик. 10 000 агентов: `move_batch 2.462`,
`world_step 1.936`, `commit 0.808`, `nav_paths 0.399`, `planning 0.217`,
`sensors 0.183` мс/тик. Узкое место — физика (`move_batch + world_step` ≈ 70 % тика).

## 2. Навигация: `gwe-nav`

**Где:** `crates/gwe-nav/src/` — `graph.rs` (парсер и граф), `search.rs` (A*),
`filter.rs` (фильтры и steep-порог), `components.rs` (связные компоненты).

- Формат: `level.ai` (`hdrNODES8`, `xray-16/src/Common/LevelStructure.hpp`) + плоский
  массив вершин; id узла = индекс в файле (нумерация X-Ray).
- `NavGraph::parse_level_ai` строит CSR-сетку по XZ для `nearest_node`
  (`O(1)` в типичном случае), `parse_level_ai_lazy` — по требованию.
- A*: `find_path` / `find_path_in` с `PathLimits` (бюджет раскрытий, лимит длины,
  вес эвристики), маска доступа по узлам (`find_path_masked`), батчи
  `find_paths_batch` / `find_paths_nodes_batch` (rayon, детерминированный порядок).
- `PathOptions`: запрет (`allow_steep = false`) или штраф за крутые ссылки;
  `SteepThreshold::DEFAULT` — `|dy| > 0.8` м **или** уклон `> 45°`, порог считается
  один раз при парсинге битовой маской на узел.
- `NodeFilter` — полоса высоты относительно опорной точки (`floor`), плоскость
  (`plane`), компонента связности; в симуляции `NAV_FLOOR_TOLERANCE = 3.0` м
  (`--nav-floor`), а высота узла калибруется смещением `nav_y_offset` до центра
  капсулы (+1.19 м на factory).
- `weak_component` / `strong_component` считаются один раз; разные сильные компоненты
  дают `PathResult::Unreachable` за `O(1)`.

Ограничения: граф статический (динамических препятствий нет), веса ссылок не
учитывают цену поворота; в симуляции выбор цели — `NAV_DEST_MIN/MAX = 5..16` м,
`NAV_PICK_REACH_TRIES = 3`, `NAV_PICK_SAMPLES = 16`, `NAV_SNAP_DISTANCE = 3.0`,
`NAV_MAX_ATTEMPTS = 3`, `NAV_RETRY_TICKS = 8`, `NAV_STUCK_TICKS = 90`,
`NAV_BLOCKED_TICKS = 30`.

## 3. GOAP: `gwe-goap` и LOD-ИИ: `gwe-ai`

**`gwe-goap`** (`crates/gwe-goap/src/`): `WorldState` — до 256 булевых фактов
(`[u64; 4]`) и 16 числовых переменных, `Copy`, канонический хеш и `fingerprint`;
`Condition`/`Effect` — битмаски предусловий и до 4 числовых сравнений/операций;
`Domain` — реестр действий и целей с индексом эффектов; `Planner` — прямой A* с
лимитами, возобновляемый `plan_step` (time-slice) и полный `plan`; `plan_batch` —
детерминированное параллельное планирование; `GoalSelector` — утилитарный выбор цели;
домен `sim::npc` — действия реальной симуляции (идти, драться, лечиться, перезарядка,
сближение).

**`gwe-ai`** (`crates/gwe-ai/src/lib.rs`): `AgentBrain` (состояние + `WorldState` +
план + курсор), `BrainSet::plan_tick` (батч «грязных» мозгов в рамках `PlanBudget`),
исполнение шагов плана. LOD-тиры: `Tier::Full` (планирует и исполняет каждый тик),
`Tier::Reduced` (`REDUCED_PLAN_INTERVAL = 4`, `REDUCED_EXEC_INTERVAL = 2`),
`Tier::Offline` (в онлайне пропускается — его ведёт офлайн-ALife).

**Схемы X-Ray** (`crates/gwe-ai/src/scheme.rs`): 8 семейств (`walker`, `camper`,
`patrol`, `sleeper`, `combat`, `meet`, `follow`, `mob_home`), параметры секций
(`path_walk`, `path_look`, `use_camp`, `radius`, `combat_range`, `sniper_mode`, ...),
селекторы (`DistanceLe/Ge`, `HpPctBelow`, `DamagedRecent` — `DAMAGE_RECENT_TICKS = 90`,
`HeardRecent` — `HEARD_RECENT_TICKS = 120`, `EnemySeen`, `TimerElapsed`, `Always`),
`LogicDb` — реестр секций с правилами переключения (встроенная таблица, LTX,
`gwe_configs::ConfigDb`), `SchemeRuntime` — состояние агента. Слой чистый: без ECS, Lua
и аллокаций на пути оценки; симуляция подаёт `SelectorInput` и применяет секцию.
Публичные скриптовые обёртки — `gwe.logic`, `gwe.ai` ([lua_api.md](lua_api.md), 463).

## 4. ALife: `gwe-alife`

**Где:** `game_graph.rs` (граф уровней, Dijkstra), `spawn.rs` (`all.spawn` /
`level.spawn`), `smart.rs` (конфиги смарт-террейнов), `squad.rs` (шаблоны отрядов),
`board.rs` (`SimBoard`), `sim.rs` (`AlifeWorld`), `loader.rs` (`LevelDataset`).

- Вариант D10 — **A**: упрощённый ALife уровня «отряды + смарт-террейны».
- Граф мира — чанк 4 файла `spawns/all.spawn` (GlobalWar: версия 10, 5 999 вершин,
  14 833 ребра, 840 466 death-поинтов, 35 уровней; из 96.5 МБ чанка читается ~343 КБ).
  `levels/<level>/level.game` — это **не** граф, а патрульные пути (`LevelGame`).
- `AlifeWorld::tick(dt)`: по каждому отряду в порядке id — `Occupying` (тик `dwell`)
  → `Idle` (выбор свободного террейна с минимальной дистанцией по графу, резерв
  вместимости) → `Moving` (проход `speed * dt` по рёбрам, плавный интерполяционный
  проход); затем (опционально) пересчёт online/offline по радиусу и центру, затем
  метрики. Детерминизм: один поток, сравнение кандидатов по `(distance, terrain id)`,
  Dijkstra ломает ничьи меньшим id вершины; нет `rand`, хеш-итераций и часов.
  В установившемся режиме — без аллокаций (тест `tests/no_alloc.rs`).
- `SimBoard` (`board.rs`): назначение террейна (`trade`, `rest`, `outpost`, `generic`,
  из имени — в контенте GW поля нет), джоба отряда (`idle`, `guard`, `patrol`, `sleep`,
  `trade`) — чистая функция от цели и id, множитель стоянки `dwell_factor`.
- Онлайн-пузырь: `alife_bridge.rs` (`ONLINE_RADIUS_M = 120.0`, `ALIFE_SEED`,
  `SQUAD_SPEED = 4.0`), синтетические отряды 4..=8 участников при нехватке реальных
  террейнов; онлайн-отряды получают приказы движения в онлайне
  (`MAX_ALIFE_ORDERS_PER_STEP = 64`, `MAX_ALIFE_SQUAD_MEMBERS = 8`,
  `ORDER_SNAP_DISTANCE = 8.0`).
- Реальные данные GW: 22 081 объект `all.spawn`, 569 `smart_terrain`, 575 файлов
  `configs/scripts/<level>/smart/*.ltx`, 1 408 шаблонов `squad_descr.ltx` (48 фракций);
  `sim_squad_*` / `online_offline_group` в `all.spawn` нет. `factory` — 16 смарт-террейнов,
  `labx8` — 3.

## 5. Бой: `--combat`

**Где:** `crates/gwe-headless/src/combat.rs` (`CombatCtx`, секция снапшота 6).

- Команды: пока без фракций — две синтетические команды по чётности индекса агента.
- Здоровье: `Agent::hp` (максимум 100) — единственный источник правды; `hp <= 0` →
  `alive = false`, тир мозга принудительно `Tier::Offline`, движение отменено, тело
  остаётся на месте.
- Оружие на агента (из хеша индекса): дальность 30–40 м, урон 12–20, интервал
  0.6–1.0 с, шанс попадания 0.55–0.80; `--combat-range` / `--combat-damage` фиксируют
  константы всем. Магазин 30 патронов, перезарядка 2 с (`ACT_RELOAD`), патроны
  бесконечны.
- Восприятие «срезом» (`COMBAT_SENSE_STRIDE = 10` тиков ≈ 6 Гц на агента): скан врагов
  в радиусе 45 м (3D), ближайший побеждает, затем LOS-рейкаст `pos + 0.6` м → глаз
  цели (блокирует только статическая геометрия). Общий бюджет LOS-рейкастов на тик —
  `COMBAT_LOS_BUDGET`.
- GOAP-домен `npc`: `F_OUT_OF_RANGE`, `ACT_CLOSE_DISTANCE`, `ACT_FIRE`, `ACT_RELOAD`,
  `ACT_HEAL` — «живые» действия по таймеру (коммит их не двигает, `combat.rs`).
  Лечение: `hp < heal_threshold` (умолч. 40), отход и +8 hp/с после 0.5 с без урона,
  завершение на 70 hp (`HEAL_GOAL_HP`).
- Детерминизм: только per-agent SplitMix64; горячий путь без аллокаций.
- Попадание отправляет Lua-событие `damage` (`subject` = индекс жертвы,
  `number` = урон).

## 6. Снапшоты

**Контейнер:** `crates/gwe-world/src/snapshot.rs` — magic `GWESNAP\0`,
`FORMAT_VERSION = 2`, флаги `FLAG_ALIFE = 1` / `FLAG_LUA = 2`, префикс 40 байт,
строки уровня и root, до `MAX_SECTIONS = 64` секций, CRC32 (IEEE) в конце.
Формат собственный, сейвы X-Ray не поддерживаются (D10). Парсер не доверяет длинам
из файла: любая обрезка/порча даёт типизированную `SnapshotError`.

**Секции** (`crates/gwe-headless/src/sim_snapshot.rs:10-47`):

| id | Имя | Содержимое |
|---|---|---|
| 1 | `Sim` | tick, число агентов, hz, dt, бюджеты плана, курсор мозга, запись на агента: ECS-компоненты, id и полный `CharacterState`, `AgentSim` (цель, путь, RNG, метка отряда, скорость и шаг разгона), мозг GOAP (цель, план, курсор, dirty, `WorldState`, тир) |
| 2 | `Counters` | `TickCounters`, `PhaseTimes`, `measured_ticks` |
| 3 | `Nav` | наличие графа, бюджеты, допуск пола, выбор цели, `nav_y_offset`, `PathLimits`, `PathOptions` |
| 4 | `Alife` | версия 2: счётчики бриджа, `alife_rate`, полное состояние офлайн-мира |
| 5 | `Lua` | наличие и имя модуля (состояние VM не сериализуется) |
| 6 | `Combat` | версия 2: состояние боевого домена (v1 читается с дефолтами) |
| 7 | `Logic` | `SchemeRuntime` всех агентов и счётчики логики (опциональна при загрузке) |

Все float пишутся как битовые шаблоны, поэтому загрузка восстанавливает точное
битовое состояние. **Ограничения:** Lua-VM не сохраняется — модуль открывается заново
(`scripts/<module>/main.lua`), переменные/таймеры/очередь событий теряются; динамических
тел/рэгдлов в симуляции нет (только статический тримеш и кинематические капсулы);
`root` в заголовке — только для диагностики, а имя уровня, число агентов, hz и флаги
ALife/Lua проверяются и при несовпадении дают ошибку.

**Тесты:** `save_load_continues_bit_exact`, `save_load_with_alife_continues_bit_exact`,
`snapshot_header_and_sections_are_well_formed`,
`corrupt_snapshot_is_rejected_without_assets` (`sim_snapshot.rs`);
`combat_is_deterministic_and_snapshot_continues`,
`scheme_state_is_deterministic_and_snapshot_restores_it` (`sim.rs`).
CLI: `--save-snapshot`, `--load-snapshot`, `--snapshot-tick N`.

## 7. Классы и конфиги

**`gwe-classes`** (`crates/gwe-classes/src/lib.rs`) — дерево серверных классов X-Ray
как данные: 69 `CSE_*` классов (в Lua — `cse_*`), узел `ClassDef` несёт Lua-имя,
первичную базу, `script_class` (`se_*`), `ClassCategory` и `Option<u32>` CLSID.
В xray-16 `CLASS_ID` **64-битный** (8-символьный ASCII, `TEXT2CLSID` из `class = ...`
в LTX); в реестре хранится стабильный 32-битный FNV-1a хеш первичного текста, а точные
тексты/алиасы отдаёт `clsid_text` / `by_clsid_text` / `pack_clsid`. `is_a` и
`descendants` идут по полному C++-графу (включая вторичные базы), `children` — только
по первичной.

**`gwe-configs`** (`crates/gwe-configs/src/lib.rs`) — типизированная read-only база
`.ltx`: старт с `system.ltx` и его `#include` (включая маски `*.ltx`, защита от
циклов), затем директории `creatures/`, `zones/`, `misc/trade/`, `misc/upgrade_infos/`,
`misc/outfit/`, `misc/outfit_upgrades/`, `misc/squad_descr/`, `misc/simulations/`,
плюс `trader.ltx`. Типизированные представления: `CreatureDef`, `ZoneDef`,
`TradeDef`/`TradeProfileDef`/`DiscountDef`, `UpgradeDef`/`UpgradeGroupDef`/
`UpgradeEffectDef`/`UpgradeInfoDef`, `SpawnSectionDef`. Секции мержатся по имени,
наследование `[section]:base1,base2` разрешается лениво через `value`/`resolved_items`/
`class_of`. Ошибки не паникуют — идут в `errors`/`warnings`.

## 8. Предметы, инвентарь, торговля, экипировка, диалоги

- **`gwe-items`** (`crates/gwe-items/src/`): `ItemRegistry` (конфиги `system.ltx`,
  `weapons/`, `misc/items/`, `misc/outfit/`; `#include` и наследование), `Inventory`
  (стек, вес, кошелёк), `items_from_spawn` (`level.spawn` → `WorldItem`),
  `TradeDb`/`TradeMarket` (ассортимент, прайс-листы, скидки, `buy`/`sell`),
  `EquipmentDb`/`EquipmentState` (слоты, статистики, установка апгрейдов),
  `UpgradeCatalog` (узлы, группы, дельты эффектов, доступность у техников).
  Все типы POD, без зависимости от GPU/движка — используются `gwe-app`, `gwe-lua-api`
  и головами тестов.
- **`gwe-dialogs`** (`crates/gwe-dialogs/src/`): `DialogDb` — парсер `dialogs*.xml` и
  `character_dialogs*.xml` (список файлов — `[dialogs] files` в `system.ltx`) +
  профили `character_desc*.xml`, условия/действия (`DialogCondition`/`DialogAction`),
  диагностика; `DialogSession` — проигрывание графа (фразы, ответы, доступность,
  `to`-переходы, действия, детерминированный лог), состояние игры абстрагировано
  трейтом `DialogHost` (`ScriptedHost` — эталон для тестов/приложения).
- **Приложение:** `crates/gwe-app/src/items_app.rs` (реестр, живые
  `SharedInventory`/`SharedActor`/`SharedItems`, список предметов уровня, подбор
  `try_pickup`: ближайший предмет в радиусе `PICKUP_RADIUS = 2.0` м внутри
  `PICKUP_HALF_ANGLE_DEG = 60°` перед игроком, визуал скрывается в куллере),
  `crates/gwe-app/src/hud_app.rs` (HUD + панель инвентаря из `gwe-ui::hud`,
  `--ui-hud`/`--hud-inventory`), `crates/gwe-app/src/dialog_app.rs` (панель диалога
  `gwe_ui::dialog::build_dialog`, `--dialog <id>`, `--dialog-profile N`).
  Виджеты — `crates/gwe-ui/src/hud.rs` (`build_hud`, `build_inventory`) и
  `crates/gwe-ui/src/dialog.rs`; один размер шрифта 14 dp, чтобы не плодить страницы
  атласа глифов.
- **Скрипты:** `gwe.items.*`, `gwe.inventory.*`, `gwe.actor.*`, `gwe.events`,
  `gwe.trade.*`, `gwe.dialogs.*` — [lua_api.md](lua_api.md) (84, 605, 714).

## 9. Анимация: `gwe-anim`

**Где:** `crates/gwe-anim/src/` — `skeleton.rs` (иерархия, `Skeleton`),
`clip.rs` (`AnimationClip`), `pose.rs` (сэмплирование, кросс-фейд
`blend`, матрицы скиннинга), `batch.rs` (параллельный батч скиннинга),
`state.rs` (автомат состояний), `ik.rs`.

- Клипы декодируются из OMF (`gwe-assets-xray`, `stalker_animation.omf` — 990 моций,
  декодируются только нужные 10), скелет — из OGF.
- Автомат (`state.rs`): 11 состояний (`AnimState::COUNT = 11`): `Idle`, `Walk`, `Run`,
  `WalkAim`, `RunAim`, `Fire`, `Reload`, `Hit`, `Death`, `Crouch`, `Jump`; приоритет
  выбора `Death > !grounded (Jump) > Hit > Fire > Reload > Crouch > RunAim/WalkAim/
  Run/Walk/Idle`. Одношаговые `Fire`/`Reload`/`Hit`/`Death` держат последний кадр,
  остальные зациклены; кросс-фейд `DEFAULT_FADE_TIME = 0.2` с; события `Shot`,
  `Footstep` (фазы 0.2/0.7 цикла), `ReloadDone`, `DeathDone` (не более `MAX_EVENTS = 4`
  за обновление, `dt` зажимается 0.25 с). В GW-анимации нет crouch-моции — `Crouch`
  падает в `Idle`. Шаг воспроизведения масштабируется по скорости относительно
  `WALK_STRIDE_SPEED = 1.1` / `RUN_STRIDE_SPEED = 3.0` м/с, `MIN/MAX_STRIDE_RATE = 0.25/3.0`.
- Батч (`batch.rs`): `sample_skinning_batch` — rayon-`map` по актёрам, per-thread
  scratch в `thread_local`, результат не зависит от числа потоков. Актёр задаётся
  `ActorAnim { skeleton, clip, time, fade_clip, fade_time, fade }`; поза основного
  и затухающего клипа смешивается и умножается на матрицы скелета.

## 10. NPC в приложении: декоративные и симулируемые

| | декоративные (`--npcs N`) | симулируемые (`--sim`) |
|---|---|---|
| Код | `crates/gwe-app/src/npc.rs` (`NpcSystem`) | `crates/gwe-app/src/sim_view.rs` (`SimNpcView`) |
| Источник позиций | кольцо вокруг фокуса уровня / дуга перед камерой игрока (`place_in_front`), пол по рейкасту `GroundMesh` | позиции агентов `WorldSim` из commit-фазы |
| Физика | нет (`--help`: «no physics/collisions») | Rapier-капсулы, столкновения, навигация |
| Число по умолчанию | 6 (`g_npcs`) | рисование до `--sim-render 64` из `g_sim_agents 200` |
| Отсев | — | `SimCull`: дистанция `--sim-distance` + конус фрустума (радиус сферы `CULL_RADIUS = 0.7` м), порог параллельного отсева `PARALLEL_THRESHOLD = 32`, до `STACK_INSTANCES = 256` инстансов на стеке |
| Буферы | `STACK_ACTORS = 128` актёров на стеке затем `Vec` | переиспользуемые буферы, 1 storage-батч и 1 draw call на весь видимый набор |
| Скиннинг | CPU-сэмплинг матриц + GPU-скиннинг вершин | то же |

`NpcSystem::attach` строит `GroundMesh` (финитные вершины + ориентированные вверх
треугольники с XZ-сеткой) и ставит актёров точным вертикальным рейкастом вниз
(`ground_raycast_y`), с грубым фолбэком по вершинам. Оба вида используют одну
библиотеку `AnimLibrary` и `AnimationStateMachine`; `sim_view` дополнительно подаёт
боевые сигналы (`--combat`): hp, магазин, цель. Порог walk→run 2.3 м/с,
run→walk 1.7 м/с (гистерезис против дребезга), `FIRE_PULSE = 0.30` с,
`HIT_PULSE = 0.45` с, `TURN_RATE = 8.0` рад/с.

## 11. Физика

**Контракт** — `crates/gwe-physics/src/lib.rs`: типы-значения (`Vec3`, `Quat`,
`Transform`), `BodyId`/`CharacterId`, `BodyDesc` (Static/Kinematic/Dynamic;
capsule/box/sphere/**trimesh**), `CharacterControllerDesc` (капсула, `up`,
`max_slope_climb_angle`, `min_slope_slide_angle`, `max_step_height`,
`min_step_width`, `snap_to_ground`, `offset`, `slide`, `step_on_dynamic`,
`jump_speed`, `gravity_scale`, `mode`, `max_slide_iterations`), `PhysicsWorld`
(`step`, `cast_ray`, `overlap_sphere`, `move_character`, `move_characters_batch`,
`gravity`/`set_gravity`, `create_character`, `jump_character`,
`set_character_state`), `Capabilities`, `PhysicsError`. Ошибки — значения, без паник.
`ControllerMode::Full` — кинематический контроллер с shape-cast'ами (игрок и
несколько ближних NPC), `ControllerMode::Fast` — райкастовый контроллер для толп
(примерно на порядок дешевле; `max_slide_iterations` 1..=16).

**Адаптер Rapier** (`crates/gwe-physics-rapier/src/lib.rs`): `rapier3d` 0.36,
`RigidBodySet` + capsule/box/sphere/trimesh, `KinematicCharacterController` для
`Full`, батч `move_characters_batch` (параллельно, результат не зависит от числа
потоков), запросы через `BroadPhaseBvh::as_query_pipeline`, расширение `JointDesc`
для рэгдлов (контракт суставов пока не описывает). Зоны профилировщика: `phys/step`,
`phys/build_trimesh`, `phys/character_move`, `phys/characters_batch`, `phys/raycast`,
`phys/overlap`. Гравитация мира по умолчанию `(0, -9.81, 0)`
(`RapierPhysicsWorld::new()`).

**Адаптер Jolt** (`crates/gwe-physics-jolt/src/lib.rs`): `oxijolt` 2.0.1 (Jolt 5.7.0,
MIT, prebuilt `Jolt.lib`). Реализованы тела/формы (включая trimesh), их мутация,
`step` с пулом воркеров Jolt, `cast_ray` / `cast_ray_excluding`. **Не подключено**
(возвращает `PhysicsError::Unsupported`): контроллер персонажа (`CharacterVirtual` —
только заглушки), ограничения/рэгдлы, `overlap_sphere` (пустой список),
`lock_rotations`/`lock_translations`.

**Уровень и гравитация в `--sim`.** `level.cform` → trimesh-коллайдер статического
тела из solid-граней (кусты/листва по `gamemtl.xr` исключены и лежат в
`WorldSim::foliage`; на factory это 28 223 грани, solid — 2 746 316 треугольников);
ECS-мир — источник правды, физика только двигает капсулы. Гравитация мира
симуляции 9.81 м/с²; игрок в общем мире (`--play --sim`) масштабирует её до
X-Ray-значения 19.62 м/с² через `gravity_scale` и получает клон `foliage` и воды
(`LevelAssets.water` → `WaterField`, water-батчи `effects\water`): проходит сквозь
кусты с замедлением до 80 %, в воде замедляется до 72 % (глубже 0.9 м, см.
[player.md](player.md), §6–§7), стволы (`tree_trunk`) остаются твёрдыми.

## 12. Ограничения (сводно)

- В `WorldSim` — только статический тримеш и кинематические капсулы: динамических тел, рэгдлов и physics-игрока нет.
- Бюджеты plan/nav делают FPS-прогон зависимым от времени; побитово — при `*_budget_us 0`.
- Граф A* статический и без цены поворота; бой без фракций и реального оружия; Lua-состояние не сериализуется.
- ALife вариант A: отряды из шаблонов, назначение террейна — из имени; Jolt-адаптер — спайк (персонаж, рэгдлы и `overlap_sphere` не реализованы).
