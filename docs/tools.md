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
| `tools/perf_bench.py` | `tools/perf_bench.py` | Перф-бенч масштабирования `gwe-headless`: матрица агенты × потоки × повторы → `perf_results.{json,csv}`, `perf_table.md` (§12) |
| `gwe-profiler` | `crates/gwe-profiler/src/lib.rs` | Зоны CPU, метрики, GPU-пассы, опционально Tracy (feature `tracy`) |
| `--report-shaders` | `crates/gwe-app/src/shader_report.rs` | Инвентарь blender-имён уровня и покрытие семействами GWE без GPU |
| `--screenshot` | `main.rs:1874-1938` | PNG последнего кадра + пиксельная статистика в stdout/лог |
| `gwe-save-info` | `crates/gwe-tools/src/bin/gwe_save_info/` | Read-only инспектор слотов `*.gwesave` (`GWESAVE\0` v1): метаданные, таблица секций, CRC, валидность (§11) |
| бенчмарки крейтов | `crates/*/src/bin/*.rs` | Таблица в §8 |
| стенд `GlobalWar/utils/ui_sim` | вне `gwe` (мод) | Про UI оригинального X-Ray/GlobalWar, не про GWE (§9) |

## 0.1. `gwe`: строгая загрузка мира и строка `run-outcome:` (план 90, L2, волна 90A)

Требования запуска выводятся из командной строки **до** чтения ресурсов
(`RunRequirements::from_config` в `crates/gwe-app/src/main.rs`). Если команда
запросила уровень или игру (`--level`, `--play`, `--sim`, `--free-cam`,
`--save`, `--load`, `--save-menu`, `--host`, `--connect`) и не задан
`--test-scene`/`--allow-fallback`, запуск **строгий**: отсутствие запрошенного
мира (например, несуществующий `--level`) — ошибка `strict level: ...` и **код
выхода 2 до установки мира и создания рендерера**, без тихой подмены на процедурную сцену. Окно загрузки к этому моменту уже может быть открыто.

| Флаг / режим | Поведение |
|---|---|
| `--test-scene` | сознательный диагностический режим: процедурная кубическая сцена, ресурсы уровня не читаются |
| `--allow-fallback` | при отказе загрузки запрошенного уровня рисуется диагностическая процедурная сцена; в итоге `outcome=fallback`, причина — в `fallback_reason` |
| без флагов уровня/игры (только рендер) | как раньше: при отказе загрузки уровня — процедурная сцена, но итог честно помечается `outcome=fallback` |

В конце каждого запуска (успех, ошибка, отмена, fallback) печатается и
логируется одна машиночитаемая строка JSON:

```text
run-outcome: {"requested_level":"labx8","actual_level":"labx8","fallback_reason":null,"player":true,"sim":true,"lua":false,"frame_count":55,"outcome":"ok"}
```

* `requested_level` — `--level <name>`, `"default"` для выбора по умолчанию или
  `null` при `--test-scene` без `--level`;
* `actual_level` — имя реально загруженного уровня или `null` (процедурная сцена);
* `fallback_reason` — текст ошибки загрузки, если сработал диагностический
  fallback, иначе `null`;
* `player`, `sim`, `lua` — были ли активны игрок (`--play`), симуляция (`--sim`)
  и Lua UI (`--ui-lua`/overlay);
* `frame_count` — число представленных кадров;
* `outcome` — `ok` (запрошенный мир и режим отработали), `fallback` (процедурная
  диагностическая сцена вместо уровня), `cancelled` (выход до первого
  представленного кадра), `fatal` (ошибка, включая строгий отказ загрузки мира).

Строка входит в `gwe --help`; поля стабильны для скриптов приёмки.

См. также [стресс-тест NPC, временную шкалу окна и проверку видимости H0](#stress-runner).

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

Опции (`crates/gwe-tools/src/main.rs:37-43`): `--root <path>` (обязателен: каталог с `gamedata/`
или сам `gamedata`), `--level <name>` (по умолчанию `factory`), `--samples N` (сколько
подробных образцов OGF/DDS печатать, по умолчанию 8), `--strict` (строгий режим проверки, см.
ниже), `--help`. Открывает корень через
`AssetRoot` и сообщает, что извлекают читатели: LTX-документы, контейнеры уровня (`level.geom`,
`level`, `level.cform`, `level.ai`, `level.game`, `level.spawn`, `all.spawn`), модели OGF,
motion-файлы OMF, текстуры DDS и описания THM; плюс сводка `MaterialResolver`/`LevelTextures`.
Полезен, чтобы проверить, читается ли конкретный файл/формат и нет ли диагностик парсера.
Без GPU. Информационный режим всегда возвращает код 0 и печатает не более 40 сообщений
(`Errors`); успех/неуспех поставки он не определяет — для этого есть строгий режим.

### Строгий режим `gwe-asset-dump --strict` (планы 81 и 89b)

```bash
gwe-asset-dump --strict --root D:/Games/GlobalWarRust --level factory --json --samples 5
```

Код в `crates/gwe-tools/src/asset_dump/` (`model.rs` — модель диагностик и эталон,
`scan.rs` — обход теми же читателями `gwe-assets`/`gwe-assets-xray`, `report.rs` — CLI,
текстовый и JSON отчёты, коды возврата). Информационный режим не меняется; строгий — отдельный
путь по флагу `--strict`.

| Опция | Смысл |
|---|---|
| `--strict` | строгая проверка вместо информационного дампа |
| `--root <path>` | корень ресурсов (каталог с `gamedata/` или сам `gamedata`) |
| `--level <name>` | ожидаемая карта под `levels/`, по умолчанию `factory`. Флаг можно повторять. Отсутствие каталога даёт `level.not_found` и код 1 |
| `--timings` | отдельная строка JSON в stderr с идентификатором запуска и временем этапов в мс |
| `--manifest <file>` | новый файл инвентаризации, включая контрольные суммы содержимого. Существующий файл не заменяется |
| `--samples N\|all` | сколько примеров диагностик печатать (`0` — ни одного, `all` — все уникальные; по умолчанию 5). Влияет только на вывод: счётчики и JSON-список диагностик от выборки не зависят |
| `--json` | машинно-читаемый отчёт (JSON) в stdout вместо текста |
| `--profile <id>` | идентификатор профиля в манифесте и в сопоставлении с эталоном (по умолчанию `gw-default`) |
| `--baseline <file>` | файл эталона/исключений (TSV, см. ниже) |
| `--require kind:stage` | добавить обязательный этап (повторяемый), например `--require omf:parsed`; по умолчанию обязательны `level:parsed`, `ogf:parsed`, `dds:parsed` |
| `--help` | справка (код 0) |

**Единица учёта.** Пара `(ресурс, этап, вложенный ID, код причины)`. Один отказ на такую
четвёрку; повтор того же отказа только увеличивает `occurrences` и не создаёт вторую
диагностику. Вложенный ID — узел/чанк/движение/ссылка: `chunk:0x1234`, `motion[3]:run`,
имя текстуры, путь include; у файловых отказов пустой. Этапы (`stage`): `discovered`,
`read`, `parsed`, `references`, `prepared`, `values`. Тяжесть: `error` (обязательный отказ,
влияет на вердикт) и `warning` (отклонение, вердикт не меняет).

**Статусы этапа и итог файла.** У файла на каждом этапе один статус (берётся самый тяжёлый):
`passed` → `not_checked` → `absent_profile` → `replaced` → `partial` → `skipped_limit` →
`unsupported` → `failed`. Итог файла — самый тяжёлый статус по его этапам; диагностики хранятся
отдельно. «Пропуск обязательного этапа» (`partial`, `skipped_limit`, `absent_profile`,
`not_checked` на этапе из `required_stages`) даёт ошибку `stage.not_passed`; `unsupported`
(читатель не поддерживает формат) и `failed` (уже со своей диагностикой) — нет.

**Покрытие строгой проверки** `configs/**/*.ltx`
(чтение, разбор, `#include`; `missing_includes` — ошибка `config.missing_include`);
`levels/<level>/level.geom|level|level.geomx|level.cform|level.ai|level.game|level.spawn`
(отсутствующий файл — `absent_profile`; `level.geomx` — только контейнер чанков, хвост — ошибка
`level.geomx_tail_error`; `level.ai` — только заголовок, чтение префикса `partial`; ссылки на
текстуры и лайтмапы — `mat.texture_missing` / `mat.lmap_missing`, `LevelTextures::scan`);
`spawns/all.spawn` (заголовок и объекты через `SpawnFile`, проверка секций через `ConfigDb`);
`meshes/**/*.ogf` (разбор, `ogf.parse_warning`, `ogf.unknown_chunk` с ID `chunk:0x..`);
`meshes/**/*.omf` (разбор; `walk_error` движения — ошибка `omf.motion_walk_error`, файл **не**
считается разобранным успешно); `textures/**/*.dds` + `levels/<level>/**/*.dds` +
`meshes/**/*.dds` (только заголовок: формат вне поддержки — `unsupported` на этапе `values`,
усечённая цепочка мипов — предупреждение `dds.mip_chain_truncated`; тело DDS в строгом режиме
не декодируется); `textures/**/*.thm` (разбор). Каждый этап `prepared`/`values`, который
инструмент не выполнял, помечается `not_checked`.

**Коды возврата:** `0` — условия профиля выполнены (нет новых ошибок); `1` — есть новый
обязательный отказ или регрессия (ошибка, не покрытая эталоном); `2` — неверные аргументы,
недоступный корень, ошибка чтения эталона или незавершённое обследование (ошибка листинга
каталога `survey.list_error`, ресурс из эталона не найден в корне `survey.missing_resource`).
`failed <= 5` больше не критерий успеха.

**JSON-отчёт** (компактный, без абсолютных локальных путей, детерминированный порядок):
`schema` (`gwe-asset-check/1`), `schema_version`, `engine_version`, `manifest` (`profile`,
`level`, `root` — только имя каталога, `run_id` — FNV-1a 64 от версии схемы/движка, профиля,
карты, обязательных этапов и отсортированного списка ресурсов с размерами, `samples`,
`required_stages`, `resources`, `bytes`, `baseline`, `verdict`), `stage_table` (строки
`kind`/`stage`/`counts` по всем восьми статусам/`total`), `files` (итоговые статусы файлов),
`counts` (`diagnostics_unique`, `errors`, `warnings`, `occurrences`, `excused`, `new_errors`,
`new_warnings`, `examples`), `diagnostics` (полный список уникальных: `resource`, `stage`,
`nested`, `code`, `severity`, `message`, `occurrences`, `excused`), `baseline` (`label`,
`entries`, `matched`, `stale`), `verdict` (`pass`/`fail`/`incomplete`), `exit_code`.
Время выполнения в JSON не входит.

**Эталон и исключения** (`--baseline`, TSV, `#` — комментарий, колонки через табуляцию):
`profile<TAB>stage<TAB>code<TAB>resource[<TAB>заметка]`. Совпадение — только по всем
четырём полям сразу; счётчиков «до N пропусков» нет. Диагностика с совпавшей строкой
помечается `excused: true` и не влияет на вердикт; строка текущего профиля, которой ничего не
соответствует, фиксируется как предупреждение `baseline.stale_entry` (исчезнувшее исключение);
строки других профилей игнорируются. Если ресурс из строки эталона вообще не обнаружен в
корне, обследование считается незавершённым (`survey.missing_resource`, код 2). Без эталона
строгий режим работает от порога (любая необъяснённая ошибка — код 1).

В режиме поставки с `--manifest` для исключений текущего профиля нужны семь полей TSV. Укажите профиль, этап, код, ресурс, непустое примечание об ответственном и условии снятия, точный `nested` из JSON (может быть пустым) и версию движка. Так исключение для одной текстуры карты не скрывает пропажу соседней. Для отсутствующей карты, коллизии путей, сбоя контрольной суммы и превышений лимитов OGF исключения отключены. Прежние строки из четырёх или пяти полей принимаются в обычном режиме `--strict`.

#### Манифест после экспорта

```bash
gwe-asset-dump --strict --root D:/Games/GlobalWarRust --level factory --level labx8 --manifest delivery.json --json --samples all --timings > check.json 2> timings.jsonl
```

Два документа связаны полем `run_id`. В этом режиме идентификатор учитывает содержимое файлов. Для воспроизводимого сравнения укажите один профиль и неизменяемое дерево поставки. Коды возврата относятся к проверке содержимого. При коде 1 оба отчёта всё ещё пригодны для поиска причин. При ошибке вывода код 2, файл может быть неполным. При повторном запуске укажите другой путь.

В `gwe-delivery/2` перечислены карты и ресурсы одного слоя `gamedata`. У каждого есть ключ в нижнем регистре ASCII, исходный виртуальный путь, размер, FNV-1a 64 и шесть статусов. Для отсутствующего файла контрольная сумма равна `null`. Коллизия путей после нормализации считается ошибкой. Обход общих деревьев проводится один раз. Включение манифеста требует полного чтения DDS для контрольных сумм. Обычный строгий запуск читает только их заголовки.

- Для OGF поле `vertices` суммирует вершины частей. В `parts` записаны путь узла, шейдер, ключи базовых DDS, шаг вершины в байтах, число и размер вершин и 16-битных индексов. Каждая строка `windows` содержит начало в индексах, число вершин и треугольников одного окна PM. Окна могут пересекаться. Складывать их для оценки одного кадра нельзя. Для статической части без окон число целых треугольников равно `indices / 3`.
- `unique_dds_file_bytes` учитывает каждый найденный путь один раз внутри модели. Между моделями дедупликация выполняется по `key`. У DDS указаны формат, размеры, мипы, байты первой поверхности по цепочке, количество ссылок из частей моделей и список карт с числом разрешённых ссылок. Для кубов, массивов, выравнивания и реальной резидентности нужны отдельные измерения GPU.
- Лимит чтения одного OGF в этой утилите составляет 256 МиБ. Превышение даёт `ogf.size_limit`. Для сканирования полного набора карт нужно передать все имена. Генератор не определяет автоматически, какие карты и слои должны входить в поставку. Замеры потребителей и GPU, многослойная проверка и бюджет общего времени обхода остаются в плане 81.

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

### Загрузка и многопоточные прогоны

Во время обычного оконного запуска `gwe` выводит время от входа в процесс до создания окна, готовности компонентов, возврата первого кадра из present и разрешения локального управления. Последняя отметка требует фокуса и захвата мыши. Команды `--exec` и диагностическая сцена используют отложенное окно. При закрытии в процессе загрузки результат не устанавливается.

| Переменная среды | По умолчанию | Назначение |
|---|---:|---|
| `GWE_WORLD_RAM_MIB` | 3072 | Лимит учтённых данных уровня на CPU в МиБ |
| `GWE_WORLD_VRAM_MIB` | 3072 | Лимит полезных данных геометрии и материалов на GPU в МиБ |
| `GWE_UPLOAD_MIB` | 64 | Общая квота порции передачи геометрии и текстур при старте сцены в МиБ |
| `GWE_TEXTURE_MIP_BIAS` | 0 | Пропуск верхних уровней детализации DDS, максимум 12 и в пределах доступной цепочки |

Для лимитов нужны целые положительные значения. Отдельная диагностическая сборка `cargo build --release --locked -p gwe-app --bin gwe --features alloc-report` добавляет счётчики выделений Rust в `memory: rust`. Учитываются запрошенные размеры. Резерв нативных библиотек, VRAM и физический рабочий набор процесса измеряются отдельно.

При обычном оконном запуске отметка `startup: models` появляется после подготовки моделей и статического XML-экрана (`--ui`) на фоновом потоке. Отметка `startup: gpu` включает также создание рендерера, загрузку мира, травы, моделей и UI. Обе отметки показывают время от старта процесса. Во время этих этапов окно продолжает принимать события. Закрытие отменяет публикацию сцены. Уже начатый системный вызов, декодирование ресурса или команда GPU могут завершиться позже.

Квота `GWE_UPLOAD_MIB` общая для мира, травы, NPC и экипировки, оружия, рук, тела, маски оптики и XML-экрана. Данные вершин и индексов передаются частями до меньшего из квоты и 16 МиБ. На little-endian загрузчик мира передаёт участки исходных массивов вершин и индексов прямо в RHI. Для скелетных моделей промежуточный буфер упаковки на CPU содержит только текущую часть, минимум одну вершину. В wgpu крупные текстуры разбиваются по уровням детализации и целым строкам, для BC по строкам блоков 4×4. Готовая текстура публикуется после отправки всех частей. При квоте меньше одной строки она получает отдельную порцию. Реализация RHI без поддержки разбиения отправляет всю цепочку за раз. В обычном окне очередная порция привязана к перерисовке, при отсутствии перерисовок продвижение разрешается по таймеру через 32 мс. В `--headless` и при отложенном создании окна такой задержки нет. При смене порции очередь отправляется без ожидания завершения всей работы GPU. Квота не ограничивает суммарную VRAM, время кадра, работу Lua UI или обновления во время игры.

Для проверки задайте `GWE_UPLOAD_MIB=8` в окружении процесса и запустите `gwe --headless --root <путь-к-GlobalWar> --level factory --play --sim --sim-agents 1000 --sim-render 64 --details on --body-rig --weapon wpn_ak74_n --ui maingame_16 --frames 4`. Убедитесь по журналу, что нужные ресурсы загружены и `run-outcome` сообщает об успехе. Для проверки отмены уберите `--headless` и закройте окно в фазе `models` или `gpu`. Ожидается исход `cancelled` без кадров игры.

- `memory: upload` описывает только мир. `memory: scene upload` включает его в общий итог. Числа из двух строк складывать не нужно.
- `quota` и `largest` показывают лимит и самую большую порцию в байтах. `rounds` считает порции, `oversized` — порции с неделимым блоком сверх лимита. Это показатели допуска данных к отправке. Они не измеряют завершение копирования на GPU.
- `world_bytes` и `attachment_bytes` разделяют учтённые байты мира и дополнений. `attach_ms` измеряет время от окончания загрузки мира до завершения подготовки дополнений, включая работу CPU и ожидание порций.

При тестировании камер `tools/stress_runner.py` и `tools/mt_baseline.py` проверяют запрошенную ширину, доступные процессоры, резерв на запись команд и размер фактического пула. Например, на 24 процессорах при запросе 24 и трёх камерах получается 21 поток Rayon и 3 потока записи. Для ограниченной по числу кадров локальной симуляции с `--net-auto-move` синтетическое движение допускается в фоновом окне. Обычный ввод по-прежнему требует фокуса. Консоль и модальные окна блокируют управление. Перед сравнением проверьте `paused`, количество тиков и пропуски в `tools/mt_window.py`.

При F9 чтение и проверка идут на отдельном потоке. Игра приостанавливает локальное управление, продолжает обрабатывать события окна и принимает отмену через Esc. Подтверждение замены состояния остаётся на владельце мира. При запуске с `--load` для чтения используется тот же механизм, что и при загрузке уровня. Если одновременно нажать F5 и F9, учитывается порядок событий. Ошибка записи препятствует автоматическому откату на прежнюю версию.

Для чтения слота из `GWE_WORLD_RAM_MIB` вычитаются известные буферы сцены, очереди записи и неизвестных секций. Четверть остатка за вычетом одного байта ограничивает размер файла с учётом параллельно живущих копий при проверке. Действует также предел формата. В диагностической сборке `memory: rust phase=slot-load` сообщает базовый, пиковый, дополнительный и конечный объём выделений Rust по всему процессу в байтах.

В режиме симуляции `gwe-headless` строка `queues` показывает, на каком тике 50, 95 и 100 процентов исходной группы прошли хотя бы одну попытку планирования. Учитываются прогрев и неудачные попытки с целью. При восстановлении и до достижения порога выводится прочерк. `max_age` и `max_nav_age` — максимальный возраст ожидающей заявки за прогон в тиках. Строка `workload` показывает состояние на последнем тике.

Строки `gpu cascade` показывают время отдельных карт теней для каждого вида. Значения уже входят в `gpu pass … Shadow`. Повторно складывать их с общим временем нельзя.

[Первая серия измерений](../plans/111-remaining-work-roadmap.md#acceptance3) · [Повторная проверка](../plans/111-remaining-work-roadmap.md#stage3finish)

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

## 12. Перф-бенч масштабирования (`tools/perf_bench.py`)

Воспроизводимый замер того, как `gwe-headless` (§4) масштабируется по `--threads`: прогоняет
матрицу «режим/уровень × агенты × потоки × повторы», парсит **фактический** вывод бинаря и пишет
сводные таблицы, CSV и JSON. Python 3.8+, только stdlib, Windows/Linux/macOS. Ничего в
`crates/**` не меняет и в репозиторий не пишет (результаты — в `--outdir`, по умолчанию
`$PI_SCRATCH_DIR/perf-bench`, иначе `./perf_out`). Подробные замеры и выводы — план
[../plans/51-perf-bench.md](../plans/51-perf-bench.md).

```bash
# быстрый набор: 1000/5000 агентов × потоки 1,4,16 × 1 повтор, 100 тиков, warmup 10, factory
python tools/perf_bench.py --quick

# полная матрица (world sim): 1000/5000/10000 × 1,2,4,8,16,0 × 5 повторов, 300 тиков, warmup 30
python tools/perf_bench.py --mode world --levels factory,labx8 \
    --agents 1000,5000,10000 --threads 1,2,4,8,16,0 --ticks 300 --warmup 30 --repeats 5

# demo bench (без --level) + world factory, свои флаги и каталог результатов
python tools/perf_bench.py --mode both --levels factory --flags "--alife --combat" \
    --outdir "$PI_SCRATCH_DIR/perf-bench/combat"

# только показать команды матрицы / пересчитать отчёты из сохранённого JSON
python tools/perf_bench.py --mode world --list
python tools/perf_bench.py --from-json "$PI_SCRATCH_DIR/perf-bench/factory/perf_results.json"
```

Опции: `--binary <path>` (по умолчанию `$GWE_HEADLESS` → `D:/Games/gwe-targets/main/release/gwe-headless.exe`
→ `target/release/gwe-headless` → `PATH`), `--root <path>` (`D:/Games/GlobalWarRust`), `--mode demo|world|both`,
`--levels factory,labx8`, `--agents 1000,5000,10000`, `--threads 1,2,4,8,16,0` (`0` = все логические ядра),
`--ticks N` (300), `--warmup W` (30), `--repeats R` (2), `--profile off|metrics|tracy|all` (`metrics` —
включает зоны и `--metrics-out`), `--flags "..."` (доп. флаги `gwe-headless`, напр. `--alife --combat`,
`--no-nav`, `--plan-budget 128`), `--outdir <dir>`, `--timeout S` (на прогон, 900 с),
`--json/--csv/--markdown` (по умолчанию пишутся все три формата), `--dry-run`, `--list`,
`--from-json <perf_results.json>` (переагрегация без запуска бинаря), `--quick`; длинный протокол
установившейся нагрузки (план 53 M3/M4): `--steady`, `--steady-window N` (120, минимум 120),
`--steady-max-ticks N` (3600), `--steady-tol P` (2.0 п.п.), `--steady-start N`, `--steady-step N`,
`--steady-min-ticks`, `--steady-collect N` (1800, минимум 1800, `0` — выключить), `--plan-budget N` (32).

Как идут прогоны: каждый — отдельный процесс `gwe-headless --agents A --ticks N --warmup W --threads T
--profile metrics --metrics-out <runs/<tag>/metrics.json>` (для world ещё `--root … --level …`);
переменные `RAYON_NUM_THREADS`/`GWE_PROFILE` из окружения вычищаются, чтобы `--threads` был
единственной ручкой. Таймаут, ненулевой код, отсутствие строки `tick time` → прогон помечается
`failed` (пишутся `stdout.txt`/`stderr.txt`), матрица продолжается; код возврата 1 — если были
неудачные прогоны.

Длинный протокол `--steady` (план 53 M3/M4, только world). Бинарь печатает только итог за процесс,
поэтому стартовое окно, окна проверки и окно сбора — **отдельные процессы**
`gwe-headless --warmup W --ticks <окно>`: окно измеряет тики `W+1 … W+окно`, а строка `workload`
описывает состояние мира после последнего измеренного тика. Стартовое окно — `--warmup 0`;
кандидаты на установившийся режим — пары соседних окон `(x, x+окно]` и `(x+окно, x+2·окно]`;
первая пара начинается с минимального числа тиков первого обхода GOAP (`ceil(агенты / план-бюджет)`:
32 / 157 / 313 для 1000 / 5000 / 10000 при 32 планах за тик), после неудачной пары шаг растёт
геометрически (`окно, 2·окно, 4·окно, …`; `--steady-step` — фиксированный шаг), последняя пара
заканчивается ровно на `--steady-max-ticks` (3600). Пара засчитывается, когда в обоих окнах первый
обход GOAP завершён (`planned_ever >= alive > 0`) и доля действующих планов
(`with_plan / alive × 100`) отличается не больше чем на `--steady-tol` п.п. (2.0). После стабилизации
измеряется **окно сбора** `--steady-collect` тиков (1800) от тика стабилизации — именно его числа
попадают в сводку (`steady_source: collect`); без него берётся 120-тиковое окно обнаружения
(`steady_source: detect`). Если за 3600 тиков стабилизации нет, трасса окон сохраняется, причина
пишется в `reason`, группы помечаются `steady_reached: false` и окно сбора не запускается. Повторы
чередуются: вся матрица проходит один раз на повтор. Окна — разные процессы, поэтому совпадают по
нагрузке и времени, но не тик-в-тик (см. недетерминизм `WorldSim`, план 53 M1).

Что парсится (форматы — `crates/gwe-headless/src/main.rs`, demo и world):
`tick time (ms): avg | p50 | p95 | p99 | max | min` (группа `p99` опциональна — бинарь до M1 её не
печатает, тогда `p99_ms` = `null`), `total: … ms for … ticks (… ticks/s)`, `budget: … % … headroom …x`,
`phases (avg ms/tick): …`, `combat-phases (avg ms/tick): …`, `load : read=… body=… spawn=…`,
`spawn : agents=…`, `counters : …`, шапка `… N Rayon worker threads` для мира (в ECS сохраняется `… N ECS worker threads`) с бюджетами
`plan budget N plans / U us per tick` и `nav budget N paths / U us per tick`, строка мира
`workload : tick=… | agents=… alive=… online=… bodies=… | planned_ever=… with_plan=… plan_processed=…
plan_backlog=… plan_age_max=… | nav_waiting=… nav_age_max=… nav_processed=… | in_combat=… moved=… |
unique_agents=… unique_planned_ever=…` (план 53 M3; состояние последнего измеренного тика) и JSON зон
`gwe-profiler` (`meta`, `cpu[]`: name/calls/total_ms/avg_ms/p50_ms/p95_ms/max_ms/min_ms). Старый лог
без `p99` и без строки `workload` разбирается без ошибок: соответствующие поля — `null`; неизвестные
`key=value` сохраняются, нечисловые значения игнорируются, расхождение шапки и строки `workload`
(напр. `agents=`) пишется в `workload_mismatch` и прогон не валит.

Что считается на ячейку `(mode, level, agents, threads)`: mean/min/max/median по повторам для
`tick avg/p50/p95/p99/max/min`, `total`, `ticks/s`, `budget %`, `headroom x`; throughput (`ticks/s`,
`agents/s = agents × ticks/s`, `µs/агент-тик`); фазы (mean мс/тик); зоны (mean `avg_ms` по вызовам);
счётчики `workload` (mean/min/max/median каждого из 17 полей и производная доля действующих планов
`with_plan / alive × 100`; в `perf_table.md` — §7); масштабирование относительно `--threads 1`:
`speedup = t(1)/t(T)`, `efficiency = speedup / T` (T — фактическое число потоков пула из шапки бинаря;
`--threads 0` подписывается «all logical cores»), `overhead = t(T) − t(1)` в мс и %; доля сериального
по Amdahl: свободная МНК `1/speedup = a + b·T` (a, 1−b, R²) и однопараметрическая
`1/speedup = s + (1−s)/T` (`s_fit`, `R² fit`). В `--steady` ячейка — цепочка окон одного повтора:
стартовое окно, окно обнаружения, окно сбора (`perf_table.md` §8), плюс трасса всех окон с вердиктом
каждой пары.

Выходы в `--outdir`:

| Файл | Что внутри |
|---|---|
| `perf_results.json` | `meta` (бинарь, его SHA-256 и mtime, CPU, ядра, версия Python, `ticks/warmup/repeats/profile/flags`, `steady`), `groups[]` (агрегаты), `scaling[]`, `amdahl[]`, `steady[]` (сводка окон), `runs[]` (сырые прогоны с полями `workload`, `role`, `window`) |
| `perf_results.csv` | одна строка на ячейку: метрики + speedup/efficiency/overhead (mean, median, min) + `wl_*_mean` по полям `workload` |
| `perf_runs.csv` | одна строка на процесс: `ok`, код возврата, `wall_s`, `tick_*`, `window_from/to`, `wl_*`, `workload_mismatch`, пути к `stdout`/`stderr`/`metrics` |
| `perf_steady.csv` | `--steady`: одна строка на повтор — `steady_reached`, `steady_at_tick`, `reason`, `steady_source`, окна обнаружения и сбора, стартовое и устойчивое окна (avg/p95/p99/max + счётчики) |
| `perf_windows.csv` | `--steady`: одна строка на измеренное окно — роль (`start`/`probe`/`collect`), границы тиков, `tick_*`, счётчики, вердикт пары |
| `perf_table.md` | таблицы: агрегат по ячейкам, масштабирование, Amdahl, фазы world sim, зоны профилировщика, неудачные прогоны, §7 счётчики `workload`, §8 окна `--steady` |
| `runs/<mode>_<level>_a<agents>_t<threads>_r<repeat>[_w<warmup>][_<role>]/` | `stdout.txt`, `stderr.txt`, `metrics.json` (JSON зон `--metrics-out`) |

Замечания: `--threads 0` (дефолт `gwe-headless`) = все логические ядра, и это не всегда быстрее
(в demo bench `--threads 1` быстрее в разы). Машина может быть общей: смотрите `min`/`median`
(в `perf_table.md` есть и диапазон `[min–max]`), `--repeats ≥ 3`, а прогон, выбившийся из соседей
больше чем на ~10 %, перезапускайте; при фиксации результатов сохраняйте SHA-256 бинаря (он в
`perf_results.json`).

<a id="stress-runner"></a>

## 13. Графический стресс-тест и повтор команд

[План 111, пакет 0A](../plans/111-remaining-work-roadmap.md#p0a). Нужны собранный `gwe`, Python 3 и распакованные ресурсы. Инструмент использует стандартную библиотеку Python. В PowerShell путь к бинарнику задаётся для своей сборки.

```powershell
$exe = Join-Path $env:CARGO_TARGET_DIR 'release/gwe.exe'
$flags = @('--exe', $exe, '--root', 'D:/Games/GlobalWarRust', '--out', 'F:/gwe-targets/runs', '--backend', 'vulkan', '--adapter', '5070')
python -B tools/stress_runner.py @flags --level factory --views 1 3 --repeat 2
python -B tools/stress_runner.py @flags --level labx8 --views 1 3 --repeat 2
python -B tools/stress_runner.py @flags --level factory --agents 10000 --render 64 --threads 1 --views 1
python -B tools/stress_runner.py @flags --level factory --preset s0 --threads 24 --views 1 3
python -B tools/stress_runner.py @flags --level factory --preset s0 --threads 24 --views 1 --cascades 2 --ui
```

- По умолчанию используются 256 агентов, лимит 64 модели, 4 потока Rayon, 1920×1080, 4 каскада 1024, выключенная трава и отсечение по пирамиде видимости и дальности. С этапа 1 плана 111 этот режим используется по умолчанию. Старый флаг `--no-portal-cull` принимается для совместимости. Режим `s0` задаёт 30 000 агентов, лимит 9000, `extreme`, тени 4096, грозу, траву, автоматическую стрельбу и `--no-cull`. Маски подобранных вещей действуют в обоих режимах. Сам флаг `--cutaway-all-npcs` не доказывает запуск лучей для каждого NPC. Интервалы в окне и результаты прежнего S0 с несколькими тиками за кадр сравнивать отдельно.
- `--views 1 3` запускает две серии по очереди. Непосредственно в GWE флаг `--stress-cameras 1|3` задаёт **общее** число видов для `--play`. Вторая серия выводит Primary и ScopeLens каждый кадр, RearView через кадр. `--ui` включает `ui_demo` и HUD в headless. Для сопоставления цен меняйте один параметр, например число каскадов, при общей ленте команд.
- На каждый кадр приходится один тик 60 Гц. `--fixed-time 1` фиксирует время рендера. `--stress-tape` и `--stress-trace` доступны в локальном графическом headless с `--play --sim --profile metrics`, без подключения, загрузки слота и запасной сцены. Поддерживается до 65 536 кадров. Движок создаёт новый файл трассы после полного прогона.
- Стенд печатает каталог серии. Для точного повтора передайте ему `--tape <каталог>/commands.csv` с тем же `--frames`. Формат CSV — `tick,forward,strafe,run,sprint,jump,look_x`. Тики идут от 1 без пропусков. Оси принимают целые от −1 до 1, кнопки — 0 или 1, спринт требует бега, поворот — целое от −4096 до 4096. Записывается состояние клавиши прыжка, фронты восстанавливаются при чтении. Лента хранит команды маршрута. Захват произвольной игровой сессии относится к плану 93.
- `summary.json` хранит хеши исполняемого файла, ленты, четырёх основных файлов уровня и настроек при наличии, команды, адаптер, окружение, квоты симуляции, результаты и признак `accepted`. Это частичный отпечаток ресурсов. Для сопоставления разных машин дополнительно зафиксируйте версию всего комплекта. В `summary.csv` на каждый запуск одна строка. В подкаталогах лежат `run.log`, `metrics.json` с зонами CPU/GPU и `trace.csv` по тикам. При несовпадении позы или объёма работы в повторах одного режима, ошибке загрузки, неполной выборке или ином адаптере проверка завершается с ошибкой. Для привязки к конкретной карте укажите `--adapter` с частью имени.
- `fps` считается по интервалам между возвратами рендера в измерительном окне. При 300 кадрах и `--warmup 60` это 240 кадров и 239 интервалов. `whole_run_fps` берётся из общего времени кадров, `process_seconds` включает также загрузку и выход. `cpu_seconds` и `peak_rss_bytes` относятся ко всему процессу, если доступны. В распределениях `p100` означает максимум. `gpu_ms` — сумма измеренных проходов с отложенным номером исходного кадра. Пропущенные измерения и хвост чтения учитывает `gpu_missing`. `input_to_submit_ms` заканчивается у начала отправки команд GPU.
- `spawned`, `online`, `alive` и `bodies` относятся к миру. `in_cone` и `selected` показывают результат отбора. `submitted` — число различных слотов в цветовых списках, `primary/scope/rear` — их число по фактически обновлённым видам, `color_instances` включает повторные экземпляры частей. Закрытые стеной пиксели этими счётчиками не измеряются.

### Временная шкала окна

Для оконного запуска укажите новый путь в `GWE_MT_TRACE`, число прогревочных показов в `GWE_MT_WARMUP` и профиль `metrics` или `all`. После выхода используйте `python -B tools/mt_window.py <CSV>`. Опция `--expected` считает **попытки** включая пропуски. Ключи `--require-input` и `--require-restore` проверяют прыжок и смену эпохи.

Успешные попытки и пропуски имеют отдельные распределения. `finished_ms` фиксируется после ограничителя. `outside_attempt_ms` включает работу между попытками и ожидание событий. Длительности CPU, кодирования наиболее длинной цепочки вида, отправки, вызова present и обработки статистики могут быть вложены. Складывать их нельзя. `present_return_ms` соответствует возврату из рендера. Для физического показа на мониторе нужен отдельный источник. При смене режима профиля или потере строк GWE отклоняет экспорт. Старые трассы читаются без новых распределений.

### Эталон видимости H0

```powershell
$env:GWE_TEST_ROOT = 'D:/Games/GlobalWarRust'
cargo test --locked --offline --release -p gwe-app --bin gwe cull:: -- --ignored --nocapture --test-threads=1
```

Нужны GPU и обе карты. Основная проверка `visibility_reference_routes` сопоставляет полный разрешённый набор с F при двух бюджетах. Отдельный проход тестовой сборки воспроизводит фактические диапазоны непрозрачных материалов и альфа-теста для глубины и ID. В протоколе есть контрольные суммы по позам и проверка первого кадра после загрузки на синтетической сцене. В обычной сборке проверочные проходы отсутствуют.
