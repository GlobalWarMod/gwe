# 43. Перф-чистка: per-frame аллокации, память, гигиена кадра (issue 5)

> **Статус на 28.12.2026 — Частично реализовано** · [Сводка](README.md#status) · `becdfb2`
>
> Введены `SampleRing`, повторное использование буферов и графа, последовательный скиннинг малых групп, лимиты `TransientPool`, vsync и ограничение FPS.
>
> **Осталось**
>
> Проверить создание `TextureView` при каждом захвате и нового `Vec` контактов в `move_character`. Подтвердить отсутствие новых аллокаций за кадр и стабильность памяти за 30 минут. Развитие портального пути отменено в 61.
>
> Проверено по [`app/sim_app.rs:45`](../crates/gwe-app/src/sim_app.rs#L45), [`rhi-wgpu/lib.rs:1698`](../crates/gwe-rhi-wgpu/src/lib.rs#L1698), [`physics-rapier/lib.rs:2509`](../crates/gwe-physics-rapier/src/lib.rs#L2509).

**Исходный статус:** запрошено/замерено (2026-12-24, отчёт `scratch\delegations\call_896287168930482891e8ecf2\report.md`).
Утечки памяти нет (L1 60k кадров: 381.6 FPS, WS 522→559 МБ, одна ступень +30 МБ и плато; L3 20k: 340 FPS,
private 1499→1583 МБ), установившихся фризов ≥15 мс нет (p99 2.19, max 9.86). Но есть постоянный per-frame
churn (CPU/аллокатор), вечно растущий буфер и пара «ступеней» памяти. Делать после врезки CVars/консоли/оверлея.

## 1. Замеры-эталон (release, 1280×720, Vulkan)

| Прогон | FPS | frame CPU avg | p95 / p99 / max | GPU/кадр | Прим. |
|---|---|---|---|---|---|
| `--play --shadows --npcs 50` | 381.6 | 1.554 мс | — | ~1.17 мс | draw 4254, +30 МБ @36 с затем плато |
| то же `--profile metrics` 12000 кадров | — | 1.246 | 1.679 / 2.188 / 9.855 | — | провалов ≥15 мс 0 |
| `--play --sim --sim-agents 1000 --sim-render 64` | 340.6 | 2.866 | 4.376 / — / 32.87 | ~1.84 | WS 687→768, private +84 МБ (ступени 34/25/3) |
| `--play --npcs 0` | 560.5 | — | — | — | +30 МБ @19.6 с, затем плоско |
| `--free-cam --shadows` | 713.4 | — | — | — | роста нет (+1.4 МБ) |

Старт: `sim/build` 1.62 с, `assets/load_level` 1.66 с, `anim/npc_attach` 298 мс, первый `phys/step` 49.2 мс.

## 2. Источники (файл:строка) и что делать

1. **`SimRuntime::samples_ms: Vec<f64>` растёт вечно** (`gwe-app/src/sim_app.rs:27,64,75`) + `p95` клонирует и
   сортирует на выходе (~28 КБ/мин). → кольцо 4096 + счётчики (avg/p95/p99 без Vec-роста), тест.
2. **`Renderer::frame` аллоцирует каждый кадр** (`gwe-render/src/renderer.rs:6087-6290`): `active`, `results`,
   `commands`, `view_stats`, `FrameGraph` на вид, `"present_blit".to_string()`, `this_mask = vec![false]`,
   новый encoder/view. → переиспользуемые scratch-поля/`Vec::clear()` (или `drain`), `&'static str`/enum имена
   вместо `String`, битовая маска вместо Vec<bool>; present-граф строить один раз. Тест: 0 аллокаций
   (счётчик глобального аллокатора в тесте) после прогрева.
3. **`TextureView` на каждый acquired swapchain-кадр** (`gwe-rhi-wgpu/src/lib.rs:1058-1060`). → кэш
   `TextureView` по изображению (сброс при `configure_surface`/resize), тест-прогон без роста.
4. **rayon `par_iter` в `sample_skinning_batch` для 50–128 НПС** (`gwe-anim/src/batch.rs:111-137`): 0.711 мс/кадр
   в `--npcs 50` против 0.081 мс на 64 агентах в симе (там rayon разогрет) → seq-вариант при `≤128` инстансах
   (есть `sample_skinning_batch_seq`), NpcSystem уже кэширует частично (волна NPC-фикса: `models`/`anims`/`instances`).
5. **`PortalCuller::new(g)` на каждый cull-проход при промахе кэша** (`gwe-app/src/cull.rs:481`) — хранить
   переиспользуемый `PortalCuller` в `CullContext`, сбрасывать/переинициализировать при смене сектора/уровня.
6. **`Profiler::add_gpu` делает `view.to_string()` на каждый GPU-pass** (`gwe-profiler/src/lib.rs:739-741`) —
   хранить ключи как `&'static str`/интернированные, только при `--profile metrics`.
7. **`TransientPool` не вытесняет старые размеры** (`gwe-render/src/framegraph.rs:264-330`) — вытеснение по
   кол-ву/байтам (LRU/лимит) + тест; это же уменьшит «ступеньки» VRAM.
8. **Rapier `move_character` аллоцирует `CollisionLog::unbounded()` Vec на кадр** (`gwe-physics-rapier/src/lib.rs:233,1449-1495`)
   — переиспользовать буфер лога в `RapierPlayerPhysics` (или `clear()` + take), не создавать новый; проверить,
   что «ступеньки» памяти уходят/уменьшаются (замер 30 мин+).
9. **Презентация/ви-синк:** `PresentMode::AutoVsync` на Vulkan фактически не ограничивает (472 FPS при
   `--vsync`); явный `Fifo` при `--vsync`/`r_vsync 1` + `--fps-cap <N>` (0 = выкл), `FifoRelaxed` опция.
   В `--play` с vsync FPS станет = герцовке; замеры CPU/GPU-стоимости кадра — по-прежнему через `--no-vsync`.
10. **Лог распределения времени кадра** раз в ~300 кадров (avg/p95/p99/max + `sim/real`) — уже частично есть в
    `frame_metrics` (overlay даёт на экране); добавить строку в INFO-лог с CPU/GPU/аллокациями.
11. **NpcSystem палитры/инстансы** (`gwe-app/src/npc.rs`): уже переиспользуются Vec; проверить `set_skinned_batch`
    одной загрузкой палитр на кадр вместо 2×`write_buffer` на актёра (report: 100 записей/кадр при 50 NPC).

## 3. Приёмка

- Тесты: кольцо `samples_ms`, scratch-переиспользование (счётчик аллокаций), кэш `TextureView` (round-trip
  configure/resize), TransientPool eviction, seq-скиннинг (`≤128` → seq, `>128` → par), fps-cap (0/30/60
  ограничение по времени), PortalCuller reuse.
- Замеры до/после (release, `--root D:\Games\GlobalWarRust --level factory`):
  - `--play --shadows --npcs 50 --frames 60000 --no-vsync`: FPS, frame CPU avg/p99, WS/private (30+ с, ступеньки);
  - `--play --sim --sim-agents 1000 --sim-render 64`: FPS/тик/p99/max, WS/private;
  - `--play --frames 240 --no-vsync` с `--fps-cap 60` → ~60 FPS; с default vsync → герцовка монитора;
  - размер `samples_ms`/памяти через 30 мин не растёт; `--profile metrics` GPU-пассы без изменений;
  - headless 1000/10k тик без регрессии; `cargo test --workspace` зелёный.
- Документация: `docs/render.md`/`docs/console.md` (новые cvar'ы `r_fps_cap` и пр.), `docs/changelog.md`.

## 4. Очередь

После врезки CVars/консоли/оверлея (`d7c1ade6`); этот документ — бриф для фиксера. Осторожно с `renderer.rs`
(огромный файл — только точечные Edit, новую логику в новые небольшие модули).
