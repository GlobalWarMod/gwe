# Инструменты разработчика GWE

Что чем измерять: статистика и дифф кадров, прогоны-сценарии, headless-симуляция, профилировщик,
отчёты рендера, бенчмарки крейтов и как воспроизвести A/B-скриншоты. Все пути — относительно
корня репозитория `gwe/`; примеры — для Git Bash (в PowerShell `cmd args` работают так же,
просто другая кавычка экранирования). Сборка примеров — `cargo build --release` (без
`CARGO_TARGET_DIR` exe'шники лежат в `gwe/target/release/`).

## 0. Что есть (кратко)

| Инструмент | Где | Назначение |
|---|---|---|
| `gwe` (`gwe-app`) | `crates/gwe-app/src/main.rs` | Основное приложение: окно/headless, рендер, симуляция, UI, консоль. Флаги — `gwe --help` (или `main.rs:378-488`), описание — [render.md](render.md) §7, [console.md](console.md) |
| `frame-metrics` | `crates/gwe-tools/src/bin/frame_metrics.rs` | Статистика PNG и попарный дифф (mean abs, PSNR, доли >2/>4/>8/>16 LSB) |
| `gwe-asset-dump` | `crates/gwe-tools/src/main.rs` | Дамп того, что читают `gwe-assets`/`gwe-assets-xray` из корня ресурсов |
| `gwe-headless` | `crates/gwe-headless/src/main.rs` | Headless-бенчмарк симуляции: demo bench и world sim на реальном уровне, снапшоты |
| `tools/w20_baseline.py` | `tools/w20_baseline.py` | Раннер набора сценариев (`baseline`/`final`): скриншоты + метрики + A/B-диффы → `baseline.json`, `summary.md` |
| `gwe-profiler` | `crates/gwe-profiler/src/lib.rs` | Зоны CPU, метрики, GPU-пассы, опционально Tracy (feature `tracy`) |
| `--report-shaders` | `crates/gwe-app/src/shader_report.rs` | Инвентарь blender-имён уровня и покрытие семействами GWE без GPU |
| `--screenshot` | `main.rs:1874-1938` | PNG последнего кадра + пиксельная статистика в stdout/лог |
| `gwe-save-info` | `crates/gwe-tools/src/bin/gwe_save_info/` | Read-only инспектор слотов `*.gwesave` (`GWESAVE\0` v1): метаданные, таблица секций, CRC, валидность (§11) |
| бенчмарки крейтов | `crates/*/src/bin/*.rs` | Таблица в §8 |
| стенд `GlobalWar/utils/ui_sim` | вне `gwe` (мод) | Про UI оригинального X-Ray/GlobalWar, не про GWE (§9) |

## 1. `frame-metrics` — статистика и дифф PNG

```bash
# статистика одного кадра
frame-metrics w20c_clear.png
# A/B-дифф (картинки должны быть одного размера)
frame-metrics w20c_forward.png w20c_deferred.png
# JSON в stdout / в файл, без текста
frame-metrics --json --out diff.json --quiet a.png b.png
```

* Аргументы (`USAGE`, `frame_metrics.rs:29-36`): `[--json] [--out <file>] [--quiet] <a.png> [b.png]`,
  `--help`; только PNG 8-бит (RGB/RGBA/grayscale), размеры пары должны совпадать. Внешних
  бинарей не нужно — PNG декодирует крейт `png` из workspace.
* **Один кадр:** размер; по каналам R/G/B/A и `luma` — min/mean/median/max; перцентили
  luma `p5/p50/p95`; гистограмма `histogram16` (16 бинов по 16 LSB,
  `bin = min(15, floor(Y*16/256))`); доля клиппинга `>250` и `<5` (`frame_metrics.rs:471-490`).
* **Пара `a.png b.png`:** `mean abs diff` (RGB-сэмплы) и по luma, `max`, `PSNR` в дБ (`inf` для
  идентичных), доли пикселей, где максимальная разница канала >2/>4/>8/>16 LSB, и
  `differing` % (`frame_metrics.rs:507-526`).
* Luma — Rec.709 по хранимым 8-битным значениям: `Y = 0.2126 R + 0.7152 G + 0.0722 B`;
  перцентили — nearest-rank `ceil(p*n)-1` на отсортированных сэмплах (`frame_metrics.rs:15-18`).
* JSON — те же числа ключами (`luma_mean`, `luma_p5`, `clip_high_pct`, `mean_abs_diff`,
  `psnr_db`, `gt2_pct` … — `frame_metrics.rs:532-551`), его и парсит `w20_baseline.py`.

Пример текстового вывода пары:

```text
A: w20c_forward.png (1280x720)
R: min 12 mean 74.1 ...
  luma percentiles p5 ...  p50 ...  p95 ...
  histogram16 [ ... ]
  clipping >250  0.000%  <5  0.000%
B: w20c_deferred.png (1280x720)
...
diff (A vs B):
  mean abs diff 0.1234 LSB (RGB samples), luma 0.1111 LSB, max 4
  PSNR 48.700 dB (MSE 0.0012)
  pixels >2 0.100%  >4 0.010%  ...
```

(Точные значения полей — из `text_report`; числа здесь иллюстративные.)

## 2. `gwe-asset-dump` — что читается из ресурсов

```bash
gwe-asset-dump --root D:/Games/GlobalWarRust --level factory --samples 8
```

Опции (`crates/gwe-tools/src/main.rs:30-36`): `--root <path>` (обязателен: каталог с `gamedata/`
или сам `gamedata`), `--level <name>` (по умолчанию `factory`), `--samples N` (сколько
подробных образцов OGF/DDS печатать, по умолчанию 8), `--help`. Открывает корень через
`AssetRoot` и сообщает, что извлекают читатели: LTX-документы, контейнеры уровня (`level.geom`,
`level`, `level.cform`, `level.ai`, `level.game`, `level.spawn`, `all.spawn`), модели OGF,
motion-файлы OMF, текстуры DDS и описания THM; плюс сводка `MaterialResolver`/`LevelTextures`.
Полезен, чтобы проверить, читается ли конкретный файл/формат и нет ли диагностик парсера.
Без GPU.

## 3. `tools/w20_baseline.py` — воспроизводимые прогоны и A/B

Python 3, только стандартная библиотека. Запуск из корня `gwe`:

```bash
python tools/w20_baseline.py --suite baseline \
    --exe D:/Games/gwe-targets/main/release/gwe.exe \
    --root D:/Games/GlobalWarRust \
    --out-dir D:/tmp/w20c_baseline
```

| Опция | Смысл |
|---|---|
| `--suite baseline|final` | Набор сценариев (ниже), по умолчанию `baseline` |
| `--exe <path>` | Обязателен: путь к `gwe.exe` (release) |
| `--root <path>` | Корень ресурсов, по умолчанию `D:\Games\GlobalWarRust` |
| `--out-dir <dir>` | Обязателен: каталог результатов |
| `--metrics-bin <path>` | `frame-metrics` (по умолчанию рядом с `--exe` или в `PATH`) |
| `--frames N` | Кадров на сценарий (по умолчанию 120 для `baseline`, 240 для `final`) |
| `--width`/`--height` | По умолчанию 1280×720 |
| `--only a,b` | Подмножество сценариев по имени |
| `--timeout S` | Таймаут на прогон, по умолчанию 900 с |
| `--no-fixed-time` | Не добавлять `--fixed-time 1.0` (в `baseline`) |

* `baseline` (`BASELINE_SCENARIOS`, 19 сценариев: `factory`/`labx8`, тени, deferred, погода
  `weather_default_clear/rain/groza/default`, `--no-sky`/`--no-water`/`--no-clouds`/`--no-rain`,
  `--rpreset high|default|low|extreme`). Каждый прогон идёт с `--no-vsync --no-audio
  --headless --fixed-time 1.0` (если не `--no-fixed-time`) — так анимационные часы заморожены и
  повтор даёт тот же кадр (исключение — `--headless` детерминирован по шагу игрока/сима).
* `final` (`FINAL_SCENARIOS`, 18 сценариев: forward/deferred × `factory`/`labx8`, дождь/гроза,
  пресеты, `sim1000` (окно, `--play --sim --sim-agents 1000 --sim-render 64 --combat`),
  `sim10000_far900`, headless `sim1000`/`sim10000`). Базовые флаги — `--no-vsync --no-audio
  --profile metrics` (кадр 240).
* **Что делает на сценарий:** запускает `gwe <база> <флаги> --screenshot <out>/<name>.png
  --metrics-out <out>/<name>_metrics.json`, пишет лог `<name>.log`; парсит из stdout строки
  `pixels: …`, `frames: … avg frame CPU …`, `gpu pass …`, `deferred: … G-buffer … MB`,
  `sim: … tick avg …`, `shadows: …`, `world upload: …`, `screenshot: …`
  (регэкспы `RE_*`, `w20_baseline.py:109-131`); запускает `frame-metrics --json <png>` и
  для пар из таблицы — `frame-metrics --json <a> <b>`.
* **Результаты в `--out-dir`:** `<name>.png`, `<name>_metrics.json` (JSON профилировщика),
  `<name>.log`, `baseline.json` (обо всём: флаги, коды выхода, время, метрики, диффы) и
  `summary.md` (две таблицы: сценарии и диффы). Код выхода 1, если какой-то сценарий упал.
* Примеры имён A/B-пар: `factory_day_clear_shadows` vs `factory_day_clear` («shadows on vs
  off»), `*_deferred` vs forward, `--no-rain` vs дождь, `--rpreset high` vs clear.
* **Воспроизведение одного A/B вручную** (быстрее, чем весь набор):

```bash
# два кадра с замороженными часами, без vsync/звука
gwe --root D:/Games/GlobalWarRust --level factory --play --shadows \
    --weather weather_default_clear --headless --frames 120 --fixed-time 1.0 \
    --no-vsync --no-audio --width 1280 --height 720 --screenshot /tmp/fwd.png
gwe ... --deferred ... --screenshot /tmp/def.png
frame-metrics /tmp/fwd.png /tmp/def.png
```

Для сравнения «до/после» правки рендера: снять кадр до правки и после с теми же флагами
(`--fixed-time`, `--camera X,Y,Z,YAW,PITCH` фиксирует позу) и прогнать `frame-metrics`;
ориентиры «шум/не шум» из changelog: `--no-lightning`/`--no-flares` — 0.0000 LSB,
deferred vs forward — 0.12–0.25 LSB mean / PSNR 48.7–55.5 dB (render.md §9).

## 4. `gwe-headless` — симуляция и бенчмарк

Два режима (`crates/gwe-headless/src/main.rs:1-12`):

* **demo bench** (без `--level`) — агенты `gwe_world::demo` под ECS-расписанием (movement → AI →
  regen), спайк S5;
* **world sim** (`--level <name>`) — полный тик NPC на реальном уровне: тримеш `level.cform`,
  Rapier `ControllerMode::Fast`, бюджетный GOAP, фиксированный шаг 60 Гц
  (`gwe_sim::sim::WorldSim`).

**Выделенный сервер (23A)**: `gwe-headless --dedicated` — режим без рендера/GPU: `--config`
(`appdata/mp_server.ltx`), `--port/--max-clients/--name/--level/--frames/--save/--load`,
WorldSim+ALife+Lua 60 Гц, приём клиентов по протоколу v4 (`gwe-net-session`); описание — `docs/net.md` §12.

```bash
gwe-headless --agents 1000 --ticks 300 --profile metrics --metrics-out sim.json
gwe-headless --root D:/Games/GlobalWarRust --level factory --agents 1000 --ticks 300
gwe-headless --root D:/Games/GlobalWarRust --level factory --agents 1000 --combat --alife \
    --nav-floor 3.0 --save-snapshot /tmp/sim.snap --snapshot-tick 120
```

Основные опции (полный список — `gwe-headless --help`, `main.rs:168-210`):
`--agents N` (1000), `--ticks M` (300), `--hz H` (60), `--threads T` (0 = логические ядра),
`--warmup W` (1), `--profile off|metrics|tracy|all`, `--metrics-out <path>`, `--root <path>`,
`--level <name>`; world-sim: `--plan-budget N`/`--plan-budget-us U` (32 / 500),
`--nav-budget N`/`--nav-budget-us U` (32 / 500), `--nav-floor M` (3.0),
`--nav-forbid-steep`, `--nav-angle-steep D` (45), `--nav-pick-cheap`/`--nav-pick-ring`,
`--no-nav`, `--combat`, `--combat-range M`, `--combat-damage D`, `--heal-threshold H` (40),
`--alife`, `--alife-squads N` (200), `--alife-rate T` (60), `--lua <module>`,
`--lua-events N` (200), `--lua-tick-interval T` (60), `--save-snapshot <path>`,
`--load-snapshot <path>`, `--snapshot-tick N`, `--cvar name=value` (повторяемый),
`--exec <cmd|file>`.

**Отчёт** (после прогрева и `--ticks` замеренных тиков) — строки вида:

```text
tick time (ms): avg 1.162 | p50 1.100 | p95 1.600 | max 2.500 | min 0.900
total: 348.60 ms for 300 ticks (1.162 ms/tick overall, 5.00 s simulated, 860 ticks/s)
phases (avg ms/tick): sensors … | planning … | nav_request … | nav_paths … | nav_follow … |
    moves … | move_batch … | world_step … | commit … | alife … | lua … | sum …
combat-phases (avg ms/tick): combat_sensors … | combat_fire …     (при --combat)
budget: 16.667 ms/tick at 60 Hz -> avg 7.0% (headroom 14.3x), p95 …%, max …%
agent states: … (after warm-up + 300 ticks)
```

(форматы — `main.rs:1021-1100`; числа иллюстративные, фактические — по прогону.)

**Снапшоты** (`crates/gwe-sim/src/sim_snapshot.rs`): `--save-snapshot` +
`--snapshot-tick` пишут контейнер `gwe_world::snapshot` (magic, заголовок, chunked-секции,
CRC32) с секциями `Sim`, `Counters`, `Nav`, `Alife`, `Lua`, `Combat`, `Logic`; `--load-snapshot`
продолжает прогон с загруженного состояния. Lua-VM не сериализуется (модуль переоткрывается).

## 5. `gwe-profiler` и `--profile`

* Режимы (`ProfileMode::parse`, `gwe-profiler/src/lib.rs:86-100`): `off` (по умолчанию; `zone!` —
  одна предсказуемая ветка, без таймеров и аллокаций), `metrics`, `tracy`, `all`
  (синонимы: `none`→`off`, `metric`→`metrics`). В `gwe` и `gwe-headless` — флаг `--profile`,
  переменная окружения `GWE_PROFILE` (у `gwe` — фолбэк, если флаг не задан).
* `tracy`/`all` реально шлют зоны только при сборке с feature `tracy`
  (`cargo build -p gwe-app --features tracy`, `gwe-profiler/Cargo.toml`: `tracy-client 0.17.6` —
  протокол 69, под Tracy GUI 0.11.1); без feature — только CPU-метрики.
* `--metrics-out <path>` у `gwe` пишет JSON при выходе (`report_metrics`, `main.rs:4734-4752`),
  у `gwe-headless` — по завершении прогона. JSON (`to_json`): `meta` (`mode`, `frames`, `zones`,
  `gpu_passes`, `tracy_feature`, `tracy_running`, `uptime_s`), `cpu[]` (name, calls, total_ms,
  avg_ms, p50_ms, p95_ms, max_ms, min_ms), `gpu[]` (pass, view, count, …). Библиотека также
  даёт `write_csv`/`print_table`/`format_table`.
* **GPU-пассы** попадают в метрики, только если `--profile metrics|all` и адаптер
  поддерживает timestamp-запросы (`Capabilities::timestamps`/`gpu_timestamps`); иначе в
  оверлее/таблице `gpu passes n/a` (console.md §6). Строка отчёта: `gpu pass <pass> / <view>
  <n> samples | avg … ms | p95 … ms | max … ms`.
* Что смотреть: CPU-зоны (`frame`, `sim/*`, `phys/*`, `alife/*`, `assets/*`, `anim/*` и т.п.),
  GPU-пассы (`gpu pass … / Primary`: `Scene`, `Composite`, `GBuffer`, `Lighting`, `Shadow`, …).
* Примеры:

```bash
gwe --root D:/Games/GlobalWarRust --level factory --play --shadows --frames 240 \
    --no-vsync --profile metrics --metrics-out D:/tmp/frame.json
gwe --root D:/Games/GlobalWarRust --level factory --play --profile all   # + Tracy (нужна сборка с feature tracy)
gwe-headless --level factory --agents 1000 --ticks 300 --profile metrics --metrics-out sim.json
```

## 6. `--screenshot`, пиксельная статистика, `--report-shaders`

* `--screenshot <file>` (`main.rs:1916-1938`): после последнего кадра читает
  `renderer.primary_texture()` (`device.poll(true)`), сохраняет PNG (создаёт каталоги) и
  печатает в stdout и лог:
  `screenshot: <path> (1280x720, 123456 bytes) pixels: min=[r,g,b] max=[r,g,b] mean=(r,g,b) unique_colors=N non_clear=99.9%`.
  Фон для `non_clear` — `CLEAR_BG = (0.045, 0.06, 0.09)` → 8-бит `(12, 15, 23)`, отличие >4 по
  любому каналу считается «не фон» (`main.rs:1874-1914`). При `--headless` скриншот тоже
  работает (readback offscreen-кадра).
* `--report-shaders` (`shader_report.rs`): без GPU, читает `levels/<level>/level` →
  `fsL_SHADERS`, печатает: `shader report: level <name>`, строку `shader table: … entries …`,
  покрытие по семействам (`families (pipeline: supported/reserved):` с uses/names/`[supported]`/
  `[reserved]`), `coverage: X/Y uses (Z%) in families with a GWE pipeline, … reserved, … unknown`,
  `unknown names: N` (со списком), `names (uses x name [family | pipeline]):`, `level warnings: N`
  — и выходит (`main.rs:4125-4126`). Известные числа из волны 20: `factory` 99.2 %, `labx8`
  90.3 %, неизвестных имён 0.
* `--items-selftest`: скриптовая проверка подбора предмета и события `player_damaged` на старте,
  результаты пишутся в лог (`print_help`, `main.rs:480`).
* `--dump-bindings` — печатает текущую раскладку в формате `controls.ltx` и выходит;
  `--exec "cmd; cmd"` / `--exec <file>` — выполнить консольные команды на старте (в обоих
  режимах; в headless — минимальный исполнитель `set/get/toggle/cvars/reset/echo/quit`,
  console.md §7).
* `--cvar name=value` (повторяемый) — установить cvar с приоритетом CLI (в `gwe` и
  `gwe-headless`).

## 7. Воспроизводимость кадров (памятка)

1. Заморозить всё, что тикает: `--fixed-time 1.0` (или `S`), `--no-vsync`, `--no-audio`,
   для точной позы — `--camera X,Y,Z,YAW,PITCH`, для игрока — `--play --frames N` + `--headless`
   (headless-шаг детерминирован: один фиксированный тик на кадр).
2. Одинаковые `--width/--height`, `--rpreset`, погода (`--weather …`), флаги (`--shadows`,
   `--deferred`, …).
3. Снять `--screenshot <png>` (и `--metrics-out`, если нужны CPU/GPU-метрики), сравнить
   `frame-metrics a.png b.png`.
4. Если сцена с NPC — остаточный шум анимации возможен (в волне 20: mean abs diff 0.025 LSB
   на «дефолт до/после»); для чистой геометрии — `--npcs 0`, без `--sim`.
5. Для полного набора — `tools/w20_baseline.py` (§3): он сам добавляет нужные базовые флаги.

## 8. Бенчмарки и демо-бинари крейтов

Собираются как обычные бинари (`cargo run --release -p <crate> --bin <bin> -- <args>`);
имена — по `src/bin/*.rs`. У всех — свои `--help`/usage в шапке файла.

| Бинарь | Крейт | Что меряет / показывает |
|---|---|---|
| `anim_bench` | `gwe-anim` | Пайплайн скелетной анимации на реальных ассетах OGF + OMF |
| `bc_mips_bench` | `gwe-assets-xray` | Время генерации мипов BC1..BC5 (синтетика 1024×1024) |
| `bounds_bench` | `gwe-assets-xray` | Bounds / секторы / фрустум-куллинг (подготовка R-1) |
| `dds_stats` | `gwe-assets-xray` | Скан DDS-заголовков: мипы, форматы, размер base vs полной мип-цепочки |
| `portal_bench` | `gwe-assets-xray` | Портальный/секторный куллинг (R-1) |
| `audio_demo` | `gwe-audio-cpal` | Декод реальных OGG (symphonia), проигрывание через `CpalAudio`, статистика колбэков |
| `alife_bench` | `gwe-alife` | ALife на реальных данных GlobalWar/X-Ray |
| `goap_bench` | `gwe-goap` | Синтетический домен (28 действий / 8 целей) на много агентов |
| `lua_api_demo` | `gwe-lua-api` | Демо/микробенч Lua API v0 |
| `ui_lua_bench` | `gwe-lua-api` | Демо/микробенч UI-4 Lua-биндингов (`gwe.ui.*`) |
| `nav_bench` | `gwe-nav` | Навигация по реальному `level.ai` |
| `nav_options_bench` | `gwe-nav` | Опции волны 7: крутые линки, фильтры, кольцевой выбор, компоненты, аллокации |
| `jolt_bench` | `gwe-physics-jolt` | Jolt-сторона спайка S4 (сравнимые с `phys_bench` сценарии) |
| `level_bench` | `gwe-physics-rapier` | Коллизия реального `level.cform`: тримеш + капсулы + лучи |
| `phys_bench` | `gwe-physics-rapier` | Спайк S4: 200 капсул + тримеш + 2000 лучей/шаг + 20 рэгдоллов, 60 Гц |
| `script_bench` | `gwe-script-lua` | Lua-адаптер (S10): латентность вызовов, батчи событий, параллельные VM, userdata, hot reload |
| `ui_core_bench` | `gwe-ui` | Ядро `gwe-ui`: ~200-нодный экран, раскладка 1280×720…3840×2160, draw-list |
| `ui_bench` | `gwe-ui-xray` | Legacy UI на реальном дереве GlobalWar (строки/шрифты/текстуры) |

## 9. Стенд `GlobalWar/utils/ui_sim` — важно

`python GlobalWar/utils/ui_sim/check.py` существует в воркспейсе, но проверяет **раскладку UI
оригинального движка** (`xray-16`: Lua-редактор фракций/группировок в `GlobalWar/gamedata/scripts`),
а не GWE. Для GWE он не нужен и не является частью его приёмки; UI GWE проверяется тестами и
бенчмарками `gwe-ui`/`gwe-ui-xray` (`ui_core_bench`, `ui_bench`, `cargo test -p gwe-ui`).

## 10. Автотесты

```bash
cargo test --workspace            # все unit + интеграционные тесты
cargo test -p gwe-app --bin gwe   # CLI-тесты приложения (211 по changelog 2026-12-25)
cargo test -p gwe-render          # рендер (134 + 5 + 8 в той же ревизии)
```

GPU-тесты в `cargo test` не требуют окна: рендер-тесты проверяют классификаторы, пресеты,
FrameGraph-планирование, шейдерный препроцессор; тяжёлые прогоны (FPS, GPU-пассы, кадры) — через
§3-§5. Золотых эталонов изображения в репозитории нет: сравнение — только численное
(`frame-metrics`, `--screenshot`), детали — [architecture.md](architecture.md) §11.

## 11. `gwe-save-info` — read-only инспектор слотов сохранений

Бинарь `gwe-save-info` (`crates/gwe-tools/src/bin/gwe_save_info/`: `main.rs` — CLI и коды
возврата, `report.rs` — сбор отчёта, `render.rs` — текст, `json.rs` — JSON) разбирает файлы
`GWESAVE\0` v1 **только через строгий парсер `gwe-save`** (`SaveFile::parse`, `SlotManager::list`)
и ничего не пишет на диск. Формат контейнера — [saves.md](saves.md) §6.

```bash
cargo run --release -p gwe-tools --bin gwe-save-info -- appdata/saves/quick.gwesave
gwe-save-info appdata/saves/quick.gwesave --json     # детерминированный JSON
gwe-save-info --list appdata/saves                   # все *.gwesave каталога
gwe-save-info --list appdata/saves --json
gwe-save-info --help
```

Что печатается по одному файлу:

- `save`/`size`/`valid` — путь, размер, вердикт парсера; при ошибке — строка `error:`
  (человекочитаемый текст `SaveError`);
- `header` — `magic=ok|bad`, `version`, `flags` из первых 16 байт (или `absent`, если файл
  короче 16 байт);
- `crc` — `stored`/`computed` (hex) и `match=yes|no`; CRC32 (IEEE) считается независимо от
  парсера, поэтому состояние контрольной суммы видно и у структурно битого файла (`absent`,
  если файл короче 4 байт);
- `metadata` — `slot`, `display_name`, `level`, `engine_version`, `fingerprint` (32 hex),
  `tick`, `game_time_ms`, `hours`, `saved_at_ms` (+ UTC `YYYY-MM-DDTHH:MM:SS.mmmZ`),
  `created_at_ms: absent` — в v1 хранится только `saved_at_ms`;
- `sections: N` и по строке на секцию: `name`, `version`, `flags` (hex), `required`, `length`,
  `offset` (смещение в payload; каноническая раскладка = сумма длин предыдущих секций в
  порядке имён), `known` / `known_version` / `version_matches` — сверка с таблицей известных
  секций приложения (`World/Sim`, `Player`, `Actor`, `Inventory`, `Equipment`, `Trade`,
  `Dialogs`, `Items`, `HUD`, `Weather/Time`, `Lua`, `LuaMeta`, `Preview`, у всех версия 1),
  `layout=canonical|non-canonical` — действительно ли байты payload на этом смещении
  принадлежат секции;
- `payload: N bytes`, `warning: ...` (неизвестная секция, другая версия известной секции,
  неканонический порядок таблицы — это не ошибка контейнера) и `validation: OK (N section(s),
  M payload byte(s))` либо `validation: FAILED: <текст ошибки>`.

`--list <saves-dir>` идёт через `SlotManager::list` (битые слоты не ломают листинг, `.part` и
чужие расширения игнорируются) и печатает `slots: N (valid V, invalid I)` плюс строку на слот:
`slot: name=… valid=yes size=… level=… tick=… hours=… saved_at_ms=… saved_at_utc=…
display_name="…" engine_version="…"` либо `… valid=no … error="…"`. Каталог должен
существовать, иначе — ошибка I/O (код 2).

`--json` — плоский документ с фиксированным порядком полей (тот же стиль ручного писателя и
то же экранирование строк, что у `gwe-addon`): `ok`, `path`, `size`, `valid`, `error`,
`header{magic_ok,version,flags,supported_version}`, `crc{stored,stored_hex,computed,computed_hex,
match}`, `metadata{…,saved_at_utc,created_at_ms:null}`, `payload_bytes`, `section_count`,
`sections[{name,version,flags,required,length,offset,known,known_version,version_matches,layout}]`,
`warnings[]`, `validation{ok,errors[],warnings[]}`; для `--list` — `ok`, `dir`, `count`, `valid`,
`invalid`, `slots[{slot,path,size,valid,error,metadata}]`.

Коды возврата: `0` — файл валиден (или все слоты в `--list` валидны); `1` — ошибка
разбора/CRC (или в `--list` есть хотя бы один битый слот); `2` — ошибка аргументов или I/O
(нет файла, путь — каталог, нет каталога для `--list`, неизвестный флаг).

Тесты: `crates/gwe-tools/tests/gwe_save_info.rs` — 8 интеграционных (текстовый отчёт;
JSON-снимок и детерминизм; предупреждения о неизвестной секции и версии; битый CRC → код 1;
усечённый заголовок, мусор и 2-байтный файл → код 1; отсутствующий файл и каталог → код 2;
usage и `--help`; `--list` с валидным и битым слотами) плюс 3 unit-теста в самом бинаре
(разбор аргументов, UTC-формат, таблица известных секций). Прогон:

```bash
cargo test --offline -p gwe-tools -p gwe-save
```

Объём: `main.rs` 199, `report.rs` 407, `render.rs` 194, `json.rs` 204, тесты 384 строки (все
файлы ≤ 600 строк). Зависимость `gwe-save` добавлена в `crates/gwe-tools/Cargo.toml` путём
`path = "../gwe-save"`, новых внешних крейтов нет.
