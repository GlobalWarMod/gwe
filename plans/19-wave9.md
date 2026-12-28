# 19. Волна 9: нативные BC-текстуры с мипами (R-4), UI-3, снапшоты мира

> **Статус на 28.12.2026 — Реализовано** · [Сводка](README.md#status) · `becdfb2`
>
> Реализованы `UiEvent`, отсечение UI, виджеты, нативные BC и снимок мира (`70324e2`).
>
> **Границы реализации**
>
> Физику и ALife уточнили в 20, генерацию отсутствующих BC-мипов и расширенную прокрутку подключили в 22.
>
> Проверено по [`ui/widgets.rs:42`](../crates/gwe-ui/src/widgets.rs#L42), [`sim/sim_snapshot.rs:1604`](../crates/gwe-sim/src/sim_snapshot.rs#L1604).

**Дата:** 2026-12-24. `cargo test --workspace` — **550 тестов, 0 ошибок** (было 517).

## 1. R-4: нативные BC1–BC5 текстуры + мипы + анизотропия (`gwe-rhi*`, `gwe-render`, `gwe-app`)

- RHI (`gwe-rhi`, `gwe-rhi-wgpu`): `Format::{Bc1RgbaUnorm/Bc1RgbaUnormSrgb/Bc2…/Bc3…/Bc4Unorm/Bc5Unorm}`,
  `Format::{is_block_compressed, block_bytes, rows, row_bytes, level_size}`; `TextureMipData { level,
  width, height, data }` + `Device::create_texture_with_mips` (default-реализация; в wgpu —
  `queue.write_texture` по мипам с блочными extent/row, при открытии устройства включается
  `Features::TEXTURE_COMPRESSION_BC`, `Capabilities::bc_textures`); `SamplerDesc::{mipmap_filter,
  anisotropy}` (дефолты сохраняют старое поведение; анизотропия клампится 16 и только при всех Linear);
  `read_texture` поддержан для BC. GPU-тесты `bc1_mip_chain_samples_on_gpu`,
  `bc3_alpha_mip_chain_samples_on_gpu` (рендер-пробник + чтение плиток на RTX 5070/Vulkan) прошли.
- Renderer: `WorldTextureFormat { Rgba8, Bc1..Bc5 }`, `WorldTexture { width, height, format, mips, data }`
  + конструкторы `rgba8/rgba8_with_mips/compressed`, `is_valid` проверяет всю цепочку; `WorldStats`
  += `texture_bytes/texture_mips/compressed_textures`; общий `upload_world_texture` (BC и RGBA8) для
  мира, NPC-фолбэка и UI (UI остаётся RGBA8); сэмплер мира — linear min/mag/mip + анизотропия 8 + repeat.
- App: BC-текстуры грузятся сырыми блоками с полной мип-цепочкой из `DdsFile` (волна 8b) **без декода в
  RGBA8**; resolve ключей и загрузка уникальных DDS — параллельно (rayon), сборка батчей детерминирована.

| Метрика (release, headless 1280×720, 30f) | factory до | factory после | labx8 до | labx8 после |
|---|---|---|---|---|
| VRAM текстур уровня | 167.2 МБ RGBA8 | **31.2 МБ** (159 BC + stub, 1561–1562 мипа, −5.4×) | 45.7 МБ | **8.6 МБ** (486 мипов, −5.3×) |
| resolve+load+upload текстур | 225.8 мс | **183.6–190.2 мс** (resolve 120–122, load 5.4–5.6) | 49.2 мс | 28.8 мс |
| Загрузка уровня целиком (CPU) | 468.5 мс | 422.7 мс | 73.8 мс | 51.1 мс |
| GPU upload | 102.0 мс | 90.0 мс | 15.1 мс | 7.7 мс |
| frame CPU | 0.891 мс | 0.914 мс | 0.485 мс | 0.462 мс |
| GPU Scene Primary | 1.866 мс | 1.895 мс (+1.5 %, шум) | 0.577 мс | 0.582 мс |
| Скриншот mean / unique colors | (84.9,85.7,88.6) / 27 879 | (85.2,86.2,89.2) / 2 442 | (59.7,57.8,59.6) / 74 828 | (59.8,57.8,59.3) / 3 995 |

- Падение `unique_colors`/sharpness на world-кадрах — ожидаемое устранение алиасинга тайлинга
  (мипы + анизотропия): блочные средние (32 px) совпадают (MAD 0.35–0.43, max 10–13.5), яркость та же.
  UI-путь не изменился: `--ui gw_main_tiles` — 21 DDS / 47.9 МБ RGBA8, скриншот пиксельно идентичен.
  `--play --sim 200 --sim-render 32` работает (NPC-фолбэк — BC1 через `set_skinned_mesh`), `--test-scene` ок.
- Тесты: `gwe-rhi` 3, `gwe-rhi-wgpu` 3 (+3), `gwe-render` 17 (+1), `gwe-app` 33 (+2).
- Ограничения: генерации мипов для BC-файлов без цепочки нет (в GW 6256 из 8105 DDS без мипов — грузятся
  base-мипом); unpacked-форматы (32/24/16/8 bpp) — RGBA8 без мипов; sRGB BC трактуется как линейный;
  BC требует `TEXTURE_COMPRESSION_BC` (при отсутствии — ошибка RHI, CPU-fallback декода в рендерере нет).

## 2. UI-3: виджеты, clip/scissor, ввод, рантайм-обновление (`gwe-ui`)

- **Clip/scissor**: `UiDrawList::clips: Vec<ClipRange { rect: Rect, index_range }>` (clip-стек через
  пересечение прямоугольников, отсечение квадов вне клипа, восходящие непересекающиеся диапазоны,
  выравнивание по треугольникам) → маппится в `gwe_render::UiClip`; hit-test учитывает клип.
- **Виджеты** (`widgets.rs`, новые `NodeKind` + билдеры): `Scroll` (вертикальный, offset/clamp, полоса,
  клиппинг), **`VirtualList`** (1000 строк → рисуется 17 при viewport 400 dp / row 24 dp; скролл не
  пересчитывает layout), `Slider` (drag/клавиши/шаг), `Checkbox`, `Tabs`, `Modal` (перехват ввода,
  backdrop, Escape/клик по фону → `Dismiss`, фокус только в модалке, overlay-слой), `Tooltip`
  (hover-задержка через `advance`); состояния hover/pressed/focus/disabled/checked; стили по токенам темы.
- **Ввод**: `UiEvent { PointerMove, PointerDown/Up, Wheel, Key(UiKey), FocusLost }` → `UiTree::handle_event`
  → `Vec<UiAction> { Click, ValueChanged, Checked, TabChanged, Scrolled, FocusChanged, RowClicked, Dismiss }`;
  фокус Tab/Shift+Tab/стрелки/Enter/Space/Escape.
- **Рантайм**: `set_text/set_value/set_checked/set_enabled/set_list_items/set_list_len/set_offset/
  set_tabs_active/set_modal_open/set_tooltip_visible/set_clip_children`; `visual_revision` + `build_cached()`
  (попадание ~0.002–0.006 мкс), `dirty_nodes` для диагностики; layout при изменении пересчитывается целиком.
- **Мини-анимации**: `advance(dt)` — fade подсветки hover/pressed/focus 0.12 с и backdrop модалки.
- Бенч (`ui_core_bench`, экран виджетов 210 узлов: tabs, 3 checkbox, 2 slider, virtual list 1000, grid 96,
  tooltip): layout warm **0.108–0.110 мс**, draw warm **0.027–0.033 мс**, cached ~0.002–0.003 мкс,
  **0 аллокаций** на пересборку (1 на 50 ребилдов на 1080p/4K), 2716 вершин / 4074 индекса / 2+6 батчей /
  2 клипа / 517 глифов на 720p. Старая сцена (190 узлов) без изменений.
- Тесты `gwe-ui`: 20 (2 unit + 9 core + 9 widgets): clip/вложенный clip/culling/hit-test, Scroll,
  VirtualList 1000, Slider, Checkbox, Tabs, Modal, Tooltip, рантайм-сеттеры/cache hit, состояния/фокус.
- Ограничения: скролл только вертикальный, скроллбар не интерактивен; виртуализация с фиксированной
  высотой строки; вложенные клипы — пересечение (без scissor-стека); слой текста внутри слоя рисуется
  после текстур (не интерливно); tooltip — одна строка; инкрементального taffy-пересчёта нет.

## 3. Снапшоты мира (`gwe-world`, `gwe-headless`)

- `gwe-world::snapshot`: контейнер `GWESNAP\0` + version 4 + flags + tick/hz/agents/seed (40 Б) + level/root
  + таблица секций (id/len) + CRC32 (IEEE) в конце; `Writer`/`Reader` с проверкой границ, `SnapshotHeader`,
  `encode_container/parse_container`, `SnapshotError` (Truncated/BadMagic/UnsupportedVersion/
  ChecksumMismatch/…), 9 тестов; без новых зависимостей.
- `gwe-headless::sim_snapshot`: секции `Sim=1` (тик, агенты: ECS Position/Velocity/Goal/Agent, весь
  AgentSim с rng/путём/path_cursor/nav_*/heading/squad/speed, мозг goal/plan/step/WS-факты, курсор `BrainSet`),
  `Counters=2` (40 счётчиков `TickCounters` + nav_path_len_m + `PhaseTimes`), `Nav=3` (бюджеты/лимиты/picker/
  PathOptions), `Alife=4` (публичные счётчики + rate), `Lua=5` (флаг/модуль/бюджеты). Загрузка атомарна:
  сначала валидация всех секций (уровень/агенты/hz/флаги/nav/lua, конечность float, границы), затем
  применение; после `set_character_position` — `physics.step(dt)` для синхронизации broad-phase.
- API: `WorldSim::{save_snapshot, load_snapshot, from_snapshot}`; CLI `gwe-headless`: `--save-snapshot
  <path>`, `--load-snapshot <path>`, `--snapshot-tick <N>` (требует `--save-snapshot`).
- **Детерминизм:**
  - Юнит-тест labx8 100 агентов, 150 → 300 тиков: побитово совпали позиции, все поля AgentSim (rng/путь/
    nav/…), мозг, все 40 счётчиков — на 1 и на 24 потоках; снапшот 47.8 КБ.
  - factory 1000 агентов, 1200 тиков, save на 600 (`--threads 1`, бюджеты 0): снапшот **425 218 Б**
    (0.41 МБ), save 1.24 мс, load 2.76 мс; **все логические счётчики совпали точно** (planned 7510,
    solved 7510, executed 10 329, reached 4979, stuck 67, alerts 1078, kills 1076, nav_solved 9032,
    steep 524 и т.д.); отличие только `grounded`: Δ31 из 1.2 млн сэмплов (0.0026 %).
  - labx8 1000 агентов: снапшот 0.45 МБ, save 1.48 мс, load 3.92 мс — хвост **расходится**
    (reached 3450 vs 3468 и т.д.). Причина найдена: `PhysicsWorld` не отдаёт вертикальную скорость и
    `grounded`, а `set_character_position` их сбрасывает → на первом тике 175 агентов расходятся по Y
    (max 0.366 м), на многоэтажном labx8 каскадно в nav/планы.
  - Мой прогон labx8 300 агентов, `--snapshot-tick 200`: файл 144 976 Б (0.14 МБ), save 0.75 мс.
  - ALife+Lua: позиции/метки squad/счётчики Alife удалось совпасть частично; Lua-модуль переоткрывается
    (переменные/таймеры/счётчики LuaBridge сбрасываются), оффлайн `AlifeWorld` стартует с начального
    состояния (private) → хвост отличается (планы зависят от таймеров Lua/ALife).
- Ограничения: Lua VM не сериализуется; оффлайн-ALife пересоздаётся из ассетов+seed; физика персонажей —
  нет чтения/записи `vertical_velocity`/`grounded` в контракте `gwe-physics` (нужно расширить контракт
  `PhysicsWorld`: `character_velocity(id)`/`set_character_state(id, pos, vel, grounded)` — тогда labx8
  тоже станет точным); `PhaseTimes` (wall) входят в байты; нет динамических тел.
- Тесты: `gwe-world` 35 (+9), `gwe-headless` 20 lib (+4) + 11 bin (+1).

## 4. Следующие шаги (волна 10)

1. **R-1: фрустум-куллинг визуалов в рендере** (`gwe-app` + `gwe-render`, данные из `gwe-assets-xray`
   `LevelBounds::cull` — 0.025–0.045 мс, 13 % видимых треуг. factory, 39 % текстур-ключей): видимые
   диапазоны индексов на батч на вид, far-дистанция вида, дедупликация; цель — 160 → ~40–60 батчей
   factory, GPU Scene и draw calls ниже.
2. **Точный снапшот**: расширить контракт `gwe-physics` (`character_velocity`/`set_character_state`) —
   снять расхождение labx8; сериализация ALife-мира (нужны API состояния в `gwe-alife`); Lua-состояние
   через snapshot-хук модуля (опционально).
3. **UI-3/UI-4 в приложение + Lua**: конвертер `gwe_ui::UiDrawList` (с `clips`) → `UiFrame`, рантайм-
   обновление HUD/меню, ввод из `gwe-platform` → `UiEvent`, Lua-билдер `gwe.ui.*` + hot-reload, темы.
4. **Этап 2 визуала**: CSM-тени, небо/тонмаппинг, лайтмапы; GPT-генерация мипов для no-mip BC (6256
   файлов) и unpacked-форматов.
