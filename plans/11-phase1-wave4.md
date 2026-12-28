# 11. Фаза 1 (волна 4): навигация, анимации, симуляция 1000 NPC, зоны физики

> **Статус на 28.12.2026 — Реализовано** · [Сводка](README.md#status) · `becdfb2`
>
> Волна подтверждена кодом навигации `NavGraph`, анимацией OGF/OMF, симуляцией 1000 NPC и профилированием (`0b91b19`).
>
> **Границы реализации**
>
> Навигацию в самой симуляции и GPU-скиннинг подключили в 12, дорожку GPU в Tracy добавили позднее. Полная семантика каналов X-Ray вне объёма волны.
>
> Проверено по [`nav/graph.rs:324`](../crates/gwe-nav/src/graph.rs#L324), [`sim/sim.rs:3246`](../crates/gwe-sim/src/sim.rs#L3246).

**Дата:** 2026-12-24. Все крейты собраны, `cargo test --workspace` — **354 теста, 0 ошибок**; release-прогоны
на `D:\Games\GlobalWarRust` (Windows, Core Ultra 9 285K 24 потока, RTX 5070/Vulkan). Коммиты: `ceccc19`,
`f741f70`, `c1d24f4`, `49a714f`.

## 1. Навигация — `gwe-nav` (коммит `f741f70`)

- Полный парсер `level.ai` (заголовок `hdrNODES8` + вершины v8–v13, у GW v10; битстрим-ссылки, cover,
  plane, позиции по формулам X-Ray), пространственная CSR-сетка `nearest_node`, A* (детерминированный,
  лимиты `max_expansions`/`max_path_nodes`, маски), `find_paths_batch` (rayon, результаты совпадают с
  1-поточным), `SearchContext`, `nav_bench`.
- **factory** (223 370 узлов, файл 5.14 МБ): parse 2.4 мс + сетка 1.7 мс = 4.1 мс; `nearest_node` 0.21 мкс;
  A* 1000 случайных пар: решено 89.2 %, avg **1.97 мс/путь** (w=1.0; 0.93 мс при w=1.5, +7 % длины),
  expansions 35 885; батч 1→24 потока: **17.98× (75 % эфф., 7 667 путей/с)**; 10 000 запросов — 18.2×.
- **labx8** (6 781 узлов): 0.14 мс загрузка; A* 1000/1000, avg **101 мкс/путь**; батч 17.5× (172k путей/с).
- Ограничения: граф X-Ray направленный, 34 изолированных узла на factory (2.2 % пар несвязны, ещё 8.6 %
  упираются в лимит expansions); нет сглаживания пути/компонент связности; `SearchContext` 20 Б/узел на
  поток; nearest — 3D-евклид.

## 2. Анимации — `gwe-anim` (+ расширения `gwe-assets-xray`, коммит `49a714f`)

- `Skeleton::from_ogf`: кости/иерархия из имён, bind-локальные из `OGF_S_IKDATA` (парсинг IKDATA добавлен,
  `OgfBoneIk`), карта слотов `S_SMPARAMS` (исправлено чтение motion-меток `r_string` — раньше большие OMF
  не разбирались), глобальный bind/inv_bind, `topo_order`.
- `AnimationClip`: `from_omf`/`from_ogf_motions`/`from_motion_set`; декод ключей `CKeyQR`/`CKeyQT8`/
  `CKeyQT16` (raw + `rotation_key`/`translation_key`), клипы с треками/длительностью.
- Сэмплер: `sample_clip` (Loop/Clamp, slerp/lerp как `Dequantize` X-Ray), `blend` (кроссфейд),
  `compute_skin_matrices` (`skin = global * inv_bind`), 2-bone IK `solve_two_bone_ik` (+pole/weight; лимиты
  суставов IKDATA пока не применяются), `sample_skinning_batch` (rayon, бит-в-бит детерминирован).
- Реальные данные: `stalker_hero_1.ogf` (47 костей, bind IkData, 0 warnings), `stalker_animation.omf`
  (979 клипов; `norm_walk_rs_0` 0.9 с/47 треков), `disel_generator.ogf` (7 костей, 4 встроенных клипа).
- `anim_bench` (200 тел × 300 тиков, 47 костей, 2 клипа + blend + skinning): 1 поток 0.3165 мс/тик
  (1.58 мкс/тело-тик) → 8 потоков **0.0564 мс** → 24 потока 0.0479 мс; 1000 тел: 1 поток 1.48 мс → 24
  потока 0.16 мс (9.3×). Рекомендация: потоков ≈ min(cores, bodies/8) (на 24 потоках мелкая работа
  упирается в rayon-wakeup).
- Не сделано: правила смешивания каналов (`add`/`lerp`/`esmSyncPart`), кривые `CMotionDef`
  (accrue/falloff/power), >2 блендов, motion-marks/события, `addon_`-кости, root motion, LOD анимаций,
  лимиты IK.

## 3. Симуляция 1000 NPC — `gwe-headless` world sim (коммит `c1d24f4`)

Единый тик 60 Гц: ECS (`bevy_ecs`: Position/Velocity/Goal/Agent + `PhysCharacter`) + GOAP с бюджетом
(`gwe-ai::PlanBudget`: лимит планов/тик + временной бюджет + Tier-интервалы; `gwe-goap::sim::npc` — 7
действий/3 цели, 3.6 expansions/план) + физика `ControllerMode::Fast` + `move_characters_batch` на
реальном `level.cform` (Rapier trimesh). Спавн — walkable-точки (raycast вниз по cform). Зоны
`sim/tick`, `sim/sensors`, `sim/planning`, `sim/moves`, `sim/move_batch`, `sim/world_step`, `sim/commit`,
`ai/tick_batch`, `goap/plan_batch`, `goap/plan_step`, `phys/characters_batch`, `phys/step`, `phys/raycast`.

| Уровень / NPC | avg мс/тик | p95 | max | дамаг-разбивка (avg): move_batch / world_step / commit / sensors / planning | планы/тик (max) | grounded |
|---|---|---|---|---|---|---|
| factory 1000 | **1.34** | 1.67 | 3.40–3.8 | 0.585 / 0.403 / 0.181 / 0.093 / 0.065 | 10.5 (32) | 87.7 % |
| labx8 1000 | **1.29** | 1.63 | 3.78 | 0.559 / 0.403 / 0.149 / 0.076 / 0.067 | 10.5 (32) | 92.8 % |
| factory 2000 | 2.24 | 2.62 | 3.44 | 0.98 / 0.65 / 0.31 / 0.15 / 0.09 | 21.1 (32) | 86.9 % |

- Бюджет 60 Гц (16.67 мс): 1000 NPC = **7.7–8.2 %** (запас ~12×); для D9 (≥120 FPS = 8.33 мс/кадр)
  симуляция занимает ~16 % кадра. Узкое место — физика (72 % тика: batch 43 % + step 29 %); GOAP — 4.8 %.
- Детерминизм: 1 поток = 6.03 мс/тик, счётчики совпали с 24 потоками.
- Загрузка: factory — cform parse 23 мс, `add_body` trimesh 873 мс (разово), spawn 156 мс; labx8 — 54 мс
  trimesh, spawn 545 мс (ограничение проб на маленьком AABB).
- Ограничения: навигация ещё не подключена (прямые точки 4–14 м, обход только скольжением контроллера;
  stuck 791/300 тиков на factory), сенсоры/бой синтетические (3 % «враг», 1 % «ранение»), LOD-тиры в
  world sim не задействованы (все Full), игрок/Full-контроллер не моделируются.

## 4. Профилирование физики (коммит `ceccc19`)

- Зоны `phys/build_trimesh`, `phys/step`, `phys/character_move`, `phys/characters_batch`, `phys/raycast`,
  `phys/overlap` в `gwe-physics-rapier`; `level_bench` получил `--profile/--metrics-out`; `gwe-profiler` —
  `plot`/`message`/`gpu_plot` под feature `tracy` (Tracy plots/messages через `tracy-client 0.17.6`).
- labx8 200 NPC batch-fast: `level_bench/step` 2.89 мс, `phys/characters_batch` 0.54, `phys/raycast`
  1.1 мкс/луч, `phys/step` 0.10; `--profile off` — без деградации, `metrics` +2.2 % (пер-лучевая зона).
- Tracy GPU-зон в 0.17.6 нет (заменено `gpu_plot`); в `gwe-render` можно заменить `record_gpu_pass` на
  `gpu_plot` (не сделано — вне зоны агента).

## 5. Следующие шаги (волна 5)

1. **Навигация в симуляции:** заменить прямые цели `sim` на `gwe-nav` (A* по `level.ai`, лимиты/батч),
   стиринг по узлам пути, валидация nearest по высоте; замер: 1000 NPC × A* с бюджетом/кэшем путей.
2. **Анимации в рендере:** скиннинг NPC в `gwe-render` (GPU/CPU), показ нескольких `stalker_hero`
   моделей с `.omf`-клипами из `--root`, обновление `WorldMesh`/палитры костей; зоны/GPU-метки.
3. **Материалы/лайтмапы X-Ray:** таблица шейдеров `level`, `lmap#*.dds`, detail/bump — переход от одного
   материала к реальным; материалы из `.thm`/`.ltx`.
4. **ALife вариант A + скрипты v0:** `smart_terrain` LTX, отряды, `level.game` переходы, оффлайн-тики;
   LuaJIT API v0 (события симуляции → Lua, команды обратно, hot-reload).
5. **Платформы/CI:** GitHub remote + матрица win/linux/mac (как в xray-16), прогон Linux на Acer Swift 5.
