# Архитектура GWE

Справка по устройству движка: из чего он собран, как устроен кадр и тик, как устроено
приложение `gwe-app`, как ходят данные и потоки, как задаётся конфигурация и как всё это
тестируется. Подробности рендера — в [render.md](render.md), форматы ресурсов — в
[assets.md](assets.md), cvar'ы и консоль — в [console.md](console.md).

Все числа и номера строк — на момент проверки (ревизия после коммита `5c76a31`, 2026-12-25).
Размеры файлов в §10 — тоже на этот момент (другие агенты правят код параллельно, поэтому
числа строк могут отличаться на десятки).

## 1. Что такое GWE и рамочные решения

GWE (GlobalWar Engine) — движок с нуля на Rust, который читает **те же ресурсы**, что
X-Ray/GlobalWar (модели, текстуры, звуки, анимации, LTX/XML, уровни, спавны), но не тащит
код и ограничения X-Ray. `xray-16` — отдельный проект, его не трогаем.

Решения (полный список — `plans/07-decisions.md`, сжатый — в корневом `README.md`):

| # | Решение |
|---|---|
| R1 | Rust, cargo workspace; C++ только через FFI (Jolt, опционально) |
| R2 | Упор в мультипоточность и производительность |
| R3 | Физика — не ODE: контракт `gwe-physics`, бэкенды Rapier и Jolt (спайк) |
| R4 | Звук MT: `gwe-audio` (контракт) + `cpal`/`symphonia` |
| R5 | Анимации MT: свой сэмплер `.ogf`/`.omf` (`gwe-anim`) |
| R6 | ИИ на GOAP с MT: свой планировщик (`gwe-goap`, `gwe-ai`) |
| R7 | Совместимость ресурсов: L0 (форматы) + L1 (семантика данных); L2 (скрипты/шейдеры/UI X-Ray) — нет |
| R8 | Кроссплатформенность: Windows/Linux/macOS (`wgpu`/`winit`/`cpal`) |
| R9 | Рендер мультикамерный (`Primary` + `ScopeLens` + `RearView`), CPU минимально |
| R10 | **Контрактная архитектура:** контрактные крейты + сменные адаптеры, привязки к реализациям нет |
| D13 | Симуляция/физика — фиксированные 60 Гц, рендер ≥120 FPS с интерполяцией |
| — | Масштаб: 1000 NPC онлайн без просадки ниже 120 FPS |
| — | Скрипты: LuaJIT 2.1 через `mlua`, без LuaBind; классы — через userdata |
| — | Лицензия: PolyForm Noncommercial 1.0.0 (`LICENSE`) |

## 2. Контрактные крейты и адаптеры (R10)

Правило: игровой/движковый код зависит **только от контракта**; реализация живёт в
отдельном крейте-адаптере и заменяется без правок потребителей. Типы адаптера (wgpu,
winit, rapier, mlua) наружу не выходят: контракт оперирует непрозрачными handle'ами и POD.

| Контракт | Адаптер(ы) | Что определяет / чем реализован |
|---|---|---|
| `gwe-rhi` (`crates/gwe-rhi/src/lib.rs`, 1262 стр.) | `gwe-rhi-wgpu` (`wgpu` 31, 1877 стр.) | Единственный рендер-API движка: `RhiInstance`/`Device`/энкодеры/ресурсы/поверхность/readback, `Capabilities` (`parallel_encoding`, `multi_view`, `rt`, `mesh_shaders`, `bindless`, `compute_shaders`, `timestamps`, `gpu_timestamps`, `bc_textures`, …) |
| `gwe-platform` (268 стр.) | `gwe-platform-winit` (`winit` 0.30, 1003 стр.) | Окно, цикл событий, `InputEvent`, `WindowMode`, захват курсора, `raw-window-handle` для RHI-поверхности |
| `gwe-physics` (1114 стр.) | `gwe-physics-rapier` (`rapier3d` 0.36, 1716 стр.); `gwe-physics-jolt` (`oxijolt` 2.0.1 / Jolt 5.7.0, 488 стр. — частично) | Тела (static/kinematic/dynamic), коллайдеры, кинематический character controller, `cast_ray`/`overlap_sphere`, `step`, `Capabilities`, `PhysicsError` (без паник) |
| `gwe-audio` (926 стр. микшер) | `gwe-audio-cpal` (`cpal` + `symphonia`, 488 стр.) | Типы (`VoiceDesc`, `DecodedAudio`, `ListenerPose`), `AudioCommand`/`AudioEvent`, трейт `AudioEngine`, чистый микшер (`Mixer`/`VoiceBank`), `NullAudioEngine` |
| `gwe-script` (217 стр. событий) | `gwe-script-lua` (LuaJIT 2.1 через `mlua`, 1174 стр. VM) | `ScriptEngine`/`ScriptHost`, `ScriptValue`/`ScriptObject`, батчи событий `EventBatch`, `SandboxLevel`, capabilities |
| `gwe-net` (без I/O и потоков, `#![forbid(unsafe_code)]`) | `gwe-net-udp` (неблокирующий `UdpSocket`, без потоков) | `Transport`/`NetEvent`, `NetMessage`+`PROTOCOL_VERSION`, кодек (LEB128/квантование), `MemoryNetwork` с инъекцией сбоев, `DeltaReplica`/`SnapshotDelta` |
| `gwe-assets` (`AssetRoot` + LTX) | `gwe-assets-xray` (форматы X-Ray/GlobalWar) | VFS над `gamedata`, парсер `.ltx`, контракт `AssetRoot` |

Дополнительно «слои поверх контрактов»:

* `gwe-world` — ECS-слой (`bevy_ecs`, multi-threaded `Schedule`, `SimClock`), компоненты/системы
  и демо-слайс для бенчмарка; `gwe-jobs` — собственный пул `rayon` + `TaskGraph` (не конкурирует
  с глобальным пулом rayon).
* `gwe-render` (рендер поверх контракта `gwe-rhi`: FrameGraph, виды, пассы) —
  **типов адаптера не видит**; в `Cargo.toml` также есть `gwe-rhi-wgpu`, но `gwe-render` не
  использует его типы в публичном API (см. `crates/gwe-render/src/lib.rs`).
* `gwe-ui` — чистый CPU retained-UI (taffy + parley/swash), GPU-типов не знает;
  `gwe-ui-xray` — legacy-импорт X-Ray/GlobalWar UI XML (тоже CPU-only).
* `gwe-anim` — data-oriented сэмплер скелетов (`.ogf`/`.omf`), без движковых зависимостей.
* `gwe-configs`, `gwe-items`, `gwe-dialogs`, `gwe-classes` — данные и логика игры без ECS/движка.
* `gwe-ai` + `gwe-goap` + `gwe-nav` + `gwe-alife` — мозги/планирование/навигация/офлайн-мир.
* `gwe-lua-api` — прикладной слой для модов поверх `gwe-script`/`gwe-script-lua` («script island»
  на своём потоке, команды через `gwe.command`, read-only `WorldView`).
* `gwe-headless` — библиотека и бинарь headless-симуляции (`WorldSim`), `gwe-profiler` — зоны и
  метрики, `gwe-tools` — утилиты (`gwe-asset-dump`, `frame-metrics`), `gwe-contract-tests` —
  placeholder (см. §10), `gwe-app` — приложение (`gwe`).

## 3. Граф workspace (45 крейтов)

Workspace — 45 членов (`Cargo.toml:3-49`), edition 2021, `rust-version = "1.97"`,
`rust-toolchain.toml` → `1.97.1`. Внутренние зависимости (path-крейты, по `Cargo.toml`):

```text
gwe-core            ->
gwe-profiler        ->
gwe-jobs            -> gwe-profiler
gwe-world           -> gwe-core, gwe-profiler
gwe-platform        ->
gwe-platform-winit  -> gwe-platform
gwe-input           -> gwe-platform
gwe-classes         ->
gwe-configs         -> gwe-assets
gwe-assets          -> gwe-profiler
gwe-assets-xray     -> gwe-assets, gwe-profiler
gwe-rhi             -> gwe-platform
gwe-rhi-wgpu        -> gwe-platform, gwe-profiler, gwe-rhi
gwe-render          -> gwe-assets, gwe-profiler, gwe-rhi, gwe-rhi-wgpu
gwe-physics         ->
gwe-physics-rapier  -> gwe-assets, gwe-assets-xray, gwe-physics, gwe-profiler
gwe-physics-jolt    -> gwe-physics
gwe-audio           ->
gwe-audio-cpal      -> gwe-audio, gwe-profiler
gwe-sound           -> gwe-audio, gwe-audio-cpal, gwe-profiler
gwe-script          ->
gwe-script-lua      -> gwe-profiler, gwe-script
gwe-anim            -> gwe-assets, gwe-assets-xray
gwe-viewmodel       -> glam, (dev) gwe-anim, gwe-assets-xray (план 47: HUD-риг + aim_offset_to_center)
gwe-ui              ->
gwe-ui-xray         ->
gwe-goap            -> gwe-profiler
gwe-ai              -> gwe-configs, gwe-goap, gwe-profiler
gwe-nav             ->
gwe-alife           -> gwe-assets, gwe-assets-xray, gwe-profiler
gwe-items           -> gwe-alife, gwe-assets, gwe-configs, gwe-profiler
gwe-dialogs         ->
gwe-lua-api         -> gwe-alife, gwe-assets, gwe-classes, gwe-configs, gwe-core, gwe-dialogs,
                       gwe-input, gwe-items, gwe-profiler, gwe-script, gwe-script-lua, gwe-ui, gwe-ui-xray
gwe-net             ->
gwe-net-udp         -> gwe-net
gwe-headless        -> gwe-ai, gwe-alife, gwe-assets, gwe-assets-xray, gwe-core, gwe-goap,
                       gwe-lua-api, gwe-nav, gwe-physics, gwe-physics-rapier, gwe-profiler,
                       gwe-script, gwe-world
gwe-tools           -> gwe-assets, gwe-assets-xray, gwe-addon (три бинаря: gwe-asset-dump, frame-metrics, gwe-addon)
gwe-contract-tests  -> (пусто, placeholder)
gwe-registry        ->                    (API-0: реестры/события/хуки/патчи/scope, без внешних зависимостей)
gwe-addon           -> gwe-registry, gwe-assets, toml (API-0/API-1a: манифест + discovery/резолвер/профиль/lock/data-патчи/import-xray)
gwe-plugin-sdk      ->                    (API-0: C ABI v1 типы/генератор заголовка, без зависимостей)
gwe-app             -> 24 крейта (см. crates/gwe-app/Cargo.toml) + glam, log, env_logger, png, rayon,
                       windows-sys (только Windows: статистика ОС)
```

Направление зависимостей — от приложения (`gwe-app`) вниз к контрактам и `gwe-core`; циклов нет.

## 4. Модель кадра

Подробно пассы, шейдеры и флаги — [render.md](render.md). Здесь — каркас.

* **Виды (`RenderView`, `gwe-render/src/view.rs`).** `Primary` (swapchain, `--width`×`--height`,
  1280×720 по умолчанию, интервал 1, приоритет Critical), `ScopeLens` (3D-прицел, offscreen
  320×320, FOV 28°, zoom 2.0, интервал 1), `RearView` (вид назад, offscreen 320×180, FOV 70°,
  интервал 2 — каждый 2-й кадр). Список видов расширяем: рендерер итерирует `views`, а не
  хардкодит тройку.
* **FrameGraph на вид** (`gwe-render/src/framegraph.rs`): пассы объявляют чтение/запись
  ресурсов, граф сам строит топологический порядок, владеет временем жизни транзиентных текстур
  и пулом (`TransientPool` — вытеснение по LRU, лимиты 16 шт. / 256 МиБ). Строится на потоке
  кодирования вида. Пасс с `depth_write = false` (Sky/Transparent/Water) писателем глубины не
  считается — иначе deferred/forward графы получали бы RAW+WAR и уходили в fallback (см.
  render.md §1).
* **Параллельное кодирование** (`renderer.rs:3452-3455`): `parallel_encode` берётся из
  `device.capabilities().parallel_encoding`; пул rayon создаётся **по числу видов**
  (`ThreadPoolBuilder::new().num_threads(views.len())`), а не по числу ядер, и только если
  видов больше одного. Каждый вид пишется в свой `CommandEncoder`, затем всё подаётся вместе.
  Для лёгких сцен есть эвристика отключения (`renderer.rs:1228`).
* **Завершение кадра** — Present-блит (`Present/BlitPass`). Граф present-блица строится один
  раз и перенацеливается на новый swapchain-кадр без пересборки (`docs/changelog.md`,
  план 43).
* **HDR / тонмап.** `RendererConfig::hdr` (`--hdr` по умолчанию): сцена в `Rgba16Float`,
  экспозиция+тонмап в пассе `Composite` (только `Primary`); `--no-hdr` — LDR `Rgba8Unorm` с
  тонмапом внутри scene-шейдеров.
* **Гигиена аллокаций кадра (план 43).** Scratch-буферы активных видов и результатов кодирования
  переиспользуются; маска активных видов — битсет `ActiveMask` (была `Vec<bool>`); палитры
  скиннинга NPC грузятся батчем (`set_skinned_batch` — 2 загрузки на кадр вместо 2 на актора);
  `Profiler::add_gpu` не создаёт `String` имени вида на каждый пасс; `PortalCuller` кэшируется в
  `CullContext`; скиннинг-батч ≤128 инстансов идёт последовательно (без пробуждения rayon).
* **Темп кадра** (`crates/gwe-app/src/frame_pace.rs`): `FramePacer` держит темп `r_fps_cap`
  (0 = без лимита) фиксированным расписанием дедлайнов (сон + короткий спин остатка);
  `FrameStats` раз в `FRAME_STATS_EVERY` кадров печатает INFO-строку распределения
  (avg/p95/p99/max, FPS, CPU кадра, GPU, draw calls, sim/real). Презентация с `r_vsync 1`
  запрашивает `PresentMode::Fifo`.

## 5. Модель симуляции

* **Фиксированный тик 60 Гц.** `gwe_headless::sim::WorldSim` — ECS (`bevy_ecs`) + Rapier
  character controllers (`ControllerMode::Fast`) + бюджетный GOAP. Один тик (`dt = 1/hz`) идёт
  фазами (`PhaseTimes`): `sensors` → `planning` → `nav_request`/`nav_paths` → `nav_follow`/`moves`
  → `move_batch` (`move_characters_batch`) → `world_step` → `commit` (+ `alife`, `lua`, `combat`,
  см. `crates/gwe-sim/src/sim.rs:1-27`). ECS-мир — единственный источник истины по позициям
  агентов, физика владеет только капсулами и статическим тримешем уровня.
* **Отвязка от рендера.**
  * headless-прогон: ровно один фиксированный тик на кадр — детерминированно;
  * окно (`crates/gwe-app/src/sim_app.rs:1-16`): аккумулятор реального времени, шаги по 1/60 с,
    не больше `MAX_STEPS_PER_FRAME = 4` шагов за кадр (защита от «догона» после фриза);
  * игрок (`player_clock.rs`): свой фиксированный такт 60 Гц из того же аккумулятора; камера
    рендера интерполируется между двумя последними физическими позициями по alpha часов
    (`main.rs:3568-3571`).
* **Бюджеты.** Планирование GOAP и запросы навигации ограничены по количеству и времени на тик
  (`DEFAULT_PLAN_BUDGET = 32`, `DEFAULT_PLAN_BUDGET_US = 500`, `DEFAULT_NAV_BUDGET = 32`,
  `DEFAULT_NAV_BUDGET_US = 500` — `crates/gwe-headless/src/main.rs:31-39`); не успевшие агенты
  остаются «грязными» и ждут следующего тика.
* **Числа** (проверенные прогоны, `docs/changelog.md` / render.md §9):
  * `--headless --sim --sim-agents 1000` — tick avg **1.162 мс** (2026-12-31, changelog);
  * контрольные прогоны волны 20: 1000 агентов — avg **1.151** / p95 **1.618 мс**, 10 000 —
    avg **5.387** / p95 **6.226 мс**; grounded 99.8 % / 99.9 % (render.md §9);
  * окно `--play --shadows --npcs 50 --frames 60000 --no-vsync` — **381.6 FPS**, CPU кадра
    avg 1.554 мс; `--profile metrics` (12 000 кадров) — avg 1.246, p95 1.679, p99 2.188,
    max 9.855 мс, провалов ≥15 мс нет (plans/43-perf-churn.md, changelog).
* **Снапшоты.** `--save-snapshot`/`--load-snapshot` пишут состояние `WorldSim` контейнером
  `gwe_world::snapshot` (magic, заголовок, chunked-секции, CRC32): секции `Sim`, `Counters`,
  `Nav`, `Alife`, `Lua`, `Combat`, `Logic` (`crates/gwe-sim/src/sim_snapshot.rs`). Lua-VM не
  сериализуется — при загрузке модуль открывается заново.

## 6. Приложение `gwe-app`: `main.rs` и модули

`crates/gwe-app/src/main.rs` — 5 880 строк: CLI (`print_help` 378-488, парсеры, `Config`),
лог, выбор сцены, `main()` (4031) и два цикла — `run_headless` (2248) и `run_windowed` (2633).
29 модулей объявлены в шапке `main.rs:8-36`, ещё 4 файла подключены как подмодули
(`level_tree` из `level.rs:28`, `log_capture`/`console_suggest`/`console_commands` из
`console_app.rs:46-51`). Всего `crates/gwe-app/src` — 34 файла, 35 355 строк.

| Модуль (строк) | Назначение |
|---|---|
| `main.rs` (5880) | CLI/`Config`, инициализация, `main()`, `run_headless`, `run_windowed`, обработчики событий окна, сводка/скриншот |
| `level.rs` (3553) + `level_tree.rs` (220) | Загрузка уровня: `level.geom`/`level.cform`/`level` → батчи по материалу → `WorldMesh`/`WorldTexture`/`MaterialBatch`; инстансы деревьев (`OGF_TREEDEF2`) в мировых координатах |
| `cull.rs` | Отбор по фрустуму и дальности для каждого вида, бюджеты диапазонов, статистика, скрытие подобранных предметов в цвете и тенях |
| `statics.rs` (1931) | Статические объекты из `level.spawn` + отладочный оверлей коллайдеров (`--draw-colliders`) |
| `details.rs` (899) | Инстансные детали (`level.details` трава/мусор + `build_details` атлас), `--details`/`--detail-*` |
| `npc.rs` (1896) | Декоративные скиннинг-NPC из реальных OGF+OMF (`--npcs`) |
| `player.rs` (2776), `player_step.rs` (1353), `player_clock.rs` (184) | Игрок от первого лица: математика движения, Rapier KCC, шаг/спуск по ступеням, фиксированный такт 60 Гц |
| `free_cam.rs` (358) | Свободная камера-инспектор (`--free-cam`) |
| `sim_app.rs` (391) | `SimRuntime`: свой `WorldSim`, аккумулятор 60 Гц, кольцо 4096 сэмплов тика (avg/p95/p99/max) |
| `sim_view.rs` (983) | Рендер агентов симуляции скиннинг-NPC, куллинг по дистанции/фрустуму (rayon выше порога) |
| `ui_app.rs` (581) | Экраны GlobalWar UI через UI-пасс рендера (`--ui`) |
| `ui_lua_app.rs` (1688) | Lua-UI (`--ui-lua`): retained-экраны `gwe.ui`, UI-пас + оверлейные панели |
| `hud_app.rs` (1242), `dialog_app.rs` (923), `items_app.rs` (600) | HUD+инвентарь (`--ui-hud`), панель диалога (`--dialog`), предметы/инвентарь/актор/подбор |
| `overlays_ui.rs` (371) | Панели консоли и оверлея статистики в общем UI-пассе |
| `console_app.rs` (1085) + `log_capture.rs` (281) + `console_suggest.rs` (361) + `console_commands.rs` (259) | Консоль в окне, кольцо лога (`Shift+Backquote`), подсказки, таблица команд |
| `console_host.rs` (449) | Команды подсистем (`stats`, `profile`, `cam`, `weather`, `time`, `clouds`, `water`, `net`, `lua`, …) |
| `cvars_app.rs` (1038), `cvars_runtime.rs` (421) | Реестр/архив/CLI-маппинг cvar'ов и их применение на лету |
| `stats_app.rs` (230), `os_stats.rs` (232) | Сэмплы для оверлея ФПС (`FrameSample`), статистика процесса ОС |
| `frame_pace.rs` (509) | `FramePacer` (`r_fps_cap`) и периодический лог распределения кадра |
| `input_app.rs` (462), `controls_app.rs` (99) | `AppInput`/`ActionState`, `appdata/controls.ltx`, `--bind`/`--dump-bindings`/`--reset-bindings`, общий layout привязок |
| `audio_app.rs` (313) | Бэкенд `cpal`, банк звуков из `gamedata/sounds`, `SoundDirector` |
| `gwe-net-session/src/net_app.rs` | `NetSession`: `--host`/`--connect`/`--dedicated`, handshake, ping/pong, статус `net`, репликация/игроки/интенты (21C–23A) |
| `shader_report.rs` (218) | `--report-shaders`: инвентарь blender-имён уровня и покрытие семействами GWE (без GPU) |

### `main()` — порядок запуска

По комментариям в `crates/gwe-app/src/main.rs:4031-4730`:

1. `parse_args()` (`--help` при ошибке), `--root` по умолчанию `D:\Games\GlobalWarRust`
   (`DEFAULT_ROOT`, `main.rs:62`).
2. CVars: один общий реестр (`cvars_app::new_registry()`), загрузка архива
   `<root>/appdata/gwe_settings.ltx`, применение CLI-маппингов и `--cvar` (CLI побеждает),
   синхронизация `Config` из cvar'ов; печать `cvars: N registered | M changed …`.
3. Лог (`init_logging` → `console_app::log_capture::init`), предупреждения архива в лог.
4. Синхронизация внешних WGSL в `<root>/gamedata/shaders/gwe/` и кэш компиляции — до первого
   `Renderer::new`; `--report-shaders` печатает отчёт и выходит (без GPU).
5. Пресет (`--rpreset`/`--rspec`) разбирается, пишется в лог и применяется к `Config`/
   cvar'ам, не заданным на CLI.
6. Привязки ввода: `appdata/controls.ltx`, `--reset-bindings`/`--bind`, `--dump-bindings`.
7. Загрузка уровня (CPU-декод; сцена с кубом при `--test-scene` или ошибке загрузки).
8. `--sim` (`SimRuntime`) и `--play` (`PlayerSystem`), общая физика уровня; стартовая камера
   на ближайшего агента при симуляции; затем NPC (`--npcs` или агенты симуляции).
9. UI (`--ui`), предметы/инвентарь, `--ui-hud`, `--dialog`, консоль/оверлей.
10. Сетевая сессия (`--host`/`--connect`) — после загрузки уровня (отпечаток уровня), до `--exec`.
11. `--exec` (строки/файл консольных команд), ре-синк `Config`.
12. Запуск: `run_headless` (если `--headless`) или `run_windowed` (`main.rs:4692-4697`).
13. Чистый выход: сохранение только изменённых в рантайме cvar'ов; отчёт профилировщика
    (`report_metrics` → `gwe_profiler::write_json`) при `--profile metrics|all`.

### Оконный кадр (`PlatformEvent::RedrawRequested`, `main.rs:3505`)

Порядок внутри кадра: `zone!("frame")` → `dt` (реальные секунды, `clamp(1e-4, 0.25)`) →
`net.poll()` → `RuntimeCvars::apply` (один lock + сравнение revision; при изменении —
сеттеры подсистем) → контекст действий (`Gameplay`, если курсор захвачен в игре, иначе `Menu`)
→ шаг игрока (`apply_frame`, 60 Гц; с `--sim` делит физику с симуляцией) → подбор (`E`) →
тик симуляции → анимации/NPC/детали/куллер → UI-пас/панели → `renderer.frame(Some(frame))` →
`FramePacer::wait` (`r_fps_cap`) → `request_redraw()`. При `--frames N` после N кадров —
скриншот, `print_summary` и выход.

## 7. Поток данных: ассеты → GPU

```text
<root>/gamedata/...            (диск, AssetRoot — VFS с регистронезависимым поиском)
   │  gwe-assets (LTX, VFS) + gwe-assets-xray (DDS, OGF, OMF, THM, level*, details, portal)
   ▼
CPU-декод в gwe-app: level.rs (батчи по материалу), npc.rs/sim_view.rs (скиннед),
details.rs, ui_app.rs/ui_lua_app.rs (draw-list UI), statics.rs (спавн-статики)
   │  plain CPU-структуры gwe-render: WorldMesh, WorldTexture, MaterialBatch, SkinnedMesh, UiDrawList
   ▼  gwe-rhi (контракт) → gwe-rhi-wgpu (wgpu 31): буферы/текстуры/пайплайны/биндинги
GPU: Renderer (FrameGraph на вид → пассы → Present-блит)
```

Ключевая граница: `gwe-render` **не видит** слой ассетов — он получает уже готовые CPU-структуры
(см. `crates/gwe-app/src/level.rs:1-9`). Шейдеры читаются из ресурсов игры
(`<root>/gamedata/shaders/gwe/*.wgsl`, канонические — `gwe/shaders/gwe/`), подробности и
кэш — render.md §12. Звук идёт своим путём: декод OGG/WAV на воркерах → `DecodedAudio` →
`AudioEngine::submit_sound`, в аудио-потоке только микшер (см. `gwe-audio`).

## 8. Потоки, каналы, задачи

| Где | Что происходит |
|---|---|
| Главный поток | Цикл окна winit, ввод, игрок, тик симуляции (шаг за шагом), куллинг, UI-билд, вызов `renderer.frame`, запись лога |
| Пул кодирования видов (`gwe-render`) | `rayon::ThreadPool` с числом потоков = число активных видов; каждый вид пишет свой `CommandEncoder` |
| Пул `gwe-jobs` | Собственный пул rayon + `TaskGraph` (именованный DAG, независимые ветви параллельно); используется движком, чтобы не делить глобальный пул rayon |
| Физика (`gwe-physics-rapier`) | `move_characters_batch` распараллеливает независимые перемещения; optional feature `parallel` включает rayon для island solver/broad-phase Rapier |
| Параллелизм в `gwe-app` | `level.rs:25` и `sim_view.rs:33` (`rayon::prelude`) — загрузка уровня и отбор/куллинг агентов выше порога; скиннинг-батч ≤128 идёт последовательно |
| Lua VM (`gwe-script-lua`) | Один VM на выделенном потоке; хост посылает команды и батчи событий по каналам, Lua никогда не вызывается из чужих рабочих потоков; `emit` асинхронен, `drain_events` — на потоке VM |
| Звук (`gwe-audio-cpal`) | Аудио-callback (или поток `NullAudioEngine`) эксклюзивно владеет `VoiceBank`; игровые потоки только кладут `AudioCommand` в очередь и читают `AudioEvent`; декод — на воркерах |
| Сеть (`gwe-net-udp`) | Без потоков: неблокирующий `recv` раз за кадр в `NetSession::poll`; без `--host`/`--connect` сессия не создаётся вовсе |
| ОС-статистика | Опрос ОС не чаще 4 раз в секунду (`os_stats.rs`), между замерами — последние числа |

## 9. Слои конфигурации

* **Приоритет настроек: CLI (`--флаг` + `--cvar name=value`) > архив
  `<root>/appdata/gwe_settings.ltx` > дефолт** (console.md §1). Значения с CLI ставятся через
  `set_from_cli` и в архив не пишутся; на чистом выходе дописываются только cvar'ы,
  изменённые в рантайме.
* **Пресет рендера** (`--rpreset`/`--rspec`, `gamedata/configs/rspec_<name>.ltx` +
  `shaders_new_<name>.ltx`) заполняет только не заданные на CLI настройки (`r_shadows`,
  `r_shadow_distance`, `r_shadow_pcf`, `r_tonemap`).
* **Облака:** приоритет `код игры > appdata/gwe_clouds.ltx > CLI > auto (погода)`
  (`resolve_clouds`, render.md §6.2.1).
* **Привязки ввода:** `<root>/appdata/controls.ltx` (дефолт — если файла нет; `--bind`/
  `--reset-bindings` сохраняют изменения).
* **Пресеты погоды:** `--weather <name>` → `<root>/gamedata/configs/weathers/<name>.ltx`,
  `--weather-hour`, `--weather-cycle`, `--weather-fx`.
* **Фиксированные каталоги:** канонические шейдеры `gwe/shaders/gwe/`, копия в
  `<root>/gamedata/shaders/gwe/`; кэш компиляции `<root>/appdata/shaders_cache/gwe/`.

## 10. Ошибки и логирование

* API крейтов возвращают `Result` (`RhiError`, `PhysicsError`, `XrayError`, `InputError`,
  `NetError`/`TransportError`, `ScriptError`); неподдерживаемое возвращает
  `PhysicsError::Unsupported`, а не панику. Загрузка конфигов собирает предупреждения
  (`ConfigDb::errors`/`warnings`, `ItemRegistry::warnings`, диагностики диалогов) вместо паники;
  отсутствие звукового устройства → `NullAudioEngine`; сбой загрузки уровня → процедурная
  сцена-куб.
* Логи: макросы `log` (`gwe_core::logging` — реэкспорт и `init`), в приложении —
  `env_logger` + собственный `CaptureLogger` (`crates/gwe-app/src/log_capture.rs`): каждая
  запись дублируется в кольцевой буфер для окна лога (`Shift+Backquote`), многострочные
  сообщения (включая панику) режутся построчно, panic hook пишет `panic: <message>` как ERROR
  в target `panic`. В headless-бинарях может использоваться `gwe_core::logging::init`. gwe не
  ведёт собственного файла лога — вывод идёт в stderr/stdout (перенаправляйте при необходимости).
* Фильтр: `--log-level error|warn|info|debug|trace`, переменная `RUST_LOG` имеет приоритет.

## 11. Детерминизм и стратегия тестирования

* **Unit-тесты** внутри `src` (`#[cfg(test)] mod tests`) и **интеграционные** в
  `crates/<crate>/tests/` — 24 крейта имеют каталог `tests/`, 63 файла. Статический подсчёт
  `#[test]` в `crates/**` на момент проверки — **1454**; полный прогон в этой ревизии не
  выполнялся (на `D:` не осталось места под новый target-каталог). Зафиксированные в
  `docs/changelog.md` результаты: `cargo test -p gwe-app --bin gwe` — **211**, `gwe-render` —
  134 + 5 + 8, `gwe-core` — 44 + 2 (2026-12-25).
* **`gwe-contract-tests`** пока пустой placeholder (`crates/gwe-contract-tests/src/lib.rs` — 2
  строки): контрактные тест-киты (R10) не написаны, конформность адаптеров проверяется их
  собственными тестами (`gwe-physics-rapier/tests`, `gwe-net-udp/tests`, …).
* **Детерминизм headless:** один фиксированный тик на кадр, `--fixed-time` замораживает часы
  анимаций/погоды/воды/дождя, снапшоты пишут float'ы побитово + CRC32; `gwe_net`/`gwe-net-udp`
  детерминированы (`SplitMix64`, `MemoryNetwork` с инъекцией потерь/задержек/дублей), ALife и
  навигация — детерминированный Dijkstra/A*.
* **Графические проверки** — не юнит-тесты, а воспроизводимые прогоны: `--screenshot` (пиксельная
  статистика `min/max/mean/unique_colors/non_clear`), `frame-metrics` (статистика и попарный
  diff PNG: mean abs, PSNR, доли >2/>4/>8/>16 LSB), `tools/w20_baseline.py` (набор сценариев с
  A/B-парами). «Золотых» эталонов изображения в репозитории нет; эталонных кадров X-Ray тоже
  нет (render.md §10).
* **Стенд `GlobalWar/utils/ui_sim`** (`python GlobalWar/utils/ui_sim/check.py`) — про UI
  оригинального движка (`xray-16`, Lua-редактор фракций), к коду GWE не относится; для GWE
  UI проверяется бенчмарками/тестами `gwe-ui` и `gwe-ui-xray` (см. [tools.md](tools.md)).

## 12. Технический долг (что видно по коду)

Размеры файлов `crates/**` (без `tests/`) — 183 252 строки; крупнейшие «толстяки»:

| Файл | Строк | Комментарий |
|---|---|---|
| `crates/gwe-render/src/renderer.rs` | 10 819 | Монолитный рендерер: пайплайны, пассы, погода, облака, вода, кэш present-графа — в одном файле; напрашивается распил по подсистемам |
| `crates/gwe-app/src/main.rs` | 5 880 | CLI + `main()` + два цикла + обработчики событий окна; тесты парсинга в том же файле |
| `crates/gwe-sim/src/sim.rs` | 5 564 | Весь тик мира/фазы/ECS-обвязка |
| `crates/gwe-app/src/level.rs` | 3 553 | Загрузка уровня + батчи + инстансы деревьев |
| `crates/gwe-app/src/player.rs` | 2 776 | Игрок, камера и ввод в одном модуле |
| `crates/gwe-assets-xray/src/details.rs` | 2 737 | Декомпрессия `level.details` |
| `crates/gwe-sim/src/sim_snapshot.rs` | 2 458 | Сериализация снапшотов |

Прочее:

* `gwe-contract-tests` — пустой placeholder; контрактные тест-киты (R10) не заведены.
* `gwe-physics-jolt` реализует подмножество контракта (нет character controller, constraints,
  `overlap_sphere` возвращает пустой список — `crates/gwe-physics-jolt/src/lib.rs`); рабочий
  бэкенд приложения — Rapier.
* Deferred-lite на текущих тестовых сценах не быстрее forward (render.md §9-10) — выигрыш
  ожидается на тяжёлом overdraw.
* Мультиплеер: волна 21C — только сессия (handshake/статус), репликация мира — волна 22
  (см. [net.md](net.md), `plans/25-network-mp.md`).
* Не перенесено из X-Ray r3: SSAO, volumetric, GI, MSAA, bloom/luminance, DOF/distortion/
  gasmask/nightvision, TSM, частицы, снег, `.seq`-анимации (render.md §10).
* CI (GitHub Actions и т.п.) в репозитории не настроен — в корне нет конфигурации CI
  (решение D15: «позже»).
* SDK/редакторы (`gwe-sdk`) — только план (`plans/31-sdk-editors.md`), кода нет.
