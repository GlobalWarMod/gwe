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
   из `gamemtl.xr`) → статический trimesh-коллайдер только из solid-граней
   (`BodyDesc::static_body(ColliderShape::trimesh(..))`, `sim.rs:1144`), а карточки
   кустов/листвы остаются в `FoliageField` (`sim.rs:836-839`, `WorldSim::foliage`) для
   замедления игрока (см. [player.md](player.md), §6) без блокировки движения; вода
   уровня — в `LevelAssets.water` (`WaterField`) для замедления при броде (§7).
   Классификация различает источники (`MaterialTable`: `Missing` — `gamemtl.xr` нет,
   ошибка чтения, таблица есть; `classify_cform_detailed` возвращает `ClassificationSource`
   и `MaterialClassStats`): эвристика id 37/95 применяется только при отсутствии таблицы,
   при наличии таблицы материал берётся по полному 14-битному id без обрезки `u32→u16`
   и без поиска подстроки в имени; имена листвы — точный список `bush`/`bush_sux`.
   Вырожденные/битые грани не отбрасываются молча: `CformRejects` считает отказы по
   причинам с примерами (≤8; `DEGENERATE_TRIANGLE_REL = 1e-12` относительно масштаба);
   `CformTrimesh`/`build_solid_trimesh` сохраняют соответствие «треугольник коллайдера →
   исходная грань → материал → сектор» (интерфейс лучей пока не менялся),
   `duplicate_face_stats` считает повторы без удаления граней. Загрузчик CFORM
   (`gwe-assets-xray/src/level.rs`) отклоняет неподдерживаемую версию (поддержана v4),
   NaN/∞ вершины, неверный порядок/диапазон AABB, индексы вне диапазона, переполнение
   размеров и превышение лимита памяти до выделения; `WorldSim::new` отклоняет нулевую
   частоту и переполнение числа агентов (`MAX_SIM_AGENTS = 1_000_000`).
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
`level.spawn`, стори-иды — §14), `story.rs` (`StoryIndex`), `smart.rs` (конфиги
смарт-террейнов), `squad.rs` (шаблоны отрядов),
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
  Единый предикат враждебности выбора цели (`combat_hostile` → `attitude::is_hostile`,
  plan 72/S1 + 70/B2): целью (`target`, `los_candidate`) может быть только враждебный —
  агент другой команды. Свои не становятся целью ни при поиске, ни по слуху, ни от
  оповещения отряда, ни от полученного урона; отказ по предикату не тратит бюджет
  оповещений.
- Дружественный урон разрешён: попадание своего пишется в `last_attacker` (атрибуция),
  но целью не становится. Валидатор снимка (секция Combat v3) принимает союзного
  `last_attacker` и по-прежнему отвергает союзные `target`/`los_candidate`. Те же
  правила (`validate_combat_states`) работают как гейт на записи снимка
  (`validate_combat_save_state`, до сериализации): состояние, которое читатель отверг
  бы, не пишется, прежний слот остаётся целым. Правила общие для чтения и записи:
  команда слота — его чётность, ссылки существуют и указывают не на себя, `ammo ≤ 30`,
  `cover_side ∈ −1…1`, таймеры и возрастные метки не дальше тика снимка, мёртвый агент
  не держит цель/кандидата/атакующего и таймеров, `alive` ⟺ `hp > 0`.
- Отношение НПС к игроку (crates/gwe-sim/src/attitude.rs): шкала i32 −100…100,
  пороги Hostile ≤ −40, Friendly ≥ 40, по умолчанию Neutral (0). Хранится у агента
  и сбрасывается в Neutral при создании, смерти (combat_kill), снятии слота и
  респавне; в снимок пока не пишется (это 72B). Штраф за попадание игрока —
  player_hit_penalty: max(урон·2, 10) × множитель дистанции (1.0 до 10 м → 0.75 от
  80 м) × 0.8 в бою с враждебными НПС. Нейтральный НПС становится враждебным с первого
  попадания; дружественный (старт 80) теряет очки и становится врагом на пороге −40
  (три попадания по 15 урона на 10 м). Хост-API: `apply_player_hit`, `agent_attitude`,
  `is_hostile_to_player`, `hostile_agents_to_player`, `player_in_combat`; подключение
  локального оружия и сохранение отношения — 72B.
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
| 8 | `Shots` | опциональная: состояние Shot/Bullet Manager (пишется, только если менеджер использовался; в старых снапшотах отсутствует) |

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

- Shot/Bullet Manager (симуляция) реализован и покрыт тестами, но ещё не подключён к вводу приложения, рендеру (`bullet_fx`), звуку, сети и Lua API (см. §13).

## 13. Shot/Bullet Manager: стрельба, патроны, пули и события

**Где:** `crates/gwe-sim/src/shots/` (`mod.rs` — `ShotManager`, константы, `resolve_fire`, `spread_direction`; `types.rs` — типы данных и параметры оружия; `reload.rs` — одностадийная/трёхстадийная перезарядка, снятие клина, отмена; `wear.rs` — износ, осечки, ремонт (`condition`/`set_condition`/`repair`); `world.rs` — API `WorldSim`, фаза тика, хитскан, урон и секция снапшота; `tests.rs`/`tests_weapon.rs`/`tests_reload.rs` — тесты; каждый файл ≤ 800 строк). Рендер-ядро трассеров/вспышек/попаданий — отдельно в `crates/gwe-render/src/bullet_fx.rs` (не менялось). Здесь **симуляционная половина** менеджера: без рендера и приложения.

- **Стрелок (shooter)**: `WorldSim::add_shooter(id, peer, actor, seed)` или `add_shooter_with(..., ShotWeaponConfig)` возвращает слот `u32` (на него ссылаются команды), до `SHOT_MAX_SHOOTERS = 64` стрелков. `actor` — индекс агента, чья капсула исключается из его же хитскана и кому приписывается урон (`NO_ACTOR = u32::MAX` — внешний игрок/пир без агента). Сид 0 выводится детерминированно из `id`/`peer`/`actor`.
- **Оружие по умолчанию** (`ShotWeaponConfig::new(hz)`): магазин 30, запас 90, урон 20, дальность 60 м, интервал 0.1 с (6 тиков на 60 Гц), перезарядка 2 с (120 тиков), разброс 0.6°, отдача +0.35°/выстрел до 2.5°, сброс отдачи через 45 тиков без выстрела. Новые параметры износа/осечек/стадий по умолчанию **выключены** (`condition_shot_dec = 0`, `condition_queue_shot_dec = 0`, `fire_dispersion_condition_factor = 0`, `damage_condition_factor = 0`, все `misfire_* = 0`, `use_condition = true`, `repair_type = Full`, `condition_repair_cap = 1.0`, `tri_state_reload = false`, длительности стадий 0.5/0.5/1.0 с = 30/30/60 тиков на 60 Гц), поэтому поведение и RNG-поток дефолтного оружия бит-в-бит прежние.
- **Команды**: `ShotCommand::fire(shooter, origin, direction)`, `ShotCommand::fire_at(shooter, origin, target)` (направление на глаз цели `pos + 0.6`), `ShotCommand::reload(shooter)`, `ShotCommand::cancel_reload(shooter)` (отмена перезарядки — смена/убирание оружия); ставятся в очередь `WorldSim::queue_shot` / `queue_fire` / `queue_fire_at` / `queue_reload` / `queue_cancel_reload` (FIFO, лимит `SHOT_COMMAND_CAP = 256`) и разбираются в фазе `sim/shots` тика. Фаза выполняется **только** если очередь непуста или идёт перезарядка (`ShotManager::active`): мир без команд стрельбы бит-в-бит совпадает с прежней сборкой (существующие тесты и снапшоты не меняются); изношенное/заклиненное оружие без команд — не тиковая работа.
- **Порядок фазы**: сначала завершаются перезарядки/стадии с `reload_stage_end_tick <= tick` (в порядке слотов), затем команды в порядке очереди.
- **Проверки выстрела** (`resolve_fire`): неизвестный слот → `Rejected(UnknownShooter)`; идёт перезарядка: `Mid`-стадия трёхстадийной перезарядки → прерывание `Interrupted` (докладывается текущий патрон, начинается стадия `End`, без отказа/КД/RNG), иначе → `Rejected(Reloading)`; `tick < next_fire_tick` → `Rejected(Cooldown)`; нулевое/нефинитное направление или нефинитный origin → `Rejected(BadDirection)`; заклиненное оружие (`misfire`) → `Jammed` (щелчок, без патрона, RNG и КД); пустой магазин → `DryFire` (без патрона, без розыгрыша RNG и без КД); затем розыгрыш осечки. Отказ не тратит патрон и не двигает RNG-поток. Перезарядка отклоняется при полном магазине или пустом запасе (`NothingToReload`), а также при уже идущей перезарядке (`Reloading`); отмена без перезарядки — `Rejected(NotReloading)`. В одностидийном режиме по завершении `min(ёмкость − магазин, запас)` переходит из запаса в магазин.
- **Износ (`condition`)**: `Shooter::condition` — шкала xray `CInventoryItem::m_fCondition` `0..=1` (1 = новое, 0 = износ), старт `1.0`; за выстрел вычитается `condition_shot_dec` (клампится `0..=1`, отрицательное значение игнорируется). В xray `CWeapon::FireTrace` вызывает `ChangeCondition(-GetWeaponDeterioration())`, где `GetWeaponDeterioration` = `condition_shot_dec` для одиночного выстрела и `condition_queue_shot_dec` для последующих в очереди (`WeaponMagazined.cpp:2013`); поле `condition_queue_shot_dec` хранится под будущий режим очереди/авто, текущее ядро стреляет одиночными и всегда тратит `condition_shot_dec`. Износ применяется **до** расчёта разброса/урона этого выстрела (как в xray: `ChangeCondition` до `GetFireDispersion`). Влияние: разброс умножается на `1 + fire_dispersion_condition_factor * (1 - condition)` (xray `CWeapon::GetConditionDispersionFactor`, `WeaponDispersion.cpp:21`), урон — на `1 - damage_condition_factor * (1 - condition)` (расширение GWE, ключа в xray нет, по умолчанию 0 = выкл); оба множителя клампятся `>= 0`. `use_condition = false` (xray `FUsingCondition`) отключает износ, осечки и оба множителя (оружие всегда считается `condition = 1.0`). Пример реальных значений GW (`w_aek.ltx`, `w_abakan_n.ltx`): `condition_shot_dec = 0.0008`, `condition_queue_shot_dec = 0.0008`, `fire_dispersion_condition_factor = 0.001`.
- **Осечка (`misfire`)**: вероятность — формула xray `CWeapon::GetConditionMisfireProbability` (`Weapon.cpp:2589`, Peacemaker, 4 ключа `misfire_start_condition` / `misfire_start_prob` / `misfire_end_condition` / `misfire_end_prob`): `0` выше стартового порога, линейно между порогами, `misfire_end_prob` ниже конечного, кламп `0..=0.99`; при `start == end > 0` делитель — `misfire_start_condition` (как в xray), при всех нулях (дефолт) вероятность всегда 0. Устаревшая формула `misfire_probability` + `misfire_condition_k` не моделируется: все 205 конфигов оружия GW задают 4 ключа (напр. `0.7 / 0.007 / 0.05 / 0.11`). Розыгрыш — одно вытягивание SplitMix64 (`next_unit_f32`, верхние 24 бита) и **только если вероятность > 0**: у дефолтного оружия RNG-поток не меняется. Осечка (xray `CWeapon::CheckForMisfire`, `Weapon.cpp:2615`): ставит флаг `Shooter::misfire` (xray `bMisfire`), тратит КД (`next_fire_tick = tick + interval_ticks`), **не** тратит патрон, не делает розыгрыш разброса, не создаёт пулю/урон; событие `ShotEvent::Misfire { tick, shooter, actor, condition, probability }`, счётчики `Shooter::misfires`, `ShotStats::misfires`. Выстрел по заклиненному оружию — `FireDecision::Jammed` + `ShotEvent::Jammed` (щелчок, без патрона/RNG/КД, `ShotStats::jam_clicks`), как xray `FireStart` -> `OnEmptyClick`. Клин снимается только перезарядкой: с патронами в магазине — «только снять клин» (xray `TryReload` -> `eUnMisfire`): длительность `reload_ticks`, без переноса патронов, событие `JamCleared`, счётчик `ShotStats::jams_cleared` (в `reloads_started/done` не входит); с пустым магазином — обычная перезарядка, которая заодно сбрасывает флаг (`Reloaded`). Ремонт клин **не** снимает (соответствие xray).
- **Ремонт**: `ShotManager::set_condition(shooter, condition, tick)` / `WorldSim::set_weapon_condition(shooter, condition)` — аналог xray `SetCondition`/`ChangeCondition`: значение клампится в `0..=1` (и в `condition_repair_cap` при `ShotRepairType::Limited`), нефинитное — `Err(ShotRepairError::BadCondition)`, неизвестный слот — `UnknownShooter`, запрещённый ремонт — `NotRepairable`; `ShotManager::repair(shooter, tick)` / `WorldSim::repair_weapon(shooter)` — аналог xray `RepairEffect_CurItem` (`SetCondition(1.0)`), поднимает до потолка (`Full` -> 1.0, `Limited` -> `condition_repair_cap`); если уже на потолке — `Err(NothingToRepair)` (xray `TryRepairItem` выходит при `condition > 0.99`). Политика `ShotWeaponConfig::repair_type` (`ShotRepairType`): `Full` (по умолчанию), `Limited` (потолок `condition_repair_cap`), `None` (ремонт запрещён, как xray `allow_repair = false`); `use_condition = false` тоже даёт `NotRepairable`. В GW `repair_type` — строковый ключ предметов/аддонов (в конфигах GW встречается только `repair_type = scope` в `weapon_addons.ltx`, 50 записей), а в C++ xray-16 механики ремонта нет: `CUIActorMenu::TryRepairItem`/`RepairEffect_CurItem` (`ui/UIActorMenu_script.cpp`) проверяют `allow_repair`, спрашивают Lua `inventory_upgrades.*` и ставят `SetCondition(1.0)`; поэтому в ядре это enum-политика, а не строка. Успешное изменение (кроме no-op) даёт `ShotEvent::ConditionChanged { condition_before, condition_after }`; рост condition учитывается в `ShotStats::repairs` и `ShotStats::condition_restored`.
- **Трёхстадийная перезарядка** (`tri_state_reload = true`; ключ `tri_state_reload = on/off` в конфигах дробовиков и гранатомётов GW, xray `CWeaponShotgun`/`WeaponAutomaticShotgun`, `EWeaponSubStates` `Weapon.h:489`): `ShotReloadStage::{None, Start, Mid, End}`. Расписание при старте: `Start` (`reload_start_ticks`) -> по одному `Mid` (`reload_mid_ticks`) на каждый патрон `need = min(ёмкость − магазин, запас)` -> `End` (`reload_end_ticks`); `reload_end_tick = tick + start + need*mid + end` (обновляется на переходах), `reload_stage_end_tick` — конец текущей стадии, `reload_rounds_left` — сколько патронов ещё дозарядить. На завершении `Mid` переносится ровно один патрон (xray `AddCartridge(1)`), когда патроны кончились или магазин полон — переход в `End`, по завершении `End` — `Reloaded`. События: `ReloadStarted`, `ReloadStage { stage, reload_end_tick }` на каждом переходе (включая стартовый `Start`), `Reloaded`. Выстрел в `Mid` — прерывание (`FireDecision::Interrupted`): докладывается текущий патрон, стадия сразу `End` (`reload_end_tick = tick + reload_end_ticks`), без отказа/КД/RNG (xray `CWeaponShotgun::Action`: `AddCartridge(1); m_sub_state = eSubstateReloadEnd`). Выстрел в `Start`/`End` — `Rejected(Reloading)`. `ShotCommand::cancel_reload` / `WorldSim::queue_cancel_reload` — отмена перезарядки (смена/убирание оружия): таймер и стадия сбрасываются, уже дозаряженные патроны остаются в магазине, клин остаётся, событие `ReloadCancelled { stage, magazine, reserve }`, счётчик `ShotStats::reloads_cancelled`. Пропущенные тики догоняются в одном `advance_reloads` по расписанию стадий (без дрейфа; лимит 1024 перехода на стрелка за вызов). При `tri_state_reload = false` (по умолчанию) — прежняя одностадийная перезарядка `reload_ticks` (стадия `Mid`, события `ReloadStarted` -> `Reloaded`), существующий тест и API не менялись.
- **Разброс и отдача**: два вытягивания SplitMix64 на выстрел (азимут и радиус в касательном диске радиуса `tan(cone)`), конус = `spread_deg * множитель_износа + recoil_deg`; из них же формируется 32-битный FX-сид (`BulletRecord::seed`, `ShotEvent::ShotFired::seed`). Поток RNG — per-shooter SplitMix64 (тот же генератор, что у агентов), состояние (`Shooter::rng`) сериализуется.
- **Хитскан**: один `PhysicsWorld::cast_ray_excluding(origin, direction, range, None, exclude)` — тот же рейкаст, что у боя/LOS (`combat.rs`); исключается только капсула стрелка. Попадание в капсулу персонажа → индекс агента (`BulletKind::ActorHit`), статическая геометрия → `LevelImpact`, ничего в пределах дальности → `Miss` (конец луча `origin + dir * range`). Мёртвый агент сохраняет капсулу: пуля останавливается, урона нет. **Особенность бэкенда:** капсулы персонажей попадают в broad-phase BVH на первом `physics.step` (конец первого тика), поэтому команда, обработанная на тике 0 (до первого шага физики), может попасть только в статику; в игровом цикле выстрелы идут после первых тиков.
- **Урон**: только через существующий путь здоровья/боя (`combat_set_hp` / `combat_on_damaged` / `combat_kill`): с `--combat` и стрелком-агентом работает полная боевая реакция (раскрытие атакующего, паника, оповещение отряда, смерть), иначе — минимальный авторитетный путь как у `apply_net_damage` (`hp`, `last_attacker`, смерть). Логика здоровья не дублируется; урон выстрела умножается на множитель износа (`damage_condition_factor`, по умолчанию 1.0). Счётчики тика (`shots`, `hits`, `damage_total`, `kills`, `deaths`) пополняются как у боя.
- **Записи пуль**: кольцевой пул на `SHOT_BULLET_POOL = 256` записей (`BulletRecord`: id, tick, shooter, origin, end, kind, seed, target, damage), вытесняется самая старая (`ShotStats::bullets_evicted`). `ShotManager::bullets()` — от старой к новой, `latest_bullet()` — последняя.
- **События**: `ShotEvent` — `ShotFired`, `BulletImpact`, `Damage`, `ReloadStarted`, `Reloaded`, `DryFire`, `Rejected`, `Misfire`, `Jammed`, `ReloadStage`, `ReloadCancelled`, `JamCleared`, `ConditionChanged`; очередь ограничена `SHOT_EVENT_CAP = 4096` (переполнение — `events_dropped`), забирается `WorldSim::shot_events()` / `drain_shot_events_into(&mut Vec)` / `clear_shot_events()`.
- **Статистика**: `ShotStats` (`commands`, `processed`, `shots`, `hits`, `misses`, `level_impacts`, `damage_total`, `kills`, `dry_fires`, `reloads_started`, `reloads_done`, `rejected`, `cooldown_rejects`, `bullets_evicted`, `events_dropped`, `queue_dropped`, `phase_ticks`, `phase_ns_sum`; новое: `misfires`, `jam_clicks`, `jams_cleared`, `reloads_cancelled`, `reload_stages`, `repairs`, `condition_restored`), сводка — `WorldSim::shot_summary()` (`ShotSummary`, среднее время фазы в мкс). Чтение состояния: `ShotManager::{condition, is_jammed, misfire_probability, reload_stage}`.
- **Снапшот**: аддитивная **опциональная секция 8 `Shots`** (`SECTION_SHOTS`), пишется только если менеджер использовался (`ShotManager::dirty()`): **версия 2**, hz, стрелки (id/peer/actor, магазин, запас, конфиг оружия, RNG, `next_fire_tick`, `reload_end_tick`, отдача, счётчики + износ/клин/стадии перезарядки и новые параметры конфига), `next_bullet_id`, `ShotStats` (включая новые счётчики). Мир без команд стрельбы сохраняет прежние 7 секций (тест `snapshot_header_and_sections_are_well_formed` не менялся), старые `GWESNAP` v2 без секции 8 читаются (менеджер сбрасывается в пустое состояние), **payload версии 1** (снапшот прошлой сборки) читается с дефолтами (condition 1.0, клин false, одностадийная перезарядка, дефолтные параметры износа/осечек/стадий, новые счётчики 0); снапшоты версии 2 старые сборки не прочтут. Восстановление валидирует: condition конечна и в `0..=1`, теги стадии/`repair_type` известны, наличие перезарядки согласовано со стадией, `reload_stage_end_tick <= reload_end_tick`, `reload_rounds_left <= magazine_cap`, `condition_restored` конечна; ошибки возвращаются как `Err(String)` без паник. Не сохраняются (как события Lua): транзиентные записи пуль, очередь команд и невыбранные события; счётчики `shots/hits/...` в `Counters`/`Combat` уже входят в соответствующие секции.
- **Детерминизм**: без часов, `thread_rng` и обхода HashMap; порядок — FIFO команд и индекс стрелка; все розыгрыши (разброс, осечка) из per-shooter SplitMix64. Два одинаковых прогона совпадают бит-в-бит (статистика, записи пуль, события, hp агентов, износ/клины/стадии), другая команда/сид — отличается.
- **Аллокации**: пул пуль выделен заранее (256 записей), буферы команд/событий переиспользуют ёмкость между тиками, выстрел/тик перезарядки не аллоцируют.
- **Тесты** (`crates/gwe-sim/src/shots/tests.rs` — 10 прежних; `tests_weapon.rs` — 9 новых: `default_config_has_no_wear_misfire_or_condition_effects`, `condition_wear_clamps_and_respects_use_condition`, `misfire_probability_matches_xray_formula`, `misfire_is_deterministic_by_seed_and_jams_the_weapon`, `zero_probability_misfire_keeps_the_rng_stream`, `condition_affects_dispersion_and_damage`, `repair_and_set_condition`, `weapon_core_is_zero_cost_without_commands`, `microbench_weapon_core_cost`; `tests_reload.rs` — 7 новых: `tri_state_reload_stages_and_events`, `tri_state_reload_catch_up_and_reserve_shortage`, `tri_state_reload_fire_interrupt_and_reject`, `reload_cancel_and_jam_clear`, `weapon_state_snapshot_roundtrip_and_v1_compat`, `snapshot_rejects_invalid_weapon_state`, `microbench_tri_state_reload_tick`; мир-тесты пропускаются без ассетов `D:\Games\GlobalWarRust`, как и остальные тесты `gwe-sim`). Итог: `cargo test --offline -p gwe-sim --lib` — **70 тестов** (54 прежних + 16 новых) зелёные; `cargo test --offline -p gwe-headless --lib` — 16 passed / 3 ignored (тяжёлые бенчи), без изменений; `cargo check --offline -p gwe-app` — компилируется без правок.
- **Замеры** (debug-профиль тестов, один прогон): менеджер без физики — 20 000 `resolve_fire` за 0.65 мс = **31–33 нс/выстрел** (дефолт) и **33 нс/выстрел** с включёнными износом и осечками (1730 заклиниваний на 20 000 выстрелов при condition 0.2, GW-числа); тик трёхстадийной перезарядки (30 патронов, `Mid` 1 тик) — **5 нс/тик** (69 тиков); полная фаза `sim/shots` с хитсканом — 8 выстрелов/тик × 100 тиков (800 пуль) = **2.3 мкс/тик** (285 нс/выстрел); весь тик мира с 16 агентами — 186 мкс/тик (зависит от фона машины).
- **Ограничения и что остаётся интегрировать**: ввод игрока → `queue_fire/queue_reload/queue_cancel_reload` в `gwe-app`; передача записей пуль в рендер (`gwe-render/src/bullet_fx.rs`: трассеры/вспышки/попадания по `origin/end/kind/seed`); звук выстрелов/попаданий/перезарядки/осечки/клика/клиринга (`snd_shoot`, `snd_reload`, `snd_reload_misfire`, `snd_empty`); сетевые интенты `Fire`/`Reload`/`CancelReload` и события (`gwe-net/src/intents.rs` `GameEvent` — протокол не менялся, `ShotEvent`/`BulletRecord` — источник для маппинга); Lua API (`gwe-lua-api` + `docs/lua_api.md` RU/EN) — не выставлялось, чтобы не менять публичный Lua API; оружие из конфигов (`WeaponDef`/`AmmoDef` реестров аддонов) — сейчас параметры задаются `ShotWeaponConfig` на стрелка (одно оружие/стрелок, без инстансов предметов и `ammo_class`); режимы очереди/авто из `fire_modes` (`condition_queue_shot_dec` сохранён, но не применяется); анимации/HUD стадий перезарядки (`anm_open`/`anm_add_cartridge`/`anm_close`, `anm_reload_misfire`) — тайминги стадий в ядре задаются тиками, не анимациями; устаревшая формула осечки `misfire_probability`/`misfire_condition_k`; ремонт как сервис торговли (цена/техник/`repair_type`-строки GW) — только политика и изменение condition в ядре.

### 13.1 Локальное оружие в приложении: `--weapon <section>` (первая волна)

**Где:** `crates/gwe-app/src/weapon_app/` (`mod.rs` — `WeaponApp`, ввод/события/FX/звук, `config.rs` — маппинг `ItemDef` → `ShotWeaponConfig` и выбор HUD-модели, `muzzle.rs` — кость `muzzle` / камерный фолбэк, `tests.rs` — 11 тестов), проводка в `main.rs` (`WindowedState::weapon`, обработка ввода до `end_frame`, вызов после `ViewModelApp::update` и в headless-цикле); аддитивный standalone-драйвер `ShotManager::step_standalone` в `crates/gwe-sim/src/shots/standalone.rs` (файл ≤ 800 строк, существующий путь `WorldSim` не менялся).

- **Флаги:** `--weapon <section>` (секция должна существовать в реестре предметов и быть оружием; иначе `error: --weapon: ...` и код выхода 2) и `--weapon-auto <N>` (тестовый/бенч-хук: синтетический выстрел каждые N тиков оружия с автоперезарядкой при пустом магазине; требует `--weapon`). Без `--weapon` `WeaponApp::from_flag` возвращает `None` до любой работы: `ShotManager` не создаётся, `Renderer::push_*`/`advance_bullet_fx` не вызываются, кадр бит-в-бит прежний.
- **Источник оружия (первая волна — только статы + визуал, без инвентаря/экипировки):** `ItemDef` берётся из уже загруженного `ItemRegistry` (`items_app`, перенесённого в `main.rs` до резолва HUD-модели). Маппинг в `ShotWeaponConfig` (60 Гц): `ammo_mag_size`/`mag_size` → `magazine_cap` (нет ключа — 30; явный 0 — ошибка), запас = `magazine * 3`, `hit_power` → `damage` (у большинства стволов GW ключа нет — `hit_power` живёт в патронах `k_hit`, которые `gwe-items` не парсит — поэтому дефолт `SHOT_DAMAGE = 20`), `rpm` → `interval_ticks = round(60 * 60 / rpm)` (дефолт 600 rpm → 6 тиков), остальные поля — дефолты `ShotWeaponConfig::new` (дальность 60 м, перезарядка 2 с = 120 тиков, разброс 0.6°, износ/осечки выкл.). `fire_modes` и `ammo_class` парсятся и печатаются в сводке, но не применяются (авто/очередь и выбор патронов — позже).
- **Проверенные секции (реальные конфиги `D:\Games\GlobalWarRust`):** `wpn_ak74_n` — damage 20, rpm 650 → 6 тиков, mag 30 / запас 90, модель `dynamics/weapons/wpn_bas/wpn_ak74_n/wpn_ak74_n_hud.ogf` (`visual` = `_world.ogf` → соседний `_hud.ogf` существует), `fire_modes [1, -1]`, `ammo_class [ammo_5.45x39_fmj, ammo_5.45x39_ap]`; `wpn_pm_bas` — mag 8 / запас 24, rpm 315 → 11 тиков, `.../wpn_pm_hud.ogf`; `wpn_m79` — `hit_power 0.95` → damage 0.95, mag 1 / запас 3, rpm 200 → 18 тиков, визуал `wpn_m79.ogf` без `_world` остаётся как есть.
- **Визуал:** `--viewmodel <ogf>` по-прежнему приоритетнее; без него берётся `visual` предмета, с тривиальной заменой `*_world.ogf` → `*_hud.ogf`, если файл установлен под `gamedata/meshes` (иначе сам `visual`). С `--weapon` флаги `--viewmodel-aim`/`--laser` разрешены и без явного `--viewmodel`. HUD-анимации перезарядки/стадий — вне волны.
- **Ввод и часы:** `Action::Fire` (edge `just_pressed`, один выстрел на нажатие; удержание/авто — позже) и `Action::Reload` ставятся командами `ShotCommand::fire/reload` в отдельный `ShotManager` (не в `WorldSim`, который есть только с `--sim`). Локальные часы 60 Гц (аккумулятор, до 4 тиков за кадр; на паузе `dt = 0`). Каждый тик — `ShotManager::step_standalone(physics, tick, exclude_character)` против физического мира приложения (`PlayerSystem::physics_world`: собственный мир игрока или общий мир `--sim`), исключая капсулу игрока. Хитскан — `PhysicsWorld::cast_ray_excluding` (как в `WorldSim::process_fire_command`): статика → `BulletKind::LevelImpact`, чужая капсула персонажа → `ActorHit` с `target: None` и **без урона** (своих агентов у standalone-менеджера нет), мимо → `Miss` на `origin + dir * range`. Записи пуль и события `ShotFired`/`BulletImpact`/`Reloaded`/`DryFire`/`Jammed`/`Rejected` — из общих конечных автоматов `gwe-sim`.
- **Эффекты и звук:** по `ShotFired` — вспышка `Renderer::push_muzzle_flash` в мировой позиции кости `muzzle` HUD-модели (поиск по `muzzle`, затем `wpn_muzzle`; фолбэк — камерное смещение `origin + forward*0.45 + right*0.12 - up*0.12` от луча прицела) и звук `shot` через `AudioApp::play_weapon_shot` (пространственный, громкость 0.9); по `BulletImpact` — трассер `Renderer::push_tracer` от дульной точки до попадания/конца дальности и `Renderer::push_bullet_impact` в точке попадания (нормаль — приближение `-direction`; для `ActorHit` — `ImpactKind::Sparks`, для `Miss` — без импакта). Возраст FX продвигается `Renderer::advance_bullet_fx(dt)` только при активном `--weapon`. Динамических источников света нет. Клики перезарядки/пустого/клина используют роли банка `weapon_empty` / `weapon_reload`, если они есть; в текущем банке их нет — события пропускаются с одной INFO-строкой на роль (в `audio_app` добавлены `play_weapon_shot`/`play_click`/`has_sound`).
- **Ограничения волны:** только одиночный выстрел на нажатие (`fire_modes` разобраны, авто/очередь и `condition_queue_shot_dec` позже); нет HUD-анимаций перезарядки/стадий; нет инвентаря/экипировки и запаса из конфига (`startup_ammo` не читается — запас = 3 магазина); NPC/декоративные цели не поражаются (декоративные NPC без физики, капсулы агентов `--sim` только останавливают пулю без урона); сетевые интенты и Lua API не подключены; состояние оружия не сохраняется в сейвы.
- **Тесты:** `weapon_app::tests::*` — 11 passed (маппинг `rpm`/реальных секций `wpn_ak74_n`/`wpn_pm_bas`/`wpn_m79`, валидация секций, нулевая работа без флага, выстрел/патроны/FX, перезарядка, хитскан по тестовому миру Rapier (статика/промах), `--weapon-auto`, фолбэк дула, кость `muzzle` реальной HUD-модели); `main.rs::tests::weapon_flags_parse_and_validate`; `cargo test --offline -p gwe-sim --lib` — 86 passed. Реальные прогоны и замеры — `docs/player.md`, §16.

## 14. Story id спавна: `[story_object]` и `m_story_id`

**Где:** `crates/gwe-alife/src/spawn.rs` (разбор состояния пакета спавна, поля `SpawnObject`), `crates/gwe-alife/src/story.rs` (`StoryIndex`, `StoryConflict`), `crates/gwe-alife/src/registry.rs` (`AlifeRegistries::register_spawn_story_objects`), тесты `crates/gwe-alife/tests/story_tests.rs`.

- **Формат** (сверен с `xray-16/src/xrServerEntities/xrServer_Object_Base.cpp` `CSE_Abstract::Spawn_Write`/`Spawn_Read` и `xrServer_Objects_ALife.cpp` `CSE_ALifeObject::STATE_Write`/`STATE_Read` в форке globalwar). После общего заголовка пакета (`M_SPAWN` … `flags`, при `M_SPAWN_VERSION` — `u16 version`) идут: `u16 game_type` (`version > 120`), `u16 script_server_object_version` (`> 69`), `u16 client_data_size` (`> 93`) + клиентские данные, `u16 m_tSpawnID` (`> 79`), `u16 state_size` (учитывает само поле) и блок состояния. Голова состояния `CSE_ALifeObject`: `u16 graph_id`, `f32 distance`, `u32 direct_control`, `u32 node_id`, `u32 flags`, Z-строка `m_ini_string` (спавн-ини объекта, `se_obj:spawn_ini()`), `u32 m_story_id`, `u32 m_spawn_story_id`. `0xFFFFFFFF` (`INVALID_STORY_ID`) = «стори-ида нет» → `None`. Хвост состояния после `m_spawn_story_id` не разбирается.
- **Версии:** разбирается только состояние `version > 111` (`STATE_SPAWN_STORY_ID_VERSION = 111`): в более старых версиях `Spawn_Read` читает дополнительные поля спавна до `state_size`, и раскладка другая. В контенте GlobalWar все 22 081 объекта `all.spawn` и все `level.spawn` имеют `version = 128`.
- **Не-ALife классы:** `graph_point` (`CSE_ALifeGraphPoint::STATE_Write`) пишет две Z-строки и 4 `u8` — голова `CSE_ALifeObject` там не читается; такие пакеты дают `None` во всех стори-полях (дополнительная проверка: прочитанная Z-строка ини пустая или начинается с `[`). Во всех 37 `level.spawn` GW это 6 342 объекта `graph_point`, ни у одного нет стори-ключа.
- **Строковые стори-иды GlobalWar** (`scripts/story_objects.script`, `check_spawn_ini_for_story_id`): в спавн-ини объекта секция `[story_object]`, её первая пригодная строка — `story_id = <имя>` либо «голое» `<имя>`; инлайн-комментарии `;` отбрасываются. Это `SpawnObject::story_name` (`story_name_from_spawn_ini`). Совпадает с правилом GW: при ключе `story_id` с непустым значением берётся значение, при другом ключе — сам ключ. Фолбэк GW на `system_ini():r_string_ex(section, "story_id")` здесь не читается (конфиги в `spawn.rs` не загружаются).
- **API `gwe-alife`:** `SpawnObject::{story_id, spawn_story_id, story_name}`; `SpawnFile::{story_objects, story_object, story_object_by_id}` (имя — ASCII-регистронезависимо); `StoryIndex::build(&SpawnFile)` — O(log n) поиск `by_name`/`by_id`/`by_spawn_story_id`, `object`/`numeric_object`, `name_count`/`id_count`/`spawn_story_id_count`/`object_count`, `names(file)`, `conflicts()` (при дубле ключа индексируется первый объект, дубль попадает в `StoryConflict { story, first_spawn_id, duplicate_spawn_id }`); константы `INVALID_STORY_ID`, `STORY_OBJECT_SECTION`, `STATE_STORY_ID_VERSION`, `STATE_SPAWN_STORY_ID_VERSION`; `story_name_from_spawn_ini(&str)`.
- **Реестр:** `AlifeRegistries::register_spawn_story_objects(&SpawnFile)` заводит именованные (`[story_object]`) стори-иды как builtin-записи `alife.story_objects` (провайдер `gwe-alife`, ключ в нижнем регистре, порядок — порядок файла, `StoryObjectKind::SmartTerrain` для секции `smart_terrain`, иначе `Other`). Числовые `m_story_id` строками не являются и в реестр не попадают (они остаются в `SpawnObject::story_id` и `StoryIndex`).
- **Реальные данные GW** (эталон `C:\Games\stalker\GW\GlobalWar\gamedata`, только чтение; тестовый корень `D:\Games\GlobalWarRust` — там же цифры для имеющихся уровней):
  - `all.spawn`: 22 081 объект, у всех состояние разобралось; **369** имён `[story_object]` (все уникальны: 276 `space_restrictor`, 62 `lights_hanging_lamp`, 10 `physic_object`, 9 `inventory_box`, 8 `door_lab_x8`, по 1 `zone_monolith`/`physic_destroyable_object`/`smart_terrain`/`fireball_electric_zone`), **18** числовых `m_story_id`, **0** `m_spawn_story_id`; у одного объекта есть и имя, и числовой ид → `story_objects()` = **386** объектов. Примеры: `spawn_id 736` → `mar_a3_sr_sleep_id` (`space_restrictor` `mar_a3_sr_sleep`), `752` → `mar_sr_level_changer_esc_south`, `777` → `mar_dvor_anomal_zone_spot`, числовой `235` → `spawn_id 1816` (`m_trader` `esc_m_trader`), `822` → `pri_hotel_door`. `StoryIndex`: 369 имён, 18 числовых, 386 объектов, конфликтов 0. В `AlifeRegistries` — 369 записей (368 `other`, 1 `smart_terrain`).
  - 37 файлов `level.spawn`: **381** именованный объект, **43** числовых ида, у **1** объекта оба ключа. `labx8` — 3 имени / 0 числовых, `factory` — 4 / 0, `fake_start` — 0 / 0, `l01_escape` — 15 / 8, `zaton` — 23 / 0. Тестовый корень `D:` содержит только `factory`, `fake_start`, `labx8` (7 имён, 0 числовых); итоги по 37 уровням проверяются, только если в корне есть все файлы.
- **Тесты:** `story_tests.rs` — 12 тестов (9 синтетических пакетов: обе формы `[story_object]`, числовые иды и `INVALID_STORY_ID`, объект с двумя ключами, `graph_point`, старые версии, правила извлечения имени, `StoryIndex` с конфликтами, реестр; 3 по реальным данным: `all.spawn`, реестр, `level.spawn`). `cargo test --offline -p gwe-alife` — зелёный (все прежние наборы + 12 новых).
- **Производительность:** разбор стори-полей — чтение ограниченного префикса состояния без лишних аллокаций (строка имени — только если секция `[story_object]` есть); `StoryIndex::build` — один проход O(n log n) по отсортированным `BTreeMap`. Кадровый путь не затрагивается.
- **Ограничения:** фолбэк на `story_id` в конфигах (`system_ini():r_string_ex`) и динамические стори-иды (`axr_dynamic_spawn.dynamic_story_id`) — это Lua/рантайм, здесь не разбираются; состояния `version <= 111` и классы не из `CSE_ALifeObject` не разбираются; связка с Lua (`alife():story_object(id)`, `story_objects`-фасад) и с ALife-симуляцией/сейвами — отдельные волны (W1/W2 плана 50).
