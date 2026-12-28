# 09. Профилирование, метрики, Tracy, GPU-тайминги и отладочные переключатели

> **Статус на 28.12.2026 — Реализовано** · [Сводка](README.md#status) · `becdfb2`
>
> Выполнено D18. Есть `ProfileMode`, настройка через CLI и окружение, метрики CPU, измерения GPU и дорожка GPU в Tracy.
>
> **Границы реализации**
>
> Примеры будущих cvar в черновике не входили в обязательную приёмку. Практическое покрытие приведено в дополнении 62 по Tracy.
>
> Проверено по [`profiler/lib.rs:68`](../crates/gwe-profiler/src/lib.rs#L68), [`rhi-wgpu/tracy_gpu.rs:8`](../crates/gwe-rhi-wgpu/src/tracy_gpu.rs#L8).

**Исходный статус:** требование D18 (принято 2026-12-24), реализация — волна 3 фазы 0/1. Дизайн-спека для
`gwe-profiler` и инструментирования всех подсистем.

## 1. Требования (от разработчика)

1. **Всё для отладки/метрик/дебаг-логов закрыто ключом запуска или cvar.** В проде отладка не должна
   есть ms кадра — по умолчанию всё выключено.
2. **Поддержка Tracy** и максимальное покрытие зонами (включая рендер): нужно видеть, сколько ms CPU
   уходит и на что конкретно, и сколько ms — на GPU. Не должно заметно резать ms кадра; в проде
   должно отключаться так, чтобы не съедать вообще (в идеале — компиляцией).

## 2. Два рубежа отключения (compile-time + runtime)

| Рубеж | Что дает | Как управлять |
|---|---|---|
| **Compile-time.** Cargo feature `tracy` у крейтов `gwe-profiler` и инструментируемых (через фичу в `gwe-app`) — код Tracy-клиента компилируется только с ней. Release-прод собирается **без** `tracy` → в бинаре нет символов Tracy, нулевая цена | Полное отсутствие кода зон Tracy | `cargo build --release` (без фичи) — прод; `cargo build --release --features tracy` — dev/проф-сборка |
| **Runtime.** `ProfileMode` в `gwe-profiler`: `Off` (по умолчанию) / `Metrics` / `Tracy` / `All`; глобальный `AtomicBool` + TLS-сборщик. При `Off` зона — один предсказуемый `if !enabled { return }` без вызовов часов, без аллокаций, без локов; GPU-тайминги не запрашиваются, `resolve/readback` не выполняются | Нулевая/шумовая цена в проде и переключение на лету из CLI/env | `--profile <off|metrics|tracy|all>`; env `GWE_PROFILE`; будущие cvar `gwe_profile`, `gwe_metrics_out`, `gwe_gpu_timings`; в перспективе — консоль/`user.ltx`-подобная система cvar |

Дебаг-логи: `env_logger`/`log` — уровень задаётся `--log-level <error|warn|info|debug|trace>` (env
`RUST_LOG` имеет приоритет только если задан явно); по умолчанию `info`; в горячих циклах debug/trace
логи не пишем (только события/ошибки). Тяжёлая диагностика (дампы, подробные пер-пасс метрики,
пер-зонные трейсы) — только при включённом профиле/явном флаге.

## 3. Крейт `gwe-profiler` (внутренний, без контракта RHI)

- API:
  - `init(ProfileConfig)` / `set_mode(ProfileMode)` / `mode()` / `enabled() -> bool`;
  - `zone!("name")` — RAII guard (`Zone::new(name)`), статические имена (интернированные id, `&'static str`);
  - `frame_mark!()` — граница кадра (для Tracy frame marks и сброса/слива статистики);
  - `scope_span`/`gpu_span` для GPU-таймингов (см. §4);
  - `Profiler::snapshot() -> &Summary` (таблица зон: calls, total, avg, p50, p95, max, ns) и
    `Profiler::write_json(path)` / `write_csv(path)`.
- Сбор статистики (режим Metrics): **thread-local** буферы записей (имя/id, start, duration), без
  мьютексов на зону; раз в кадр (или по таймеру) TLS-буферы сливаются в глобальный агрегат
  (per-zone: count/total/min/max + гистограмма для p95). Аллокаций в зоне нет.
- Трейси (режим Tracy, feature `tracy`): `tracy_client` (crate `tracy-client` / `tracy-client-sys`);
  зоны CPU с именами зон; frame mark; при возможности — GPU-зоны Tracy (иначе GPU-тайминги идут в
  собственные таблицы/JSON и, опционально, `tracy_client::plot`). **Проверить совместимость протокола
  с Tracy GUI 0.11.1** (у нас эта версия): протокол `tracy-client` мог смениться; при несовпадении —
  подобрать версию `tracy-client(-sys)` с протоколом 0.11.x или зафиксировать требуемую версию GUI;
  крайний fallback — нативный C++ Tracy 0.11.1 клиент за C-шимом (за feature).
- Zero-cost контракт: `zone!` при `Off` не вызывает системных часов/не аллоцирует; при feature
  `tracy` без runtime-режима Tracy — только проверка `AtomicBool`; без feature — макрос компилируется
  в пустоту (через `#[cfg(feature = "tracy")]`-обёртку в самом `gwe-profiler`: две реализации макроса).

## 4. GPU-тайминги (контракт `gwe-rhi` + FrameGraph)

- В `gwe-rhi` добавить `Capabilities.gpu_timestamps` (у wgpu — `Features::TIMESTAMP_QUERY` +
  `TIMESTAMP_QUERY_INSIDE_ENCODERS`; проверить на Vulkan/DX12) и объект `GpuTimers`:
  `Device::create_gpu_timers(max_marks) -> GpuTimers`; `CommandEncoder::write_timestamp(&GpuTimers, index)`;
  `Device::begin_gpu_frame(&GpuTimers)` / `Device::resolve_gpu_frame(&GpuTimers) -> Vec<(name, ms)>`
  (неблокирующий: `resolve_query_set` → staging → `map_async`, читаем результаты кадра N-1/N-2 на
  кадре N, чтобы не стопорить submit; переиспользуем буферы двойной буферизации).
- `gwe-render`/FrameGraph: при включённых GPU-таймингах добавляет метки на границах пассов и видов
  (start/end кадра, build/cull/depth/opaque/transparent/post/UI/submit-resent, вставки вторичных
  видов), суммарное число меток ограничено (бюджет на кадр). В режиме `Off` — метки не пишутся,
  таймеры не создаются.
- Отчёт: таблица «GPU pass × view: ms (avg/p95/max)», сумма по пассам ≈ GPU-время кадра (расхождение
  с wall — из-за ожидания Present/GPU-очереди). В Tracy — отдельным треком/зонами, если поддерживается.

## 5. Что покрываем зонами (минимальный набор; расширять по мере роста движка)

| Подсистема | Зоны |
|---|---|
| Приложение/кадр | `frame`, `platform/events`, `input`, `tick/gather`, `tick/commit`, `tick/snapshot`, `present`, `sleep/wait` |
| Симуляция (gwe-world/headless) | `sim/tick`, `sim/systems/<name>` (movement, ai_step, regen; позже sensors, planning, gameplay), `sim/entities` |
| Задачи/пул (gwe-jobs) | `jobs/pool/<task>`, `jobs/dag/run`, `jobs/parallel_for` |
| Рендер (gwe-render) | `render/frame`, `render/view/<Name>/build`, `../encode`, `../extract`, `../cull`, `render/submit`, `render/present`, `render/pass/<name>` (CPU-обвязка), GPU-метки пассов по видам |
| RHI-адаптер (gwe-rhi-wgpu) | `rhi/create_buffer/texture/pipeline`, `rhi/submit`, `rhi/readback`, GPU timestamps (§4) |
| Ассеты (gwe-assets*) | `assets/open`, `assets/parse/<fmt>` (ltx/dds/ogf/omf/level.geom/cform), `assets/decode/dds`, `assets/upload` |
| Физика (gwe-physics-rapier) | `phys/step`, `phys/characters`, `phys/raycast`, `phys/build_trimesh` |
| GOAP/ИИ | `goap/batch`, `goap/plan/<domain>`, `ai/tick_batch`, `nav/path` |
| Скрипты | `script/call`, `script/drain_events`, `script/reload` |
| Звук | `audio/callback` (счётчики `CallbackStats` уже есть), `audio/decode`, `audio/mix` |

Бенч-бинарники (`goap_bench`, `phys_bench`, `level_bench`, `script_bench`, `gwe-headless`) печатают
таблицу/используют `gwe-profiler` по `--profile metrics` (или собственные уже существующие счётчики).

## 6. CLI и env (то, что появится в `gwe`, headless и бенчах)

```
gwe --root D:\Games\GlobalWarRust --level factory --frames 300 --headless \
    --profile all --metrics-out gwe_metrics.json --log-level info
gwe --root ... --profile tracy     # запускает Tracy-клиент (сборка с feature tracy)
gwe --root ...                     # профиль Off: ничего не собирает/не пишет
```

- `--profile <off|metrics|tracy|all>` — по умолчанию `off`.
- `--metrics-out <path>` — JSON/CSV с таблицей CPU-зон и GPU-пассов (пишется при выходе; в `appdata`
  по умолчанию не пишем).
- `--log-level <level>` — фильтр `log`; env `RUST_LOG` — override.
- В `gwe-headless`/бенчах аналогично (`--profile`, `--metrics-out`).
- Будущее: cvar-реестр (`gwe_profile`, `gwe_metrics_out`, `gwe_gpu_timings`) с возможностью менять на
  лету из консоли/конфига; сейчас — CLI/env.

## 7. Проверка (критерии приёмки)

1. **Zero-cost off:** замеры `gwe --headless --frames N` (и `gwe-headless`, `goap_bench`, `phys_bench`)
   без `--profile` против сборки без feature `tracy`: разница в пределах шума (<1–2 %); счётчики
   зон/GPU-таймеры не создаются (проверить лог/метриками: пустая таблица).
2. **Metrics:** `--profile metrics --metrics-out x.json` даёт непустые CPU-зоны (avg/p95/max/calls),
   включая рендер/виды/кодирование/сабмит и загрузку ассетов; JSON валиден.
3. **GPU:** при `--profile metrics`/`all` и `gpu_timestamps=true` таблица GPU-пассов непустая,
   значения > 0 и правдоподобны (сумма ≈ GPU-кадр); при `off` — таймеры не создаются.
4. **Tracy:** сборка с `--features tracy` и запуск с `--profile tracy` поднимает клиент (зоны/кадр);
   проверить совместимость с Tracy GUI 0.11.1 или зафиксировать требуемую версию.
5. Логи: без `--log-level debug` нет спама в горячем цикле; `--log-level debug` включает подробности.

## 8. Реализация (волна 3)

- Новый крейт `gwe-profiler` (feature `tracy`) — мной добавлен в workspace как заготовка.
- Сабагент-профилировщик инструментирует: `gwe-core`/`gwe-world`/`gwe-jobs`/`gwe-headless`,
  `gwe-render`, `gwe-rhi`, `gwe-rhi-wgpu`, `gwe-app`, `gwe-assets-xray`/`gwe-tools`, `gwe-physics-rapier`,
  `gwe-goap`/`gwe-ai`, `gwe-script-lua`, `gwe-audio-cpal`; добавляет CLI/env, GPU-тайминги, отчёт
  CPU/GPU-метрик в JSON, проверяет критерии §7 и приводит цифры (overhead выключенного профиля,
  пример таблицы CPU/GPU на реальном уровне).
