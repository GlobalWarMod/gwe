# 12. Фаза 1 (волна 5): навигация в симуляции, GPU-скиннинг NPC, ALife, материалы, Lua API v0

> **Статус на 28.12.2026 — Реализовано** · [Сводка](README.md#status) · `becdfb2`
>
> Введены `AlifeWorld`, навигация симуляции, GPU-скиннинг, материалы и `LuaApi` (`556835a`).
>
> **Границы реализации**
>
> Индивидуальный офлайн-инвентарь и экономика не входили в вариант A. Последующее развитие мира учитывают 65 и 101.
>
> Проверено по [`alife/sim.rs:632`](../crates/gwe-alife/src/sim.rs#L632), [`render/renderer.rs:5666`](../crates/gwe-render/src/renderer.rs#L5666).

**Дата:** 2026-12-24. `cargo test --workspace` — **411 тестов, 0 ошибок**; release-прогоны на
`D:\Games\GlobalWarRust` (Windows, Core Ultra 9 285K 24 потока, RTX 5070/Vulkan). Коммиты: `2c5963b`,
`8e2b47e`, `9582032`, `101af32`, `d94d272` (+ `e18d2f7` — заготовки крейтов).

## 1. Навигация в симуляции 1000 NPC (коммит `d94d272`)

`WorldSim` (`gwe-headless`) грузит `levels/<level>/level.ai` в `NavGraph`, выбирает цели по узлам графа
(`nearest_node` + кольцо 5–16 м, фильтр этажа), запрашивает пути батчем с бюджетом
(`--nav-budget 32` путей/тик, `--nav-budget-us 500` мкс; лимиты A*: expansions 15 000, узлов 512,
weight 1.5), ведёт агента по узлам пути (радиус 0.9 м, плавный поворот 12 рад/с), при блокировке
перевыбирает цель (до 3 попыток), иначе straight-line фолбэк. Флаги: `--nav-budget`, `--nav-budget-us`,
`--no-nav`. Зоны: `sim/load_nav`, `sim/nav_request`, `sim/nav_paths`, `sim/nav_follow` (+ прежние).

| Уровень / NPC | avg мс/тик | p95 | nav_paths (avg) | stuck | grounded | reached≥1 | A* (wall) |
|---|---|---|---|---|---|---|---|
| factory 1000 (волна 4: 1.34–1.42 / p95 1.67 / stuck 791 / grounded 87.7 % / reached 660) | **1.45–1.46** | 2.38 | 0.20 мс | **12** | **96.1 %** | **744** | 22 мкс/запрос |
| factory `--no-nav` | 1.40 | 1.71 | — | 610 | 89.0 % | 721 | — |
| labx8 1000 (волна 4: 1.29 / stuck 430, grounded 92.8 %) | **1.37** | 1.66 | 0.13 мс | **46** | 81.4 % (`--no-nav` 93.8 %) | 600 | 16 мкс/запрос |
| factory 2000 | 2.55 | 3.65 | 0.33 мс | 18 | 96.9 % | 1475 | 19 мкс/запрос |

- Бюджет 60 Гц: 1000 NPC factory = **8.7 %** (запас 11.5×); p95 14.7 % (редкие пики), max 37 % (старт).
  Физика — по-прежнему узкое место (move_batch 0.52 + world_step 0.44 ≈ 66 % тика); навигация ~0.24 мс/тик.
- Детерминизм: при `--nav-budget-us 0 --plan-budget-us 0` счётчики 1 потока совпадают с 24 (4.4–5.5 мс/тик
  на 1 потоке); с time-бюджетами счётчики могут плавать.
- Ограничения: на labx8 grounded упал (маршруты графа через вертикальные переходы, steep>0.8 м у 10.9 %
  путей); батч-параллелизм A* при спросе ~9 запросов/тик не проявляется (латентность одного A*);
  пожелания к `gwe-nav`: выбор узла в кольце, фильтр этажа в `nearest_node`, признак проходимости линка.

## 2. GPU-скиннинг NPC в рендере (коммит `101af32`)

- `gwe-app`: загрузка `stalker_hero_1.ogf` (47 костей, 2 части: 2L stride 64 → 3232 верт., 3L stride 70 →
  818 верт.; всего 4050 вершин/15192 индекса/5064 треуг.) и клипов из `stalker_animation.omf`
  (`cl_idle_1`, `cl_run_back_0` — по 0.9 с/47 треков); `--npcs N` (деф. 6) — размещение кольцом вокруг
  фокуса камеры на поверхности уровня, разные фазы, cross-fade idle↔run, тон-вариации. Загрузка модели
  22.1 мс (клипы 17.2, меш 0.3).
- Раскладка скелетных вершин X-Ray (из `Bone.hpp`): `2L` = u16 m0,m1 + P,N,T,B + w + uv (веса [1-w,w]),
  `3L` = m[3] + P,N,T,B + w[2] + uv ([w0,w1,1-w0-w1]), `4L` = m[4]+w[3], `1L` = жёстко 1 кость, `NL` —
  кость 0.
- `gwe-rhi`: `BufferUsage::STORAGE`, `BindingResource::StorageBuffer` (read-only storage в вершинном
  шейдере); `gwe-render`: `SkinnedMesh/SkinnedVertex/SkinnedInstance` (палитра — storage buffer,
  до 256 костей/инстанс), `Renderer::set_skinned_mesh/set_skinned_instances/clear_skinned/skinned_stats`,
  WGSL-скиннинг до 4 влияний; NPC рисуются в Scene-пассе после world-меша.
- labx8, 8 NPC, 30 кадров: avg frame CPU **0.519 мс** (NPC-подготовка 0.206: sample 0.137 + palette
  upload 0.069), ~1116 FPS headless; GPU Scene 0.557 мс против 0.582 без NPC (в пределах шума); скриншот
  1280×720 — 40 464 цвета, non_clear 40.1 %; NPC видимы (diff 1169 пикс. на labx8, 35 455 на test-scene).
- Ограничения: текстур персонажей (`act/*`) в тестовом корне нет (текстура уровня + tint); нет
  X-Ray blend-правил/motion-marks; физики/пола нет (посадка эвристикой по вершинам), лимит 256 костей;
  per-instance bind groups (без instancing); storage-buffer в vertex stage — не для GL-подобных бэкендов.

## 3. ALife вариант A — `gwe-alife` (коммит `9582032`)

- **Поправка формата:** `levels/<level>/level.game` — НЕ game graph (это чанки путей патрулей: factory 536,
  labx8 100). Полный `CGameGraph` — в `spawns/all.spawn` чанк 4: **5 999 вершин, 14 833 ребра, 35 уровней**
  (читается с диска ~343 КБ); уровни game graph: labx8 — id 31 (41 вершина/84 ребра), factory в game graph
  отсутствует.
- Распарсено: `level.spawn` (factory 358 объектов/14 секций/16 `smart_terrain`/104 `graph_point`; labx8 —
  367/80/3/41, позиции 41/41 совпали с game graph); `all.spawn` (22 081 объект, 239 секций, 569
  `smart_terrain`, ~6.7 мс); 575 LTX смарт-террейнов (`configs/scripts/*/smart`), 569 имён совпали со
  спавном; `squad_descr.ltx` — 1 408 шаблонов, 48 фракций.
- `AlifeWorld`: отряды (Squad: состав/фракция/скорость/цель/путь по графу/прогресс/dwell/online), выбор
  цели по Dijkstra + свободной ёмкости (резервирование), движение по рёбрам с интерполяцией, занятие/
  освобождение, онлайн-пузырь (`update_online`), детерминизм, нулевые аллокации в установившемся тике.
  Зоны `alife/tick`, `alife/select`, `alife/online`; API `LevelDataset::load(&AssetRoot, level)` → `graph`,
  `smart_terrains`, `spawn`, `patrol_paths`, `squad_defs`.
- Бенч `alife_bench` (200 отрядов = 1 200 агентов, 300 тиков, dt=1 с): factory — **0.031 мс/тик**
  (0.026 мс/1000 агентов), загрузка 5.6 мс + all.spawn 8.2 мс; labx8 — 0.006 мс/тик; 0 over capacity.
- Ограничения (осознанно для варианта A): нет индивидуальных NPC/инвентаря/экономики/торговли/заданий
  оффлайн, скриптовых схем смарт-террейнов, отношений фракций/боя; в factory 16 spawn-only террейнов и
  синтетический локальный граф (kNN по `graph_point`) — для бенча добавляются синтетические террейны.

## 4. Материалы и лайтмапы X-Ray (коммит `2c5963b`)

- `LevelShader{name, texture, ...}`, `LevelFile::shader(id)`, `LevelFile::material_groups()`
  (`MaterialGroup{ranges с vb/ib/vbase/vcount/ibase/icount}`, сортировка детерминирована),
  `LevelTextures::scan` (lmaps/LOD/build_details/стат-файл, только заголовки DDS), `MaterialResolver`
  (резолв имён текстур в `.dds`/`.thm` через `AssetRoot`), `gwe-asset-dump` — секция `=== Materials ===`.
- factory: 1022 шейдера (1021 непустой, 17 имён, 496 текстур), 1019 групп, покрыто 12 038 визуалов /
  35.58М индексов; 163/495 DDS резолвится в тестовом корне (не скопированы prop/trees/veh и др.);
  lmap-ссылки 58/58 найдены; lmaps 60 файлов (30 секторов×2) 60.01 МиБ, DXT5 1024×1024; плюс
  `level_lods.dds`/`level_lods_nm.dds` 2048² DXT5, `build_details.dds` 1024² DXT3.
- labx8: 155 шейдеров, 113 текстур (52 DDS/THM в корне), 152 группы, 4 lmap (4 МиБ).
- Готово для интеграции в рендер (волна 6): группы визуалов с диапазонами VB/IB → батчи по материалам;
  lmap — вторая текстура списка шейдера (`default/tex, lmap#S_1, lmap#S_2`), файлы в `$level$`.

## 5. Lua API v0 — `gwe-lua-api` (коммит `8e2b47e`)

- Одна VM LuaJIT (sandbox Standard, JIT; лимиты по желанию — тогда интерпретатор); `LuaApi::open(root,
  config)`, `load_module_vfs(name, "scripts/<mod>/main.lua")`, `reload_module_vfs` (rollback при ошибке),
  `unload_module`; события мир→Lua: `GweEvent::{GoalReached, EntityMoved, Damage, SimTick}` → `EventBatch` →
  `tick()/dispatch` (таблица `{name, subject, int, number, text}`); команды Lua→мир:
  `GweCommand::{MoveTo, SetGoal, Log, SetTimer}` через `gwe.command(...)`, `take_commands()`;
  read-only `WorldView` (`gwe.entity_pos`); хелперы `gwe.log/time/tick/on/off/vector/entity/version`,
  Lua-классы, userdata `Vector`/`Entity`; зоны `lua_api/emit_batch|dispatch|commands|reload`.
- Демо/бенч `lua_api_demo` (300 тиков): 100 событий/тик — 0.15 мс/тик; 200 — 0.28–0.31 мс/тик
  (наш прогон: tick total avg 0.314 мс, dispatch 0.300, emit 0.011); 1000 — ~0.84 мс/тик (1.18 млн
  событий/с, 324 тыс. команд/с); hot-reload ~0.12–0.28 мс; загрузка модуля из VFS ~0.2 мс.
- Рекомендация: событиями слать `goal_reached`/`damage`/`sim_tick` (позиции — из `WorldView`), бюджет
  100–300 событий/тик; `DrainBudget` не сбрасывает недоставленные (pending копится) — держать бюджет ≥
  потока событий. Ограничения: Lua не пишет мир напрямую (только команды), одна VM, `Entity` id u32.

## 6. Следующие шаги (волна 6)

1. **Материалы в рендере:** использовать `material_groups()` + `LevelShader` + DDS (и lmap, где применимо)
   — батчи по материалам вместо одного меша/текстуры; первые шаги к настоящему виду уровней.
2. **Единый мир: sim + ALife + Lua:** в `gwe-headless`/`gwe-app` соединить WorldSim (онлайн NPC),
   `gwe-alife` (оффлайн-отряды/террейны) и `gwe-lua-api` (события `goal_reached`/`damage`/`sim_tick` →
   Lua-моды, команды обратно); регистрация GOAP-действий/целей из Lua в нативные дескрипторы.
3. **Играбельный каркас:** окно с камерой от первого лица (WASD/мышь), рендер sim-NPC (скиннинг уже есть),
   HUD-минимум/UI на XML GW, загрузка уровня `--level`, выбор `--root`.
4. **Платформы/CI:** GitHub remote + CI-матрица (win/linux/mac как в xray-16), проверка сборки на
   Acer Swift 5 (Arch) позже.
