# 02. Ресерч технологий и зависимостей

> **Статус на 28.12.2026 — Реализовано** · [Сводка](README.md#status) · `becdfb2`
>
> Исследование стека завершено. В workspace используются wgpu, Rapier, LuaJIT и Tracy. Выбор обоснован в результатах фазы 0.
>
> **Границы реализации**
>
> Вторая редакция рендера и адаптер NVRHI отложены. Сравнение альтернатив в этом документе не требует внедрять каждую из них.
>
> Проверено по [`Cargo.toml`](../Cargo.toml), [`10-phase0-results.md`](10-phase0-results.md).

**Дата:** 2026-12-23. Все версии/факты получены в этот день из crates.io API и GitHub (README/API
репозиториев); там, где это гипотеза, а не проверенный факт, стоит пометка *(проверить спайком)*.

## 0. Окружение (проверено на машине разработки)

| Что | Факт |
|---|---|
| Rust | `cargo 1.90.0` (stable, `x86_64-pc-windows-msvc`), также установлены 1.97.1 и 1.98.1 |
| Сеть | crates.io и api.github.com доступны |
| Инструменты | `cmake` (Strawberry) и `git` есть; MSVC `cl` в PATH нет (нужен Developer Prompt / VS Build Tools для C++-зависимостей) |
| Tracy | есть `tracy-client` 0.19.1 (2026-11-27); протокол с нашим Tracy GUI 0.11.1 — **(проверить спайком)**, fallback — C++-клиент Tracy или `puffin` |

## 1. Рендер: NVRHI vs wgpu (главный вывод)

### 1.1. Что сейчас с NVRHI

Проверено по `NVIDIA-RTX/NVRHI` (README + `src/` в main, 2026-12-23; MIT, 2 134★, активен):

- README: *«…implements a common abstraction layer over Direct3D 12 and Vulkan 1.3. Works on Windows
  and Linux (x64 and ARM64)»*.
- **D3D11-бэкенд удалён** (`nvrhi_d3d11` удалён из сборки, D3D11 API selector убран).
- В `src/` только: `common`, `d3d12`, `vulkan`, `validation`. **Metal-бэкенда нет.**
- Фичи: graphics/compute/ray tracing/meshlet pipelines; RTXMU-интеграция; DXR clusters (preview Agility SDK); NVAPI.
- FrameGraph — не в NVRHI, а в `NVIDIA-RTX/donut` (C++, MIT): DX12/Vulkan, DX11 удалён, Vulkan 1.2+, шейдеры HLSL 2021 под DXC/Slang.

**Следствие:** требование R9 «NVRHI-based FrameGraph: DX12 + Vulkan + Metal» **в апстриме
невыполнимо**: Metal в NVRHI отсутствует, а сам NVRHI/Donut — C++, что противоречит R1 (Rust) и
тянет C++ сборку, DXC/Slang и FFI-обвязку. Вариант «NVRHI через FFI» даёт только Windows+Linux и
требует поддержки C++-поверхности (в `gwp`-подобном виде это сотни методов с COM-подобными
интерфейсами).

### 1.2. Что сейчас с wgpu

Проверено по `gfx-rs/wgpu` (18 908★, MIT/Apache-2.0, активен, 2026-12-23) и crates.io:

- `wgpu` **31.0.1** (2026-12-05); `naga` 31.0.1. Фичи: `dx12`, `vulkan`, `metal`, `gles`, `angle`, `webgpu`, `static-dxc`, `spirv`, `glsl`.
- Бэкенды: D3D12, Vulkan, **Metal**, OpenGL/GLES (в т.ч. через ANGLE), WebGPU — полное покрытие R8.
- **Ray tracing:** экспериментальные RT-пайплайны (`create_ray_tracing_pipeline`, `trace_rays`,
  `trace_rays_indirect`), `@builtin(hit_barycentrics)`, invocation reorder (`VK_EXT_ray_tracing_invocation_reorder`);
  сейчас в основном Vulkan/SPIR-V. DX12/Metal — *(проверить спайком)*.
- **Mesh shaders:** полная поддержка (WGSL, HLSL-писатель для DX12), `EXPERIMENTAL_MESH_SHADER`.
- **Bindless:** поддержка buffer binding arrays на Metal; на DX12/Vulkan — через существующие механизмы (*(проверить спайком)* объём).
- Subgroups/cooperative matrix, cooperative load/store.
- Шейдерный IR: WGSL → SPIR-V/HLSL/MSL (Naga). Для RT/части фич пока только SPIR-V-путь.

### 1.3. Сравнение и рекомендация

| | wgpu 31 + свой FrameGraph | NVRHI + Donut (C++) через FFI |
|---|---|---|
| Язык | Rust-native (R1) | C++ ядро, FFI-обвязка |
| API | DX12, Vulkan, Metal, GL/GLES, ANGLE | только DX12 + Vulkan |
| RT/meshlet | experimental RT (Vulkan), mesh shaders | зрелые RT/meshlet (DX12/Vulkan) |
| Сборка | чистый cargo (+ C-шим при желании) | CMake/MSVC, DXC/Slang, сабмодули |
| Кросс-платформенность | Windows/Linux/macOS | Windows/Linux |
| Риск | молодые RT-фичи, свой FrameGraph | нет Metal, тяжёлый FFI, две системы сборки |

**Принято (D1, 2026-12-23): контрактный RHI.** Юзер хочет единый API над разными рендерами (как даёт
NVRHI), но без привязки к конкретной технологии, поэтому в GWE вводится свой контракт **`gwe-rhi`**
(единый API для всех бэкендов), а реализации — сменные адаптеры:

- **первый адаптер — `wgpu` 31** (DX12/Vulkan/**Metal**/GL/ANGLE) + свой FrameGraph поверх контракта;
- **NVRHI — опциональный адаптер позже** за тем же контрактом (единый API NVRHI для DX12/Vulkan, RT/meshlet;
  Metal закрывает wgpu-адаптер) — полезен, т.к. NVRHI даёт готовый единый интерфейс для DX12+Vulkan;
- мультикамера — требование контракта (см. [05](05-render-editions.md) §2.5);
- AI-апскейл/FrameGen (DLSS/FSR/XeSS/Streamline) — будущие отдельные опциональные контракты/адаптеры
  поверх RHI (не обязательны для MVP).

См. [03](03-architecture.md) §2 (контракты) и [05](05-render-editions.md).

Шейдеры: WGSL как основной язык (Naga), при необходимости — приём SPIR-V (glslang/DXC/Slang как
внешний шаг компиляции) и вывод через Naga в MSL/HLSL. Вариант «Slang → все бэкенды» — *(проверить спайком)*.

## 2. Низкопроизводительная редакция (слабые ПК)

Требование R9(B): «старый рендер на DX8 или DX9 и старый OpenGL». Факты:

- `wgpu` умеет GL/GLES (`gles`) и ANGLE (`angle`); на Windows ANGLE работает поверх D3D11. Это
  **OpenGL 3.3/GLES3-класс**, а не DX9-железо (GPU эпохи DX9 без GL3.3 не подойдут).
- Отдельный **D3D9-бэкенд** возможен через `windows` crate (COM-интерфейсы `d3d9.dll`, шейдеры SM2/3
  через `d3dcompiler_47`/предкомпиляцию), но он Windows-only и его надо писать и поддерживать отдельно.
- DX8 (SM1.x) — смысла нет: нет нормальной поддержки в Rust-экосистеме, устаревшие драйверы/железо;
  в текущем форке xray-16 рендер R1 уже отсутствует.
- В `xray-16` сейчас есть R2 (DX9), R4 (DX11) и GL (см. `xray-16/src/Layers`); в `GlobalWar/gamedata/shaders`
  лежат пакеты `r1/r2/r3/r4/r5/gl`.

Принято (D2): редакция B — после MVP, вариант **B1** (wgpu GL/ANGLE + облегчённый forward). `xray-16`
не трогаем; GWE — отдельный проект/репозиторий. Детали — [05](05-render-editions.md).

## 3. Физика (замена ODE)

Что нужно от физики (по опыту X-Ray/ODE): кинематический **character controller** для 100–200+ NPC
одновременно (капсулы, шаги/склоны), raycast/overlap для зрения/стрельбы/триггеров, рэгдоллы,
твёрдые тела предметов, статическая коллизия уровня (`.cform`, `.geom`), предпочтительно — МТ.

| Кандидат | Факты (2026-12-23) | Плюсы | Минусы/риски |
|---|---|---|---|
| **Jolt** (JoltPhysics) | C++, MIT, 13 453★, активен (2026-12-22); свой job system (МТ), character controller, ragdoll, soft bodies, vehicles, constraints, детерминизм-опции *(проверить спайком)*; Rust-биндинги над JoltC: `orrin-jolt` 0.2.0, `jolt-rust` (`joltc-sys`/`rolt` 0.3.1, Jolt 5.6), `oxijolt` (Jolt 5.7, 36★) — все молодые; C-обёртка JoltC позволяет свой тонкий шим | Зрелый, быстрый, многопоточный, заточен под персонажей/рэгдоллы | C++ через FFI; биндинги незрелые → возможно свой слой над JoltC; сборка CMake/MSVC |
| **Rapier 3D** | Rust, Apache-2.0, `rapier3d` 0.36.1 (2026-10-10), `parry3d` 0.31.1; features: `parallel`, `simd8`, `enhanced-determinism`, `dim3`; 6 445★ | Чистый Rust, простая интеграция, зрелый API | Масштаб 150+ динамических персонажей и качество character controller против Jolt — *(проверить спайком)*; MT-параллелизм слабее |
| **Avian 3D** | Rust, XPBD, `avian3d` 0.8.0 (2026-10-20), features `parallel`, ECS-нативный (для Bevy) | Очень простая интеграция с bevy_ecs, детерминизм-опции | Игровой XPBD-движок, не для больших боёв/рэгдоллов; меньше контролей |

**Рекомендация:** спайк **Jolt vs Rapier** на сценарии «200 капсул-персонажей + статический тримеш
уровня + 2 000 raycast/кадр + 20 рэгдоллов»; по результату D4. Если Jolt — предпочтительно через
официальный C-интерфейс (JoltC) своим тонким слоем (стабильнее, чем сторонние крейты), с
возможностью перейти на готовые биндинги. Статическая коллизия: `.cform`/`.geom` → меш/BVH
(в Jolt — MeshShape/HeightField, в Rapier — trimesh через parry3d). Никакого ODE.

## 4. Звук (MT)

Требования: 35 759 `.ogg` (Vorbis), WAV; 3D-позиционирование, затухание, слои/лупы, приоритеты и
вытеснение голосов, музыка/стриминг, низкая задержка; микширование на выделенном потоке.

| Компонент | Кандидат | Факты |
|---|---|---|
| Вывод | `cpal` 0.18.2 (2026-08-16, 36M dl) | WASAPI/ALSA/CoreAudio; коллбэк на аудио-потоке |
| Декод | `symphonia` 0.6.1 (OGG/Vorbis/WAV/FLAC/MP3, SIMD-фичи) | декод на пуле воркеров; `lewton` 0.10.2 — только Vorbis, стар (2021), проще |
| Готовый движок | `kira` 0.12.6 (2026-10-28, 1.4M dl; кодеки ogg/vorbis/wav/mp3/flac, `cpal-realtime`) | микшер/часы/кодеки; пространственное позиционирование — *(проверить спайком)* |

**Рекомендация:** свой микшер поверх `cpal` + `symphonia` (фиксированный квант 128–512 сэмплов,
lock-free кольца событий из мира → аудио-поток, свой voice manager с приоритетами/вытеснением,
3D-параметры считаются в ворк-джобах и приходят POD-структурами). `kira` — допустимый быстрый
старт для MVP, если его модель хватает под 3D/приоритеты. Архитектура — в [03](03-architecture.md).

## 5. Анимации (MT)

- Формат X-Ray: скелет в `.ogf`, движения в `.omf` (motion definitions → треки костей/ключи),
  камера-анимации `.anm`. См. [01](01-assets-compat.md).
- Вариант A — **собственный сэмплер на Rust**: SoA-данные скелета (позы — массивы кватернионов/векторов),
  треки .omf → плотные каналы; параллельно по сущностям: сэмплирование → blend → skinning-матрицы;
  IK (2-bone) отдельным проходом; результат — double-buffered pose snapshot для рендера/физики.
- Вариант B — **ozz-animation** (C++): зрелый, эффективный, есть `ozz-animation-rs` 0.11.0 (2025-10-14;
  биндинги с features nodejs/rkyv/serde/wasm — объём API *(проверить спайком)*); нужна конвертация
  .omf → ozz raw-анимации.
- Масштаб: 200 NPC × 47 костей ≈ 9,4 тыс. костей — тривиально параллелится (проблема X-Ray была не
  в объёме, а в общем мутабельном состоянии и вызовах Lua/звука из воркеров; см.
  сводку блокеров и [`plans/oxr_nvrhi_review`](../../plans/oxr_nvrhi_review/README.md), обл. 10).

**Рекомендация:** вариант A (свой сэмплер) для MVP — формат простой и всё под контролем; ozz — если
понадобятся продвинутые blend-деревья/additive. Skinning — GPU compute (или CPU-параллельно для
малых количеств), без глобальных лимитов матриц.

## 6. ECS, задачи, профилирование

| Слой | Кандидат(ы) | Факты |
|---|---|---|
| ECS | `bevy_ecs` 0.20.1 (12.5M dl, 2026-10-28; features `multi_threaded`, `async_executor`) / `flecs_ecs` 0.2.2 (C++ flecs через FFI) / `hecs` (минимальный) | bevy_ecs — зрелый, архетипы, параллельные системы; flecs — богатый C++-ECS; hecs — простой |
| Задачи | `bevy_tasks` 0.20.1, `rayon` 1.12.0; свой DAG кадра поверх пула | bevy_tasks — async-executor/work-stealing; rayon — для data-parallel циклов |
| Профилирование | `tracy-client` 0.19.1 (протокол с Tracy GUI — проверить), `puffin` 0.20.0 | Tracy-зоны по всем потокам, как мы привыкли |
| Инструменты | `egui` 0.38.1 | Отладочные оверлеи/инспектор |

**Рекомендация:** `bevy_ecs` (standalone, без bevy-рендера) + собственный планировщик кадра/DAG,
`rayon` для локального data-parallel там, где достаточно; `tracy-client` с первого дня.

## 7. Скрипты и моды

- **Принято:** совместимость со старым Lua-API X-Ray (`addons.*`, `xr_logic` и ~248 тыс. строк `.script`)
  не нужна — скрипты переписываются под новый API (D5/D6). **LuaBind не используем** (медленный слой
  привязки C++-классов).
- Сравнение вариантов (LuaJIT, Luau, WASM/wasmtime, QuickJS, Rhai) и рекомендация — отдельный док
  **[08-scripting.md](08-scripting.md)**. Кратко: базовый вариант — `mlua` 0.12.3 (LuaJIT 2.1 через
  `luajit`; альтернатива — Luau через `luau-jit`); WASM (`wasmtime` 52) — позже для недоверенных
  плагинов. Классы для скриптов даём через userdata (`mlua::UserData`), без LuaBind.
- Lua VM не потокобезопасна: держим на отдельном потоке(ах), общение — события/команды (схема в
  [03](03-architecture.md), детали в [08](08-scripting.md)). Итоговый выбор языка скриптов — D5 (открыт).

## 8. UI, текст, форматы, прочее

| Задача | Кандидат | Версия (2026-12-23) |
|---|---|---|
| Окно/ввод | `winit` (стабильная 0.30.13; 0.31 в beta — брать 0.30.x) | 0.30.13 |
| Текст/шрифты | `parley` 0.14.0 / `cosmic-text` 0.19.0 + `swash` 0.2.11 / `ab_glyph` 0.2.33 | — |
| XML | `quick-xml` 0.43.0, `roxmltree` 0.21.3 | — |
| DDS | `ddsfile` 0.6.0 (проверить покрытие legacy/DX10) или свой парсер | — |
| Меши | `meshopt` 0.7.0 (оптимизация), `glam` 0.34.4 (математика), `bytemuck` 1.25.2 | — |
| Платформы | `windows` 0.101.0, `metal` 0.33.0, `ash` 0.38.0 — только если понадобятся сырые API | — |

## 9. GOAP

Готовых зрелых решений нет: `dogoap` (207★, Bevy-интеграция, 2025-11), `rgoap`, `planning` — малы и
не рассчитаны на масштаб/MT. **Пишем свой планировщик** (дизайн — [04](04-goap-ai.md)), это
центральное требование R6.

## 10. Сводная рекомендация (по умолчанию, до спайков)

| Слой | Выбор | Альтернатива | Решение |
|---|---|---|---|
| Язык/сборка | Rust workspace, cargo | — | принято (R1) |
| Рендер | контракт `gwe-rhi` + адаптер `wgpu` 31 + свой FrameGraph; NVRHI — опц. адаптер позже | только NVRHI (без Metal) | **принято (D1)** |
| Legacy-рендер | после MVP: wgpu GL/ANGLE + облегчённый forward; xray-16 не трогаем | D3D9 отдельно | **принято (D2)** |
| Физика | спайк: Jolt (JoltC/биндинги) vs Rapier 0.36 | Avian 0.8 | D4 (спайк) |
| ECS | `bevy_ecs` 0.20 | `flecs_ecs` / `hecs` | **принято (D3)** |
| Задачи | свой DAG + пул (+ `rayon`) | `bevy_tasks` | **принято (D3)** |
| Звук | `cpal` + `symphonia` + свой микшер | `kira` | принято (R4) |
| Анимации | свой сэмплер (.ogf/.omf) | ozz-animation (FFI) | принято (R5) |
| ИИ | свой GOAP (04) | — | принято (R6) |
| Скрипты | **LuaJIT 2.1 через `mlua`** (подтверждено), без LuaBind | Luau / WASM — запасные адаптеры | **принято (D5)** |
| Профилирование | `tracy-client` (+ egui-инструменты) | puffin | принято |
| Лицензия GWE | **PolyForm Noncommercial 1.0.0** (подтверждено; файл `LICENSE`) | коммерческая — только по отдельной лицензии | **принято (D8a)** |

## 11. Лицензии

- **Зависимости** (проверено по crates.io/GitHub, 2026-12-23): `wgpu` MIT OR Apache-2.0, `bevy_ecs`
  MIT OR Apache-2.0, `mlua` MIT, `wasmtime` Apache-2.0 WITH LLVM-exception, `symphonia` **MPL-2.0**
  (файловый copyleft — не вирус; при изменении файлов symphonia их надо опубликовать, в дистрибутиве
  указать лицензию), Jolt MIT, NVRHI/Donut MIT, `cpal` Apache/MIT, `tracy-client` — проверить
  (BSD-3/Apache? *(проверить)*), `kira` MIT. Все совместимы с некоммерческим распространением GWE
  при сохранении уведомлений.
- **Лицензия самого GWE (D8a, подтверждено 2026-12-24):** **PolyForm Noncommercial 1.0.0**
  (SPDX `PolyForm-Noncommercial-1.0.0`; текст — [`gwe/LICENSE`](../LICENSE)). Разрешает любые
  некоммерческие цели (включая модификацию/распространение); коммерческое использование запрещено
  (только по отдельной коммерческой лицензии от автора). Это source-available, не OSI-«open source»
  (OSI-лицензии не могут запрещать коммерческое использование). Зависимости GWE (MIT/Apache-2.0/MPL-2.0)
  с этим совместимы при сохранении уведомлений; symphonia под MPL-2.0 (файловый copyleft).
