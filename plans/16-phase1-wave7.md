# 16. Фаза 1 (волна 7): играбельный каркас, рендер-пасс UI/свет/инстансинг, навигационные фильтры

> **Статус на 28.12.2026 — Реализовано** · [Сводка](README.md#status) · `becdfb2`
>
> Первое лицо, проход UI, освещение, `set_skinned_batch`, параллельная запись видов и фильтры навигации реализованы (`b380d65`).
>
> **Границы реализации**
>
> Подключение пакета к `SimNpcView` и фильтров в headless завершено в 18.
>
> Проверено по [`render/renderer.rs:5666`](../crates/gwe-render/src/renderer.rs#L5666).

**Дата:** 2026-12-24. `cargo test --workspace` — **488 тестов, 0 ошибок** (было 446).

## 1. Играбельный каркас в `gwe-app` (агент A)

- Новые модули: `player.rs` (камера/движение от первого лица + физика по `level.cform`, Rapier KCC
  `Full`), `sim_app.rs` (`SimRuntime` — `WorldSim` в приложении, фикс. 60 Гц аккумулятор, ≤4 шага/кадр),
  `sim_view.rs` (`SimNpcView` — рендер агентов симуляции скиннированными NPC), правки `main.rs`/`npc.rs`.
- Флаги: `--play` (вид от первого лица; `MouseDelta`+захват курсора, WASD/Shift/Space, `Escape` отпускает
  захват, повторный — выход; `CursorCaptureChanged(false)`/потеря фокуса — стоп ввода), `--sim`,
  `--sim-agents N` (200), `--sim-render N` (32; N ближайших к камере агентов), `--npcs` без `--sim`
  работает как раньше. Параметры игрока: ходьба/бег 3.5/5.5 м/с, гравитация −14, прыжок 5.2, глаза 1.7 м,
  капсула 1.8 м, наклон 48°, чувствительность 0.002 рад/ед., pitch ±85°.
- Спавн игрока: кольцевой поиск пола вокруг фокуса AABB (одиночный raycast попадал в шахту factory,
  исправлено); на labx8/ factory `grounded true`, ходьба по 4 направлениям без провала (real-level тесты).
- 25 тестов `gwe-app` (было 15: +7 player, +2 sim_view, +1 real level).

| Прогон (headless, 1280×720, release) | frame CPU | GPU Primary Scene | NPC | Примечание |
|---|---|---|---|---|
| labx8, 30f, `--npcs 8` (базовый путь; волна 6: 0.497 мс, 182 dc, 74 331 цв.) | 0.400–0.432 мс | — | 8 декор., prep 0.184 мс | 75 161–75 302 цв., mean (59.7,57.8,59.6), non-clear 40.1 % |
| labx8, 60f, `--play --sim --sim-agents 200 --sim-render 32` | 0.397–0.398 мс | 0.293 мс (p95 0.297) | 32/32 (5 в конусе 50.2°) | sim 0.478 мс/тик (p95 1.49), 48 347 цв. |
| factory, 60f, `--play --sim --sim-agents 1000 --sim-render 64` | 0.619–0.620 мс | 2.535 мс (p95 2.652) | 64/64 (27 в конусе) | sim **1.598 мс/тик** (p95 2.45), 597 dc |
| labx8, `--play` без `--sim`, 30f | 0.299 мс | — | 6 декор. | 14 756 цв. |
| windowed smoke `--play --sim` 7 с | — | — | — | окно/захват курсора ок, ошибок нет |

- Ограничения: `SimNpcView` использует старый per-instance скиннинг (не инстансный батч B), нет
  коллизий/взаимодействия с NPC, оружия/стрельбы/инвентаря, HUD/меню (пауза без оверлея), интерполяции
  анимаций между тиками нет, спавн игрока на factory у светлой стены (эвристика по AABB), авто-теста
  ввода окна нет.

## 2. Рендер: UI-пасс, свет, инстансный скиннинг (агент B, `gwe-render`, `gwe-rhi*`)

- `gwe-rhi`: `RenderPassEncoder::set_scissor_rect` (default no-op, реализация в wgpu-адаптере).
- **UI-пасс** (`gwe-render/src/ui.rs`): `UiVertex{pos,uv,color}`, `UiBatch{index_range,texture}`,
  `UiClip{rect,index_range}`, `UiFrame{vertices,indices,batches,clips}`; API `set_ui_textures`,
  `set_ui_frame(Option<UiFrame>)`, `clear_ui`; пасс в Primary после Composite до PresentBlit (alpha blend,
  без depth), орто в пикселях, батчи по текстурам, scissor-клипы; персистентные VB/IB + кэш bind group,
  zero-alloc запись. Замер примера `ui_pass`: 36 верт./54 инд./4 батча/2 клипа → 5 draw-cmd, GPU-зона
  **Ui 0.0039 мс** (p95 0.0044); пиксельные проверки совпали; скриншот `agent_render7_ui.png`.
- **Свет** (`environment.rs`): `Environment { sun_dir, sun_color, sun_intensity, ambient, fog_color,
  fog_density }` (по умолчанию sun_intensity 0.70, ambient 0.30, fog 0), `set_environment`; Lambert +
  ambient + экспоненциальный туман по глубине в `scene_wgsl`/`world_wgsl`/`skinned_wgsl`/`skinned_batch_wgsl`.
  Картинка не изменилась радикально: factory mean (85.0,85.8,88.7) против 84.3; labx8 59.7/57.8/59.6.
- **Инстансный скиннинг** (`set_skinned_batch`): один draw-call на все инстансы (storage-буферы
  инстансов 80 B×N и палитр `bones×64 B×N`, per-view uniform 80 B), старый `set_skinned_instances`
  сохранён. Пример `skinned_bench` (32 кости, 50 кадров): 200 инстансов — update 0.158 / frame CPU 0.248 мс,
  39.5 draw calls (legacy 537); 1000 инстансов — update 0.890 / frame CPU 0.558 мс, **39.5 draw calls**,
  GPU Scene 0.011 мс.
- **Параллельная запись видов**: пул rayon на `views.len()` потоков, зоны `render/view/<Name>/*`;
  замер `encode_parallel`: на лёгких сценах параллельная запись проигрывает (3 вида: seq 0.146 против
  parallel 0.182 мс, пул ~30–50 мкс/вид), выигрыш только на тяжёлой записи (1000 батчей: 0.254 → 0.240 мс).
  **По итогам приёмки сделано адаптивно**: `PARALLEL_ENCODE_MIN_DRAW_CALLS = 700` (используется
  `last_draw_hint` предыдущего кадра) — лёгкие сцены последовательно, тяжёлые параллельно.
- Прогоны после интеграции (main target): labx8 frame CPU **0.414 мс** (182 dc, 75 267 цв.), factory
  **0.878 мс** (452 dc, 28 151 цв.), GPU Scene 0.575/1.936 мс — без регрессии к волне 6.
- Ограничения: UI — plain-квады (SDF/9-slice — на стороне `gwe-ui`), клипы плоские (без вложенных),
  scissor только Primary; свет — без теней/спекуляра/PBR/лайтмапов, одно окружение; инстансный скиннинг —
  один меш+текстура на батч, полный ре-аплоад палитр за кадр (dirty-трекинг позже); FrameGraph v0 аллоцирует
  на кадр; интеграция UI-пасса в `gwe-app` — следующий шаг.

## 3. `gwe-nav`: кольцо, фильтр этажа, steep-линки (агент D)

- Новое (аддитивно, существующие API/тесты целы): `NodeFilter` (y_min/y_max/ref_y/tolerance/plane/
  component/allow_steep/steep), `SteepThreshold { max_dy: 0.8, max_angle_deg: 45 }` (предвычислено при
  загрузке, без `atan2` в рантайме), weak/strong компоненты связности (Tarzhan+битсет-замыкание) и
  O(1) `can_reach`, `nearest_node_filtered`, `nearest_node_in_ring`, `choose_ring_node(pos, min_r, max_r,
  filter, seed)`, `ring_nodes_into` (zero-alloc), `PathOptions { allow_steep, steep_penalty }`,
  `find_path*_with_options`, `Path::has_steep_link/steep_link_count`.
- Данные: labx8 — 6781 узел / 23 267 линков, steep 8 (0.034 %), max dy 8.45 м; factory — 223 370 / 843 746,
  17 weak / 109 strong компонент, steep 1072 (0.127 %). Загрузка компонент 0.28 мс (labx8) / 8.5 мс (factory).
- Замеры: `nearest_node_filtered` 0.13–0.21 мкс (0 аллокаций); кольцо [5,16] м + этаж ±2 м — labx8 9.2 мкс,
  factory 5.9–6.4 мкс (0 аллокаций, 0 нарушений); fast-fail недостижимых пар **0.165 мкс**, 0 экспансий;
  A* labx8 same-floor: legacy 25.17 мкс → forbid 20.83 (51/60, steep 0); регрессии `nav_bench` нет (0 %).
- Рекомендации по интеграции в `gwe-headless::sim` (не сделано, отдельный шаг): `choose_ring_node` вместо
  16-пробного цикла, `nearest_node_filtered` + `.component(...)`, `forbid_steep` вместо ручной проверки,
  `can_reach` до очереди запросов (убирает failed-приказы ALife на factory).

## 4. Следующие шаги (волна 8b)

1. UI-2: конвертер `UiDrawList` (`gwe-ui-xray` legacy и `gwe-ui` core) → `gwe_render::UiFrame` +
   показ GW-экранов (`gw_main_tiles`/HUD) в `gwe-app` через UI-пасс (скриншот), legacy-текстуры UI.
2. `gwe-app`: `SimNpcView` → `set_skinned_batch` (1 draw-call) + фрустум/дистанционный отсев, при
   желании интерполяция между тиками.
3. `gwe-headless`: встроить nav-фильтры (ring/floor/forbid steep/can_reach), замерить labx8 grounded/stuck.
4. R-1/R-4 по [15-render-optimization.md](15-render-optimization.md): фрустум/сектор-куллинг (нужна
   привязка visual→сектор в `gwe-assets-xray`), нативные BC-текстуры + мипы + параллельный декод.
