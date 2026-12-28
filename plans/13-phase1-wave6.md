# 13. Фаза 1 (волна 6): материалы в рендере, единый мир (ALife+Lua), `gwe-ui` v0, ввод платформы

> **Статус на 28.12.2026 — Реализовано** · [Сводка](README.md#status) · `becdfb2`
>
> `set_world_batches`, связка WorldSim, ALife и Lua, импорт старого UI и платформенный ввод реализованы (`c4cf4cc`).
>
> **Границы реализации**
>
> Карты освещения и событие урона добавлены в 26 и 22. Ограничения UI v0 относятся к исходному импортёру.
>
> Проверено по [`render/renderer.rs:4362`](../crates/gwe-render/src/renderer.rs#L4362), [`app/ui_lua_app.rs`](../crates/gwe-app/src/ui_lua_app.rs).

**Дата:** 2026-12-24. `cargo test --workspace` — **446 тестов, 0 ошибок** (было 411); release-прогоны на
`D:\Games\GlobalWarRust` (Windows, Core Ultra 9 285K 24 потока, RTX 5070/Vulkan).

## 1. Материальные батчи в рендере (`gwe-render`, `gwe-app`)

- `gwe-render`: `MaterialBatch { index_start, index_count, texture }`; `Renderer::set_world_batches(mesh,
  textures, batches)` (старый `set_world` — обёртка), `WORLD_WGSL` с group 0 = per-view uniform, group 1 =
  текстура+сэмплер; один bind group на текстуру, один draw-call на батч; `WorldStats {textures, batches}`,
  `FrameReport::draw_calls`, `RenderStats::avg_draw_calls`.
- `gwe-app/src/level.rs`: материал = базовая текстура шейдерной записи `LevelFile::shader(id)`
  (`material_groups()`/`LevelShader`/`MaterialResolver`), DDS декодируются в RGBA8, ненайденные материалы
  сливаются в один батч с 8×8 серой заглушкой; число индексов совпадает с однотекстурным путём
  (factory 16 666 698 = 16 666 698, labx8 1 112 535 = 1 112 535).

| Метрика (30 кадров, 1280×720, headless) | factory до | factory после | labx8 до | labx8 после |
|---|---|---|---|---|
| батчи / текстуры мира | 1 / 1 | **160 / 160** (159 DDS, 167.2 МБ: BC1×137, BC2×4, BC3×18) | 1 / 1 | **50 / 50** (49 DDS, 45.7 МБ: BC1×38, BC3×11) |
| загрузка уровня CPU | 221 мс | 476 мс (материалы 232.5: резолв+декод+upload) | ~20 мс | 66 мс (43.4 мс текстуры) |
| GPU upload | 74 мс | 106 мс | 5.6 мс | 14–15 мс |
| avg draw calls/кадр | 54.5 | 452 | 54.5 | 182 |
| frame CPU (NPC 6/8) | 0.51–0.85 мс | 0.83–1.00 мс | 0.40–0.50 мс | 0.48–0.61 мс |
| FPS headless | 305–318 | 257–263 | 1258–1296 | 1075–1234 |
| GPU Scene Primary | 1.53 мс | 1.92 мс | 0.566 мс | 0.586 мс |
| скриншот: цветов / non-clear | 37 434 / 57.9 % | 27 784 / 58.1 % | 39 809 / 40.1 % | **74 034** / 40.2 % |

- В тестовом корне отсутствуют 332 из 491 материала factory (61 из 110 labx8) — рисуются серой заглушкой:
  на factory это заметная доля геометрии (mean RGB 47 → 84, меньше уникальных цветов), на labx8 с
  текстурами наоборот (цветов почти вдвое больше). Скриншоты: `verify_w6_factory.png`, `verify_w6_labx8.png`
  (scratch), `w6_labx8_npcs8.png`, `w6_test_scene.png`.
- Ограничения: **лайтмапы не сделаны** — в `level.geom` factory/labx8 есть только `TEXCOORD0` (второго UV под
  lmap нет), а `LevelVisual` не хранит принадлежность сектору; бленд-режимы X-Ray (аддитивные/прозрачные
  шейдеры) не разбираются (все батчи — один `world_pipeline`, Replace, двусторонний); THM-параметры
  (бамп/детал/спекуляр), TANGENT/BINORMAL/COLOR0 не используются; нет мипов (только первый мип в RGBA8,
  отсюда 167 МБ и рост GPU Scene на factory); декод текстур последовательный (~230 мс).

## 2. Единый мир: WorldSim + ALife + Lua (`gwe-headless`)

- Флаги: `--alife`, `--alife-squads N` (подразумевает `--alife`), `--alife-rate <тиков>` (деф. 60 = 1 Гц),
  `--lua <модуль>` (VFS `scripts/<mod>/main.lua`), `--lua-events <бюджет/тик>` (деф. 200),
  `--lua-tick-interval <тиков>` (деф. 60). Новые модули `alife_bridge.rs`, `lua_bridge.rs`; фазы
  `step_alife` / `run_lua_step` в `WorldSim::tick`; образец мода `samples/mods/gwe_demo/main.lua`
  (копия в `D:\Games\GlobalWarRust\gamedata\scripts\gwe_demo\main.lua`).
- ALife → мир: онлайн-пузырь (центр = центроид агентов, радиус 120 м) метит до 8 агентов на отряд
  (`AgentSim.squad`), представителю отряда ставится цель движения к позиции отряда через `NavGraph`
  (≤64 приказа/шаг, повтор без смещения >2 м пропускается).
- Lua → мир: `goal_reached` (из `step_brain`), `sim_tick`, `timer`; команды `MoveTo`/`SetGoal`/`Log`/
  `SetTimer` применяются в конце тика с лимитом команд/тик = `lua_events.max(1)`; `SetGoal` — `patrol`/
  `combat`/`heal`; таймеры хостовые (событие `timer`), `SetTimer` в `gwe-lua-api` не реализован.

| Конфиг (1000 NPC, 1200 тиков, 60 Гц) | avg / p95 / max мс/тик | % бюджета | alife | lua | события / команды Lua |
|---|---|---|---|---|---|
| factory baseline | 1.259 / 1.992 / 8.479 | 7.6 % | – | – | – |
| factory `--alife --alife-squads 200` | 1.301 / 2.361 / 7.504 | 7.8 % | 21 шаг, 0.045 мс/шаг (max 0.69); онлайн 91 отряд / 564 агента, 1344 приказа | – | – |
| factory `--lua gwe_demo --lua-events 200` | 1.269 / 2.003 / 9.940 | 7.6 % | – | 0.042 мс/тик | 4997 / 15 |
| **factory всё вместе** | **1.413–1.454** / 2.604 / 7.604 | **8.5–8.7 %** | то же (0.001 мс/тик) | 0.045 мс/тик | 4672 / 15 |
| **labx8 всё вместе** | **1.339** / 1.590 / 4.788 | **8.0 %** | 0.012 мс/шаг, онлайн 0 на конец (switches 400) | 0.044 мс/тик | 3172 / 15 |

- Цена ALife+Lua: ≈ +0.04 мс Lua, +0.04 мс ALife и ~+0.1 мс в навигации (больше reroute/недостижимых
  целей от приказов ALife), суммарно ~9 % бюджета 60 Гц, запас 11.6×. 5 новых тестов (команды Lua меняют
  цель, таймеры доставляют `timer`, образец мода, привязка отрядов, детерминизм ALife+WorldSim).
- Ограничения: события `damage` не шлётся (в симе только синтетические раны в `sensors`, нет реального
  урона/инвентаря/экономики); `combat`-цель без факта `alert` остаётся без плана; спавна/деспавна тел по
  пузырю нет — пузырь метит существующих агентов; отряды синтетические (как в `alife_bench`), онлайн-центр —
  центроид агентов, а не игрок; на labx8 к концу прогона пузырь пуст (дрейф координат, switches 400);
  один Lua-VM/модуль, без hot-reload в рантайме, при `--lua-events 0` события не шлются.

## 3. `gwe-ui` v0 — UI XML GW, локализация, TTF-атлас, draw list (`gwe-ui`)

- Крейт CPU-only (без wgpu), зависимости: `quick-xml 0.41`, `ab_glyph 0.2` (ttf-parser), `png 0.18`.
  Модули: `encoding` (UTF-8/CP1251), `xml` (`UiDocument`, `#include`, фрагменты >1 корня, unknowns →
  warnings), `ltx`, `fonts` (`FontBook`/`fonts.ltx`, формула px X-Ray), `strings` (`StringTable`, fallback
  `rus`→`eng`), `textures` (`textures_descr`, `ColorDefs`), `layout` (`UiResources`, `UiDocument::layout`),
  `atlas` (`TextShaper`, страницы 1024², кэш глифов), `draw` (`UiDrawList {Vertex{pos,uv,color}, indices,
  TextureBatch, TextBatch}`), `bin/ui_bench`.
- XML: **266/266 файлов `configs/ui` без ошибок** (25 908 узлов, 124 warnings — неинтерпретируемые атрибуты
  `point_x/point_y`, `spot`, `location_level`, …; 264 utf-8, 2 utf-8-bom; CP1251 поддержан и протестирован).
- Локализация: `rus` — 309 файлов, 24 693 id; fallback `eng` добавил 31 id. `fonts.ltx` — 197 секций,
  201 деф., все 136 имён шрифтов из XML найдены; 121 пара (family, px) на 1080p.
- Атлас: прогрев 173 символов — 50.4 мс, 20 486 глифов, 5 страниц 1024² (20.0 MiB RGBA8); дамп
  `w6_ui_atlas.png`.
- Раскладка 9 экранов под 1280×720: 369 квадов / 239 текстов / 14 904 вершин / 22 356 индексов, 230
  текстурных + 107 текстовых батчей, layout **1.02 мс** + draw **1.42 мс**; 1920×1080 — те же вершины,
  230 + 9 батчей, layout 0.39 + draw 0.62 мс; все 199 layout-документов — 5.51 мс (156 непустых, 88
  warnings). Дамп `w6_ui_layout.json`. Главное меню `gw_main_tiles` — 316 вершин/54 глифа; HUD
  `maingame_16` — 512 вершин; `ui_mm_opt` — 3 796 вершин/914 глифов.
- 17 тестов (2 unit + 15 интеграционных, фикстура `tests/fixtures/DroidSans.ttf` 190 КБ, Apache-2.0) на
  реальных данных `D:\Games\GlobalWarRust` не пропускаются.
- Ограничения v0: содержимое `list`/`scroll`/`tab`/`edit` не рендерится (фон + warning), runtime-текст
  пустых `<text>` и скриптовых `<btn name caption>` пуст (`ui_mm_main` даёт 0 текстов), анимации
  (`light_anim`, `xform_anim`, `heading`), `custompress_action`/акселераторы, состояния кнопок (берётся
  `texture` либо `texture_e`), клиппинг/scissor/повороты не поддержаны; DDS UI-текстур в тестовой копии нет
  (UV оценены по дескрипторам, чтение DDS-заголовка готово); `anchor/left/right/top/bottom` в файлах GW
  отсутствуют; атлас без отдельной страницы на размер шрифта (добор глифов после 1080p фрагментирует
  страницы на 720p).

## 4. Ввод платформы для вида от первого лица (`gwe-platform`, `gwe-platform-winit`)

- `Key`: 97 именованных вариантов + `Digit(0..=9)` (всего 107 ключей, `Key::all()`), layout-independent
  (`winit::KeyCode`); `MouseButton` += `Back`/`Forward`; `InputEvent` += `MouseDelta {dx, dy}` (сырые
  относительные дельты `DeviceEvent::MouseMotion`, только при фокусе окна) и `CursorCaptureChanged
  {captured}`; `MouseWheel` — в «щелчках» колеса (`WHEEL_PIXELS_PER_LINE = 40.0`).
- `Window::set_cursor_capture(bool)` / `is_cursor_captured()` (default-реализации в трейте) и делегаты в
  `SharedWindow`: winit-адаптер скрывает курсор и берёт `CursorGrabMode::Locked`, fallback `Confined`, при
  потере фокуса захват автоматически отпускается (проверено сворачиванием окна).
- 8 юнит-тестов (полнота маппинга 107 ключей, round-trip, колесо, кнопки); пример
  `gwe-platform-winit/examples/input_probe.rs` + smoke на реальном окне: 20×инъекция (10,5) → 20
  `MouseDelta` (сумма 200/100 точно), `KeyW`/`Digit(5)`/`F1`/`Numpad5`/`NumpadAdd` доставлены; Windows —
  `Locked` работает; X11 — fallback `Confined`; Wayland — только `Locked`; macOS — `Locked`.

## 5. Следующие шаги (волна 7)

1. **Играбельный каркас в `gwe-app`:** камера от первого лица на новом вводе (MouseDelta + захват,
   WASD/Shift) + физика игрока (`ControllerMode::Full` на `level.cform`); `WorldSim` в приложении (60 Гц
   тик + интерполированный рендер NPC с GPU-скиннингом); ALife+Lua из `gwe-headless` в игровом цикле.
2. **UI v0 в рендере:** загрузка атласа/текстур и орто-пасс поверх сцены (`HUD maingame_16`, главное меню
   `gw_main_tiles`), масштаб, базовые клики/клавиши.
3. **Базовый свет:** направленный свет + лайтмапы (нужен `TEXCOORD1`/привязка visual→сектор в
   `gwe-assets-xray`), туман/небо, тонмаппинг; мипы и BC-текстуры в RHI (167 МБ → ~35 МБ), параллельный
   декод текстур.
4. **Сохранение/загрузка снапшота** (`gwe-world`, своя схема) — сессии каркаса.
5. **Хвосты:** `gwe-nav` (выбор узла в кольце, фильтр этажа, признак steep-линка), текстуры
   персонажей `act/*` и DDS UI в тестовый корень, `gwe.pak` (упаковка ресурсов: zstd per-type — текст
   уровни 12–19, геометрия/ogf/omf 3–5, DDS/OGG store; индекс со случайным доступом, параллельный декод).
6. GitHub remote + CI-матрица (D15); прогон на Acer Swift 5 (Arch, iGPU) — позже.
