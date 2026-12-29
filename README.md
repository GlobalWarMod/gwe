# GWE — GlobalWar Engine

**Статус (после волн 44A/23B и этапа API-0, 2026-12-25): движок работает на реальных ресурсах X-Ray/GlobalWar.**
`gwe` загружает уровень (например `factory`: `level.geom` + `level.cform` + таблица материалов
`level`), рендерит его мультикамерно (forward/deferred-lite, CSM-тени, погода/небо/облака/вода/
дождь/молнии), гоняет физику игрока от первого лица (Rapier KCC + шаг по ступеням),
симуляцию мира (ECS + Rapier + GOAP, фиксированные 60 Гц), UI/консоль/оверлей, Lua-API для
модов, звук и сетевую сессию (хост/клиент). Репозиторий: `gwe` (эта папка), документация —
[`docs/`](docs/README.md), планы/спеки — [`plans/`](plans/README.md).

Проверенные числа: `--headless --sim --sim-agents 1000` — **1.162 мс/тик**; окно
`--play --shadows --npcs 50 --frames 60000 --no-vsync` — **381.6 FPS**, CPU кадра avg
**1.554 мс** (`--profile metrics`, 12 000 кадров: avg 1.246 / p95 1.679 / p99 2.188 / max
9.855 мс); старт `factory`: загрузка уровня **1.66 с**, сборка симуляции **1.62 с**, привязка
NPC **298 мс** (`docs/changelog.md`, `plans/43-perf-churn.md`). Волна 20 (`factory --play`,
1280×720, forward): 1707.5 draw calls, ΣGPU 0.3817 мс, 429 FPS (`docs/render.md` §9).
В репозитории **45 крейтов**, 102 cvar, 69 классов `CSE_*`;
`#[test]`-функций в исходниках — 2494; полный `cargo test --workspace` зелёный (**2504 passed,
0 failed, 8 ignored**; см. `docs/changelog.md`).

## 1. Цель и рамочные решения

`xray-16` (OpenXRay) — форк старого однопоточного X-Ray; наши MT-работы упёрлись в
архитектурный потолок. **GWE** — новый движок с нуля на Rust, с упором в мультипоточность,
который **читает те же ресурсы** (модели, текстуры, звуки, анимации, LTX/XML, уровни, спавны),
но не тащит код и ограничения X-Ray. `xray-16` — отдельный проект, его не трогаем.

| # | Требование | Решение |
|---|---|---|
| R1 | Язык — Rust | Rust, cargo workspace; C++ только через FFI (Jolt) |
| R2 | Мультипоточность | Контрактная модель задач/кадра, пулы `gwe-jobs`/rayon |
| R3 | Физика — не ODE | Контракт `gwe-physics`; адаптеры Rapier 0.36 (рабочий) и Jolt 5.7 (спайк, частично) |
| R4 | Звук MT | `gwe-audio` (контракт + чистый микшер) + `cpal`/`symphonia` |
| R5 | Анимации MT | Свой data-oriented сэмплер `.ogf`/`.omf` (`gwe-anim`) |
| R6 | ИИ на GOAP | Свой планировщик (`gwe-goap`), мозги/LOD (`gwe-ai`), навигация (`gwe-nav`), ALife (`gwe-alife`) |
| R7 | Совместимость ресурсов | L0 (форматы) + L1 (семантика данных); L2 (скрипты/шейдеры/UI X-Ray) — нет |
| R8 | Кроссплатформенность | Windows/Linux/macOS: `wgpu`, `winit`, `cpal` (проверено на Windows) |
| R9 | Рендер MT, мультикамера | Контракт `gwe-rhi` + адаптер `wgpu` + свой FrameGraph; `RenderView`: `Primary`, `ScopeLens`, `RearView` |
| R10 | Контрактная архитектура | Контрактные крейты + сменные адаптеры, без привязок к реализациям |
| D13 | Тик | Симуляция/физика — фиксированные 60 Гц; рендер с интерполяцией |
| — | Масштаб | 1000 NPC онлайн без просадки ниже 120 FPS |
| — | Скрипты | LuaJIT 2.1 через `mlua`, без LuaBind; классы — через userdata |
| — | Лицензия | **PolyForm Noncommercial 1.0.0** ([`LICENSE`](LICENSE)): коммерческое использование запрещено |
| — | Сейвы X-Ray | Не поддерживаем (формат свой, `gwe_world::snapshot`) |

Полный список решений и открытые вопросы — [`plans/07-decisions.md`](plans/07-decisions.md),
[`plans/03-architecture.md`](plans/03-architecture.md); архитектура кода —
[`docs/architecture.md`](docs/architecture.md).

## 2. Что реализовано (по подсистемам)

| Подсистема | Состояние | Где смотреть |
|---|---|---|
| Ресурсы X-Ray/GlobalWar | LTX, `level*`, `level.details`, OGF/OMF, DDS (BC1–BC5 + мипы), THM, OGG/WAV, UI XML/строки/шрифты, конфиги, диалоги, классы | [docs/assets.md](docs/assets.md) |
| Рендер | Виды `Primary`/`ScopeLens`/`RearView`, FrameGraph, forward и deferred-lite, HDR+тонмап (в т.ч. кривая X-Ray), CSM-тени (alpha-test кастеры), PBR-lite, погода из `weathers/*.ltx`, небо/кубокарта, облака, вода (`xray`/`high`, мутность/блики/поле воды), дождь, молнии/флейры (`--weather-fx high`), детали-трава (примятие/подводное отсечение), инстансы деревьев, cutaway-окклюзия, пресеты `--rpreset`/`--rspec`, внешние WGSL + кэш компиляции; интеграция погоды: `--weather-dynamic` (детерминированные переходы), визуалы v2 (`r_weather_visual`/`r_weather_fog*`/`r_weather_wet`/`r_weather_rain_layers`/`r_weather_gust*`), перезагрузка неба/облаков на границе часа, состояние в `Weather/Time` (дефолт 0.000 LSB) | [docs/render.md](docs/render.md) |
| CVars и консоль | Реестр из 102 cvar'ов (типы, `archive`/`runtime`), архив `appdata/gwe_settings.ltx`, приоритет CLI > файл > дефолт, консоль в окне, окно лога, оверлей ФПС (F3) и команды `weather dynamic`/`weather visual` | [docs/console.md](docs/console.md) |
| Игрок | `--play`: Rapier KCC, математика движения (4.4 / 7.2 / 8.5 м/с, брод ×0.72, листва ×0.80), предиктивный шаг/спуск (`player_step`), фиксированные 60 Гц (`player_clock`), захват курсора, подбор по `E` | [`crates/gwe-net-session/src/player.rs`](crates/gwe-net-session/src/player.rs) |
| Симуляция мира | `WorldSim`: ECS + Rapier + бюджетный GOAP, 60 Гц, навигация `level.ai`, ALife-офлайн, Lua-модули, бой (`--combat`), снапшоты с CRC32; Shot/Bullet Manager (симуляционное ядро): стрелки/патроны/перезарядка, SplitMix64-разброс/отдача, хитскан, урон через бой, пул 256 пуль/события, опциональная секция `Shots` id 8 | [docs/tools.md](docs/tools.md) §4, [docs/gameplay.md](docs/gameplay.md) §13, [`crates/gwe-sim/src/sim.rs`](crates/gwe-sim/src/sim.rs) |
| Геймплей | Предметы/инвентарь/экипировка/апгрейды, торговля, диалоги X-Ray, HUD, схемы поведения/селекторы, классы `CSE_*` | [`docs/lua_api.md`](docs/lua_api.md), `crates/gwe-items`, `gwe-dialogs`, `gwe-ai`, `gwe-configs` |
| UI | Своё retained-ядро `gwe-ui` (taffy + parley/swash), legacy-импорт GW-экранов `gwe-ui-xray`, UI-пас рендера, HUD/инвентарь/диалог/консоль/оверлей, Lua-UI (`--ui-lua`, `gwe.ui.*`) | [`crates/gwe-ui`](crates/gwe-ui/src/lib.rs), [`crates/gwe-ui-xray`](crates/gwe-ui-xray/src/lib.rs) |
| Lua API | `gwe.input`, `gwe.items`/`inventory`/`actor`/`events`, `gwe.classes`, `gwe.logic`/`gwe.ai`, `gwe.alife`, `gwe.trade`, `gwe.dialogs`, `gwe.cvars`, `gwe.ui`, `gwe.net` (RPC/события), `gwe.save` (IO/хуки, подключены к приложению в 44A) | [docs/lua_api.md](docs/lua_api.md) / [en](docs/lua_api.en.md) |
| Звук | Контракт + чистый микшер, `cpal` + `symphonia`, банк звуков и `SoundDirector` (шаги, выстрелы, эмбиент), null-фолбэк без устройства | [`crates/gwe-audio`](crates/gwe-audio/src/lib.rs), [`crates/gwe-audio-cpal`](crates/gwe-audio-cpal/src/lib.rs) |
| Ввод | Действия/контексты/привязки, `appdata/controls.ltx`, `--bind`/`--dump-bindings`/`--reset-bindings`, `gwe.input.*` | [`crates/gwe-input`](crates/gwe-input/src/lib.rs) |
| Сеть | Контракт `gwe-net` + UDP-транспорт `gwe-net-udp` + общая сессия `gwe-net-session` (`--host`/`--connect` и dedicated): handshake, отпечаток уровня, ping/pong, статус `net`; 22A–22C (репликация, предсказание/реконсиляция/интерполяция игроков, интенты/события, Lua `gwe.net.*`, HUD сети); 23A — выделенный сервер `gwe-headless --dedicated` (`--config`/`mp_server.ltx`); 23B — приоритизация/частоты/бюджет `send_budget_kbps` (52 КиБ/с), viewer по позициям игроков, коалесцинг/история, ключи `[server]`/CLI, замеры 4/8/16 клиентов × 1000 NPC (49.8–61.6 КБ/с на клиента); 23C — кооп-сценарий `factory`, реконнект в grace-окне (теги 16/17, `[server] reconnect_grace_s` 45 с), LAN-обнаружение `GWE1` (beacon 51 Б, `--lan-discover`, `[server] lan_beacon` off по умолчанию), образец `samples/mods/mp_coop`; 44E (серверная часть) — `--dedicated --save/--load` на `GWESAVE` (секции `Meta/World/Players/Items/Intents`, reconnect-сессии, legacy `GWESNAP` по пути) | [docs/net.md](docs/net.md), [`plans/25-network-mp.md`](plans/25-network-mp.md) |
| Сейвы | Ядро `gwe-save`: контейнер `GWESAVE\0` v1 (CRC32, секции, атомарные слоты), writer/reader, чистые таблицы, `gwe.save.*` в Lua; 44A — `save_app/` в `gwe-app`: секции `World/Sim`, `Player`, `Actor/Inventory/Equipment/Trade/Dialogs`, `Items`, `HUD`, `Weather/Time` (+15 полей состояния погоды), `Lua`/`LuaMeta`, слоты `appdata/saves/<slot>.gwesave`, `--save`/`--load`, консольные `save`/`load`/`saves`, хуки `on_save`/`on_load`, неизвестные опциональные секции сохраняются (Q6b), формат v1 без ломки (Q7a); 44D — меню сохранений (`--save-menu`, `savemenu`, подтверждение удаления), аддитивная секция `Preview`, F5/F9 (`quick_save`/`quick_load`), автосейв `save_autosave`/`--autosave` в слот `autosave`, `saves delete <slot>`; 44E (серверная часть) — dedicated-слоты `GWESAVE` с `Meta/World/Players/Items/Intents` | [docs/saves.md](docs/saves.md) |
| Аддоны и плагины (API-0/API-1a/API-2a) | Фундамент плана 45: `gwe-registry` (реестры/списки/слоты провайдеров/патчи с трассировкой/`EventBus`/хуки/scope/`RegistryHub`), `gwe-addon` (манифест `addon.toml` schema 1: парсер/валидатор/диагностика/JSON-schema/фикстуры; Wasm исключён Q4); API-1a — `Vfs`-слои в `gwe-assets` (`private`-маски, `$addon$`/`$addon_data$`/`$profile$`, `generation`, без слоёв = прежний `AssetRoot`), discovery/semver-резолвер/`profile.toml`/детерминированный `addon.lock`/data-патчи (`patches/*.patch.toml` → `PatchLayer`) в `gwe-addon`, `import-xray`, CLI `gwe-addon` (`validate/resolve/graph/verify-lock/hash/import-xray`) в `gwe-tools`; API-2a — доменные реестры поверх `gwe-registry` в `gwe-core` (cvar+хуки), `gwe-items`, `gwe-configs`, `gwe-classes`, `gwe-dialogs`, `gwe-input`, `gwe-sound`, `gwe-ui` (встроенные записи через `Owner::Builtin`, патчи/scope/откат); `gwe-plugin-sdk` (C ABI v1 `gwe_plugin_api.h` + генератор + Rust SDK-каркас, layout-тесты, C-фикстура gcc); осталось API-1b (интеграция `Vfs`/загрузчика в приложение/конфиги/рендер), API-2b (остальные подсистемы/команды/Lua) и API-3…API-6 | [docs/addons.md](docs/addons.md), [`plans/45-addon-plugin-api.md`](plans/45-addon-plugin-api.md) |
| Инструменты | `gwe-headless` (бенчмарки и `--dedicated` сервер), `frame-metrics`, `gwe-asset-dump`, `gwe-addon` (валидатор/резолвер/граф/пак/`import-xray`), `gwe-save-info` (read-only инспектор `.gwesave`, `--json`/`--list`), `--report-shaders`, `--screenshot`, `gwe-profiler`/Tracy, `tools/w20_baseline.py`, бенчмарки крейтов | [docs/tools.md](docs/tools.md) |

**Чего ещё нет** (честно): 44E (клиентская часть: сетевые `ObjectId` в окне, миграции), обвязка 23C в `gwe-app` (авто-реконнект, LAN-меню), API-1b (интеграция `Vfs`/загрузчика в `gwe-app`/`gwe-configs`/рендер/UIX, `AddonHost`/`addons_report.json`/команды), API-2b и API-3…API-6, интеграция Shot-ядра (ввод приложения/`bullet_fx`/звук/сеть/Lua), остатки погоды (`env_ambient.particles`/брызги/высотный туман в воде/снег, Lua `gwe.weather.*`), геймплейный паритет xray-16 по плану 46 (аттачи/HUD-руки/квесты/ALife и др.), NPC-коллизии/расстановка; SSAO/bloom/GI/MSAA/DOF/частиц/снега/`.seq`-анимаций (не перенесено из X-Ray r3); звуковых тем/sound classes X-Ray; контрактных тест-китов (`gwe-contract-tests` — placeholder); SDK/редакторов (`gwe-sdk` — только план); CI; полной поддержки L2-контента X-Ray (Lua-скрипты, шейдеры `.s`, UI-разметка) — принципиально нет.

## 3. Раскладка репозитория

```text
gwe/
├─ crates/        45 крейтов (workspace)
├─ docs/          документация движка (индекс — docs/README.md)
├─ plans/         планы, спеки, отчёты волн (plans/README.md)
├─ samples/mods/  демо Lua-моды (classes_demo, dialogs_demo, hud_demo, inventory_demo, …)
├─ tools/         w20_baseline.py — раннер сценариев/скриншотов/диффов
└─ Cargo.toml, rust-toolchain.toml (1.97.1), LICENSE, README.md
```

Крейты (все 44):

| Крейт | Зачем |
|---|---|
| `gwe-core` | Ядро: математика, часы, ID, события, логирование, реестр CVars |
| `gwe-jobs` | Свой пул rayon + `TaskGraph` (DAG задач) |
| `gwe-world` | ECS-слой (`bevy_ecs`), `SimClock`, снапшоты, демо-слайс |
| `gwe-sim` | Ядро симуляции `WorldSim`: ECS-тик, бой, ALife/Lua-мосты, снапшоты — общее для `gwe-app` и `gwe-headless` |
| `gwe-headless` | Headless-симуляция/`--dedicated` сервер (23A) + бинарь-бенчмарк `gwe-headless` |
| `gwe-platform` | Контракт окна/ввода/цикла событий |
| `gwe-platform-winit` | Адаптер платформы на `winit` 0.30 |
| `gwe-input` | Действия, контексты, привязки, `controls.ltx` |
| `gwe-classes` | 69 классов `CSE_*` (CLSID, иерархия, Lua-имена) |
| `gwe-configs` | Типизированная read-only база LTX-конфигов игры |
| `gwe-assets` | VFS над `gamedata` + парсер `.ltx` |
| `gwe-assets-xray` | Читатели форматов X-Ray: DDS, OGF, OMF, THM, `level*`, details, порталы |
| `gwe-rhi` | Контракт рендер-API (без типов бэкендов) |
| `gwe-rhi-wgpu` | Адаптер RHI на `wgpu` 31 |
| `gwe-render` | FrameGraph, виды, мультикамерный рендерер, пассы, погода/небо/облака/вода/тени |
| `gwe-tools` | Бинари `gwe-asset-dump` и `frame-metrics` |
| `gwe-goap` | GOAP: `WorldState`, `Domain`, A*-планировщик, пакетное планирование |
| `gwe-ai` | `AgentBrain`, LOD-тиры, схемы поведения NPC, селекторы |
| `gwe-nav` | Навигация по `level.ai`: A*, фильтры, бюджеты |
| `gwe-alife` | Офлайн ALife: game graph, spawn, smart terrain, отряды |
| `gwe-items` | Предметы/оружие/экипировка/апгрейды/торговля, `level.spawn`-предметы |
| `gwe-dialogs` | XML-диалоги X-Ray и движок сессии |
| `gwe-lua-api` | Lua API для модов (`gwe.*`, классы, UI, диалоги, торговля) |
| `gwe-physics` | Контракт физики (тела, коллайдеры, character controller, запросы) |
| `gwe-physics-rapier` | Адаптер Rapier 0.36 (рабочий бэкенд приложения) |
| `gwe-physics-jolt` | Адаптер Jolt (`oxijolt`), спайк: подмножество контракта |
| `gwe-audio` | Контракт аудио, чистый микшер, `NullAudioEngine` |
| `gwe-audio-cpal` | Адаптер `cpal` + декод `symphonia` (OGG/WAV) |
| `gwe-sound` | Банк звуков и `SoundDirector` (шаги, выстрелы, эмбиент) |
| `gwe-script` | Контракт скриптов (VM на своём потоке, батчи событий) |
| `gwe-script-lua` | Адаптер LuaJIT 2.1 через `mlua` |
| `gwe-anim` | Скелетная анимация OGF/OMF: сэмплер, IK, батч-скиннинг |
| `gwe-ui` | Ядро retained-UI: tree → taffy → parley/swash → draw-list; HUD, диалог, консоль, оверлей |
| `gwe-ui-xray` | Legacy X-Ray UI: XML, строки, шрифты, текстуры, layout |
| `gwe-app` | Приложение `gwe` (CLI, окно/headless, рендер, игрок, симуляция, UI, консоль) |
| `gwe-profiler` | Зоны CPU, GPU-пассы, метрики JSON/CSV, опционально Tracy |
| `gwe-contract-tests` | Placeholder под контрактные тест-киты (R10) |
| `gwe-net` | Контракт сети: протокол, сообщения, кодек, дельта-репликация, память-транспорт |
| `gwe-net-udp` | UDP-транспорт (неблокирующий, без потоков) |
| `gwe-net-session` | Общая сетевая сессия хост/клиент (21C–22C): `NetSession`, репликация, игроки/предсказание, интенты, физика уровня |
| `gwe-save` | Контейнер `GWESAVE\0`, слоты/CRC32, LE writer/reader, чистые таблицы, секция `Lua` |
| `gwe-registry` | Фундамент API аддонов (API-0): `Owner`/`Order`, `Registry<K,T>`/`ListRegistry`/`ProviderSlot`, `PatchLayer`/`AtomTrace`, `EventBus`, `HookRegistry`, `Scope`/`ScopeHandle`, `RegistryHub` |
| `gwe-addon` | Манифест `addon.toml` schema 1, парсер/валидатор/диагностика, semver, JSON-schema, фикстуры (API-0); discovery, резолвер порядка (`required/optional/load_after/conflicts/provides`), `profile.toml`/`addon.lock`/`content_hash`, data-патчи `patches/*.patch.toml`, упаковка, `import-xray` (API-1a) |
| `gwe-plugin-sdk` | Нативный C ABI v1 (API-0): `gwe_plugin_api.h` + генератор из Rust-типов, layout-тесты, `Plugin` trait/контексты Rust SDK, C-фикстура для gcc |

Граф зависимостей — [`docs/architecture.md`](docs/architecture.md) §3.

## 4. Сборка

Нужны Rust 1.97.1 (`rust-toolchain.toml`), MSVC Build Tools (Windows), `cmake`/`git`.
Toolchain и окружение — `cargo --version` (на машине разработки — `cargo 1.97.1`). У лицензии нет
ограничений на сборку, но коммерческое использование запрещено (см. LICENSE).

Диск `C:` ограничен — **сборки вести на диск `D:`** (переменная `CARGO_TARGET_DIR`
необязательна: без неё всё уходит в `gwe/target/`, что на `C:` не рекомендуется):

```powershell
# PowerShell: release-сборка приложения, target на D:
$env:CARGO_TARGET_DIR = 'D:\Games\gwe-targets\main'
cargo build --release -p gwe-app
# exe: D:\Games\gwe-targets\main\release\gwe.exe
```

```bash
# Git Bash: то же самое
export CARGO_TARGET_DIR=/d/Games/gwe-targets/main
cargo build --release -p gwe-app          # -> $CARGO_TARGET_DIR/release/gwe.exe
cargo build --release                     # все бинари (gwe, gwe-headless, gwe-asset-dump, frame-metrics, бенчмарки)
```

* Без `CARGO_TARGET_DIR` exe'шники лежат в `gwe/target/release/` (`gwe.exe`, `gwe-headless.exe`,
  `frame-metrics.exe`, `gwe-asset-dump.exe`). Отдельные инструменты: `cargo build --release -p gwe-headless -p gwe-tools`.
* Tracy-профилировщик компилируется только с feature: `cargo build --release -p gwe-app --features tracy` (`gwe-profiler/tracy`).
* Профиль `dev` — `opt-level = 1`, зависимости `opt-level = 2` (`Cargo.toml`), но замеры — только на `--release`.

## 5. Запуск

Исходники WGSL находятся в игровой папке `D:\Games\GlobalWarRust\gamedata\shaders\gwe`.
При другом `--root` движок читает `gamedata/shaders/gwe` выбранной установки.
Для тестов без корня игры на другой машине задайте `GWE_SHADER_DIR` с полным путём к этой папке.
Флаги синхронизации устарели. Движок не копирует и не перезаписывает шейдеры.
Для восстановления исходной версии 40 файлов доступна ревизия `2152aea`, каталог `shaders/gwe`.


Корень ресурсов по умолчанию — `D:\Games\GlobalWarRust` (тестовый корень: 3 уровня `factory`,
`labx8`, `fake_start`; полный контент мода — `GlobalWar/gamedata`, 37 уровней). Примеры — для
Git Bash; в PowerShell аргументы те же.

```bash
# игра от первого лица на factory
gwe --root D:/Games/GlobalWarRust --level factory --play

# только коридор/уровень, свободная камера-инспектор (WASD + мышь)
gwe --root D:/Games/GlobalWarRust --level factory --free-cam

# симуляция мира: 1000 агентов, 64 из них рисуются скиннинг-NPC
gwe --root D:/Games/GlobalWarRust --level factory --sim --sim-agents 1000 --sim-render 64

# мультиплеер-сессия: хост и клиент (пока только handshake/статус, мир не репликуется)
gwe --root D:/Games/GlobalWarRust --level factory --host --port 27015 --name Host
gwe --root D:/Games/GlobalWarRust --level factory --connect 127.0.0.1:27015 --name Client

# headless-прогон без окна со скриншотом
gwe --root D:/Games/GlobalWarRust --level factory --play --headless --frames 120 --screenshot shot.png

# headless-симуляция (без GPU): тик, фазы, бюджеты
gwe-headless --root D:/Games/GlobalWarRust --level factory --agents 1000 --ticks 300
```

По умолчанию `r_backend = auto` оставляет выбор графического API за wgpu.
Для одного запуска добавьте `--backend vulkan` или `--backend dx12` (Windows).
Для постоянного выбора задайте `r_backend` в секции `[cvars]` файла
`<root>/appdata/gwe_settings.ltx`. Смена API требует перезапуска.

Все флаги — `gwe --help` (справка в `crates/gwe-app/src/main.rs`), разбор по
подсистемам — [docs/render.md](docs/render.md) §7 и [docs/console.md](docs/console.md).
Полезные: `--weather weather_default_clear|rain|groza`, `--shadows`, `--deferred`,
`--rpreset low|default|high|extreme`, `--weather-fx high`, `--details on|off`,
`--npcs N`, `--ui <screen>`, `--ui-lua <module>`, `--dialog <id>`, `--console`,
`--showfps <off|compact|detailed|full>`, `--profile metrics --metrics-out <json>`,
`--report-shaders`, `--cvar name=value`, `--exec "<cmd; cmd>"`.

## 6. Управление (кратко)

Привязки — `gwe-input` (`crates/gwe-input/src/map.rs:92-144`), сохраняются в
`<root>/appdata/controls.ltx`; `--dump-bindings` печатает раскладку, `--bind A=B` меняет,
`--reset-bindings` сбрасывает.

| Режим | Клавиши |
|---|---|
| `--play` (Gameplay) | `W/A/S/D` (или стрелки) — движение, мышь (курсор захвачен) — обзор, `Space` — прыжок, `Shift` — бег, `Ctrl`/`C` — присед, `E` — взаимодействие/подбор, `ЛКМ`/`ПКМ` — огонь/прицел, `R` — перезарядка, `I`/`Tab` — инвентарь, `Esc` — снять захват курсора (пауза; клик или `Enter` — вернуть) |
| `--free-cam` | `W/A/S/D` — полёт, `Space`/`Ctrl` — вверх/вниз, мышь — обзор, `Shift` ×4 скорость, колесо — скорость 0.5..100 м/с, `Esc` — отпустить/захватить курсор |
| Меню/UI (контекст `Menu`) | `Enter`/`NumpadEnter` — принять, `Esc` — отмена, стрелки или `W/A/S/D` — навигация, `Tab`/`Shift+Tab` — фокус |
| Диалог (`--dialog`) | стрелки — выбор реплики, `Enter`/`Space` — сказать, `Esc` — закрыть |
| Консоль | `` ` ``/`~` (Backquote) или `F10` — открыть/закрыть, `Esc` — закрыть, `Enter` — выполнить, `Tab` — автодополнение, `Up`/`Down` — история, `PgUp`/`PgDn`/колесо — прокрутка лога, `Ctrl+C`/`Ctrl+V` — буфер консоли |
| Лог-окно | `Shift+Backquote` — окно лога (кольцевой буфер перехваченных записей, включая панику) |
| Оверлей ФПС | `F3` (при закрытой консоли) — цикл `Off → Compact → Detailed → Full`; также `--showfps <mode>` / `r_showfps` |

## 7. Конфигурация, консоль, инструменты

* **CVars** — 75 записей в реестре (`crates/gwe-core/src/cvars.rs:637-722`), таблица по подсистемам и
  маппинг флагов CLI — [docs/console.md](docs/console.md). Приоритет: CLI > `<root>/appdata/gwe_settings.ltx`
  > дефолт; в рантайме — консоль, `--cvar`, `gwe.cvars.*`.
* **Логи** — `env_logger` (`--log-level`, `RUST_LOG` перекрывает) + кольцевой буфер для окна лога;
  своего лог-файла `gwe` не пишет.
* **Инструменты** — [docs/tools.md](docs/tools.md): `frame-metrics`, `gwe-asset-dump`, `gwe-headless`,
  `--report-shaders`, `--screenshot`, `gwe-profiler`, `tools/w20_baseline.py`, бенчмарки крейтов.

## 8. Документация

| Документ | Что внутри |
|---|---|
| [docs/README.md](docs/README.md) | Индекс всей документации GWE, как читать, правила ведения |
| [docs/architecture.md](docs/architecture.md) | Архитектура: контракты/адаптеры, граф крейтов, кадр, симуляция, `gwe-app`, потоки, конфигурация, тесты, техдолг |
| [docs/assets.md](docs/assets.md) | Форматы ресурсов и парсеры, раскладка `gamedata`/`appdata`, что не поддерживается |
| [docs/render.md](docs/render.md) | Рендер: виды, forward/deferred-lite, шейдеры, погода/небо/облака/вода, пресеты, флаги, замеры |
| [docs/console.md](docs/console.md) | CVars, консоль, окно лога, оверлей ФПС, headless-конфиг |
| [docs/tools.md](docs/tools.md) | Инструменты, профилировщик, отчёты, A/B-скриншоты, бенчмарки, автотесты |
| [docs/lua_api.md](docs/lua_api.md) / [docs/lua_api.en.md](docs/lua_api.en.md) | Lua API движка для модов (ru/en) |
| [docs/net.md](docs/net.md) | Сеть: сессия хост/клиент (21C), репликация/игроки/интенты (22A–22C), dedicated/масштаб/бюджет (23A–23B), кооп-сценарий/реконнект/LAN-обнаружение (23C) |
| [docs/addons.md](docs/addons.md) | Аддоны и плагины: фундамент API-0 (`gwe-registry`, манифест `addon.toml`, C ABI v1/SDK) и API-1a (`Vfs`-слои, резолвер/профиль/`addon.lock`, data-патчи, `gwe-addon` CLI/`import-xray`) |
| [docs/changelog.md](docs/changelog.md) | Хронология изменений движка с проверочными числами |
| [plans/README.md](plans/README.md) | Планы и отчёты волн (`plans/01`…`plans/43`) — история решений и замеров |
| [gameplay.md](docs/gameplay.md), [player.md](docs/player.md), [input.md](docs/input.md), [audio.md](docs/audio.md), [ui.md](docs/ui.md), [saves.md](docs/saves.md) | Подсистемы: мир/ИИ/ALife/предметы/диалоги/физика, игрок, ввод, звук, UI, снапшоты и сейвы |

## 9. Тесты и проверки

```bash
cargo test --workspace              # unit + интеграционные (24 крейта с tests/)
cargo test -p gwe-app --bin gwe     # CLI-тесты приложения
```

Зафиксированные результаты в `docs/changelog.md` (2026-12-25): `gwe-app --bin gwe` — 211,
`gwe-render` — 134 + 5 + 8, `gwe-core` — 44 + 2. Графических «золотых» тестов нет — рендер
проверяется численно (`--screenshot`, `frame-metrics`, `tools/w20_baseline.py`), симуляция —
headless-прогонами и детерминированными снапшотами. Подробно —
[docs/architecture.md](docs/architecture.md) §11, [docs/tools.md](docs/tools.md) §10.

## 10. Связанные документы (в воркспейсе)

* [`docs/README.md`](docs/README.md) — вся документация GWE; планы и отчёты волн —
  [`plans/README.md`](plans/README.md) (`plans/01` … `plans/43`).
* [`plans/07-decisions.md`](plans/07-decisions.md) — решения и вопросы;
  [`plans/06-roadmap.md`](plans/06-roadmap.md) — фазы/волны; [`plans/25-network-mp.md`](plans/25-network-mp.md) —
  мультиплеер (D26/D27); [`plans/31-sdk-editors.md`](plans/31-sdk-editors.md) — SDK/редакторы (план).
* [`AGENTS.md`](../AGENTS.md) / [`GlobalWar/CLAUDE.md`](../GlobalWar/CLAUDE.md) /
  [`xray-16/CLAUDE.md`](../xray-16/CLAUDE.md) — правила воркспейса (в GWE сохраняем «текст через локализацию» и т.п.).

## 11. Лицензия

[PolyForm Noncommercial License 1.0.0](LICENSE) (`license = "PolyForm-Noncommercial-1.0.0"` в
`Cargo.toml`): некоммерческое использование и исходники — можно, коммерческое — запрещено.
