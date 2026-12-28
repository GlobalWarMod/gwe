# 18. Волна 8b: UI-2 в приложении, инстансный батч NPC, nav-фильтры в симуляции, границы визуалов и DDS-мипы

> **Статус на 28.12.2026 — Реализовано** · [Сводка](README.md#status) · `becdfb2`
>
> `choose_ring_node` подключён к симуляции. UI-2, инстансинг NPC, `LevelBounds` и mip-уровни DDS вошли в `9f63f1b`.
>
> **Границы реализации**
>
> Портальный обход и живое обновление UI появились в 21 и 22. Решение о дальнейшей замене порталов записано в 61.
>
> Проверено по [`sim/sim.rs:6828`](../crates/gwe-sim/src/sim.rs#L6828), [`render/renderer.rs:5666`](../crates/gwe-render/src/renderer.rs#L5666).

**Дата:** 2026-12-24. `cargo test --workspace` — **517 тестов, 0 ошибок** (было 488).

## 1. UI-2 и инстансный батч NPC в `gwe-app` (агент E)

- `ui_app.rs`: загрузка GW-экрана `--ui <screen>` (`--ui-lang rus|eng`) через `gwe-ui-xray` с **реальными
  UI DDS** (в тестовом корне появились `gamedata\textures\ui` — 6072 файла, 1.37 ГБ): `UiResources::load`
  → подстановка реальных размеров из DDS-заголовков (113 файлов) → layout → `UiDrawList` → декод
  текстур BC1–BC5 (≤4096) → `gwe_render::UiFrame` + атлас-страницы → `set_ui_textures`/`set_ui_frame`.
  Layout/draw list собираются один раз (пересборка при смене размера), в кадре — реплей `UiFrame`
  (zero-alloc). Отсутствующие текстуры → белый 1×1 с агрегированным логом.
- `SimNpcView` переведён на `set_skinned_batch` (1 draw-call на все инстансы, палитры/трансформы в
  storage-буферах) + отсев по дистанции и конусу фрустума (сфера R=0.7 м, rayon при N>32), лимит
  `--sim-render` (деф. 64), `--sim-distance` (деф. 100 м); буферы переиспользуются, при ≤256 инстансах
  анимационные данные на стеке.
- Прогоны (release, headless 1280×720):

| Прогон | frame CPU | draw calls | UI | GPU Scene / Ui | скриншот |
|---|---|---|---|---|---|
| labx8 `--npcs 8` (база) | 0.519 мс | 182 | — | 0.574 / — | 75 236 цв. / 40.1 % |
| labx8 `--ui gw_main_tiles` | **1.171** мс | 203 (+26 UI cmds) | 316 верт./474 инд., 25+1 батчей, 21 DDS+атлас 47.9 МБ, build 222.9 мс (один раз) | 0.574 / **0.077** (1080p 0.085) | 72 046 цв. / **99.9 %** |
| factory `--ui maingame_16` | 0.886 мс | 472 | 512 верт./768 инд., 14+1 батчей, 7 DDS 22.1 МБ (+1 missing → белый) | 1.875 / **0.0057** | 34 799 цв. / 58.9 % (+6.7k цв., +0.8 % non-clear к базе) |
| factory `--play --sim --sim-agents 1000 --sim-render 64 --ui maingame_16` | **0.581** мс | **454.5** | 512 верт. | 2.532 / 0.0052 | 19 611 цв.; отрисовано 64 из 164 в конусе/дистанции |
| то же `--sim-render 200` | 0.573 мс | **454.5** | — | 2.583 / 0.0054 | 164 инстанса при тех же 454.5 dc |

- NPC-отсев (1000 агентов, `--play`): 64 отрисовано, 164 в конусе+дистанции, ~178 отсеяно по >100 м,
  ~656 вне конуса; CPU `sim/npc_update` 0.321 мс (64) / 0.494 мс (200), `render/skinned_batch_update`
  0.150 / 0.273 мс; батч добавляет +2.5 dc на 3 вида (было 2.5 dc **на инстанс**).
- Ограничения: layout/draw list только на старте и при смене размера (нет рантайм-обновления текста/
  состояний/анимаций, скролла; `UiFrame.clips` пуст); UI-текстуры декодируются в полном размере без мипов
  (48 МБ для `gw_main_tiles`); нет интерполяции NPC между тиками; отсечение без окклюзии; `maingame_16`
  без 1 текстуры (`ui_inGame2_Patroni_HUD_active_items_icon`), `ui_mm_opt` без 3.
- Тесты `gwe-app`: 31 (было 25).

## 2. Nav-фильтры в симуляции `gwe-headless` (агент F)

- Встроено (аддитивно, публичный API и старые флаги сохранены): `choose_ring_node` + `NodeFilter` в
  `pick_nav_point`; `nearest_node_filtered` (+ `.component(weak_component(from))` для ALife-приказов) в
  `resolve_order_target`/`collect_nav_queries`; `find_paths_nodes_batch_with_options` + `Path::steep_link_count`
  (ручная steep-проверка и `Vec<bool>` убраны); fast-fail по weak-компонентам до очереди A*; переиспользуемые
  `nav_fastfail`. Новые флаги: `--nav-floor <M>`, `--nav-forbid-steep`, `--nav-angle-steep <D>`,
  `--nav-pick-cheap` / `--nav-pick-ring`. `SimConfig` += `nav_floor_tolerance`, `nav_forbid_steep`,
  `nav_steep_max_angle_deg`, `nav_pick_cheap` (деф. **true** — «дешёвый» выбор цели).
- **Находка:** `choose_ring_node` (скан кольца) стоит ~0.11–0.14 мс/тик (12–14 мкс × ~9 целей/тик) и не
  улучшает grounded/failed относительно filtered-snap, поэтому дефолт — «дешёвый» выбор; `--nav-pick-ring`
  включает кольцевой скан. `--nav-forbid-steep` ухудшает (labx8 stuck 514→830, failed 0→1044) — выключен.

| Конфиг (1200 тиков, 60 Гц, release) | tick avg / p95 | % бюджета | nav failed | steep | grounded | stuck | reached≥1 |
|---|---|---|---|---|---|---|---|
| factory 1000 (до: 1.169 / 1.789, failed 295, 524, 97.9 %, 73, 976) | **1.254 / 1.923** | 7.5 % | **68** | 524 | 98.0 % | 67 | 976 |
| factory +alife+lua (до: 1.323 / 2.445, failed 1292, 696, 98.0 %, 61, 958) | **1.312 / 2.417** | 7.9 % | **1091** | 787 | 98.0 % | 56 | 953 |
| labx8 1000 (до: 1.222 / 1.425, failed 0, 930, 82.6 %, 514, 946) | **1.242 / 1.472** | 7.5 % | 0 | **815** | **84.5 %** | **503** | **948** |
| labx8 +alife+lua (до: 1.422 / 1.645, 0, 1124, 80.9 %, 503, 915) | 1.381 / 1.639 (cheap) | 7.5–8 % | 0 | 1037 | 80.2 % | 571 | 910 |

- Детерминизм: 1 поток, бюджеты 0 — счётчики совпадают побайтово (solved 4382, failed 0, reroutes 2037).
- Ограничения: `can_reach` в `gwe-nav` даёт `None` на factory (SCC > 4096 → bit-замыкание не строится),
  fast-fail там только по weak-компонентам; на labx8 fallback вырос (168→220 → straight-line для агентов
  вне полосы этажа ±3 м); равномерность `choose_ring_node` по узлам меняет динамику толпы.
- Тесты `gwe-headless`: 15 lib + 10 bin (было 13 + 9).

## 3. `gwe-assets-xray`: границы визуалов/секторы и DDS-мипы (агент G)

- **`bounds.rs`** (новый): `VisualBounds { visual, vtype, shader_id, min, max, center, radius, sector,
  batch, index_count, source }`, `SectorBounds`, `compute_visual_bounds`/`compute_sector_bounds`/
  `assign_sectors` (через `OGF_CHILDREN_L` от `sector.root_id`), `LevelPortal` (парсинг `fsL_PORTALS`:
  `sector_front/back`, 3–6 вершин, `center`, `radius`), `LevelBounds { visuals, sectors, shared_visuals,
  sectorless_visuals, missing_sector_roots, no_bounds_visuals, total_triangles }`, `Frustum::from_view_proj/
  from_camera`, `cull_visuals`/`cull_visuals_sphere` (+`CullStats`, `visible_batch_count`, переиспользуемый
  `Vec<u32>` — zero-alloc), `verify_visual_bounds`.
- **Данные (release):** factory — 12 038 визуалов (9163 с геометрией), 20 секторов, **374 портала**
  (avg radius 1.07 м), все 12 038 привязаны к секторам (shared 0); `LevelBounds::compute` **2.08 мс**;
  верификация bbox по вершинам 23.6 мс (12.9 млн ссылок), заголовочные bbox точны (6051/6051).
  labx8 — 1090 визуалов (929), 38 секторов, 54 портала, compute 0.23 мс.
  Найденный подвох: 3112 визуалов-деревьев (`MT_TREE_ST/PM`) хранят вершины в локальном пространстве
  (мировая рамка — в `OGF_TREEDEF2`), их bbox берётся из заголовка OGF (в верификации пропускаются).
- Сектора factory: сектор 0 содержит 93 % визуалов (11.14 из 11.86 млн треуг.) — сектор-куллинг там
  почти бесполезен, работает фрустум по визуалам; labx8 — сектора мелкие (≤52 визуала) → портальный
  куллинг выгоден.
- **Фрустум-отсечение** (камера в центре уровня, FOV 68°, 16:9, 4 направления): factory —
  визуалы 17.6 %, треугольники **13.2 %**, текстур-ключей 39.2 % (≈63 из 160 батчей — в цели R-1 40–60);
  labx8 — 14.2 % / 24.3 % / 48.6 %. Стоимость прохода **0.025–0.045 мс** на 12 038 визуалов (AABB),
  0.019–0.022 мс сферой. Обзорная орбита камеры приложения (far = r·12 ≈ 8.4 км) режет лишь 1.6 %;
  при far=300 м — 7.5 % визуалов / 3.9 % треуг. / 17.4 % ключей → ограничение дальности важно.
- **DDS** (8105 файлов `textures/` + 71 `levels/`, сканирование заголовков 169 мс, 0 ошибок):
  BC3 6229, BC1 1311, BC2 97, unpacked 468 (32bpp 407 + 8bpp 61); мипы >1 уровня — **1849** файлов
  (471.3 МБ base → 628.4 МБ цепочка, ×1.333), одноуровневых 6256 (1580.6 МБ). base 2051.9 МБ → полная
  цепочка 2209.0 МБ (×1.077); RGBA8-эквивалент base = 7704 МБ → **BC-base 26.6 % от RGBA8** (×3.75 VRAM).
  `DdsFile::{mip_count, full_mip_count, is_block_compressed, mip_chain, mip_data, pixel_data}`,
  `DdsMip { level, width, height, offset, size }`, `DdsFormatClass::{is_compressed, block_bytes,
  block_bytes, level_size}`.
- Ограничения: `VisualBounds.sector` — один сектор (для появления общих листьев нужен список); портальный
  обход (portal traverser) не реализован — есть геометрия порталов и `SectorBounds`; листья-иерархия
  (`MT_HIERRARHY/MT_LOD`) имеют нулевой бокс; для R-1 нужно сопоставить батчи приложения с
  `visuals[i].batch/shader_id` и дедуплицировать перекрытия индексов (в приложении уже дедуплицируется);
  для R-4 — передать `DdsFormatClass`→BC1–BC5 в RHI с мип-цепочкой (6256 текстур без мипов — генерировать
  или рисовать без мипов; 468 unpacked = 445 МБ).
- Тесты `gwe-assets-xray`: 48 (было 28): +8 bounds, +12 dds_mips. Бинари `bounds_bench`, `dds_stats`.

## 4. Организация сборок

- Все сборки переведены на `D:\Games\gwe-targets\*` (освобождено ~65 ГБ на C:, `gwe\target` на C: пуст);
  правило — в [../README.md](../README.md) §7: один target на задачу, удалять за собой.

## 5. Следующие шаги (волна 9)

1. **R-1/R-4 в рендере** (`gwe-render` + `gwe-app`): фрустум-куллинг визуалов по каждому виду
   (`LevelBounds::cull` 0.03 мс) → видимые диапазоны индексов батчей (с дедупликацией), отсечение по
   far-дистанции вида; нативные BC1–BC5 текстуры с мипами в RHI + параллельный декод (167 МБ → ~35 МБ
   VRAM factory); замеры GPU Scene до/после.
2. **UI-3/UI-4**: виджеты (Slider/Checkbox/Scroll/List/Tabs/Modal/Tooltip), ввод (hit-test/фокус уже
   есть), рантайм-обновление UI, Lua-билдер `gwe.ui.*` + hot-reload, темы; конвертер `gwe-ui` →
   `UiFrame` в приложении.
3. **Этап 2 дорожной карты**: CSM-тени, небо/туман, тонмаппинг, PBR/лайтмапы (нужны данные lmap).
4. Сохранение/загрузка снапшота (`gwe-world`).
