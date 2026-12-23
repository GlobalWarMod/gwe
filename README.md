# GWE — GlobalWar Engine: ресерч и планы

**Статус:** проектирование/ресерч, 2026-12-23. Код не писался. Репозиторий: `gwe` (эта папка),
документы: `gwe/plans/`. Принятые решения и открытые вопросы — [plans/07-decisions.md](plans/07-decisions.md).

## 1. Цель

`xray-16` (OpenXRay) — форк старого однопоточного X-Ray. Наши MT-работы
([`plans/optimization_mt`](../plans/optimization_mt/00-SUMMARY.md) в воркспейсе) упёрлись в
архитектурный потолок: последовательные «хребты» ODE/путей, тело Game-потока, серийный рендер,
общие мутабельные структуры. Дальше — проценты, а не кратное ускорение.

**GWE (GlobalWar Engine)** — новый движок с нуля, с упором в мультипоточность, который **читает те же
ресурсы**, что и X-Ray/GlobalWar (модели, текстуры, звуки, анимации, LTX/XML, уровни, спавны), но не
тащит код и ограничения X-Ray. `xray-16` не трогаем — это отдельный проект.

## 2. Требования и принятые решения

| # | Требование | Решение (2026-12-23) |
|---|---|---|
| R1 | Язык — Rust | Rust, cargo workspace; C++-зависимости только через FFI (Jolt, опц. NVRHI/ozz) |
| R2 | Мультипоточность, упор в производительность | Модель кадра/задач — [plans/03](plans/03-architecture.md) |
| R3 | Физика — не ODE | Спайк Jolt (JoltC/биндинги) vs Rapier 0.36 ([plans/02](plans/02-tech-research.md) §3) |
| R4 | Звук — MT | `cpal` + `symphonia` + свой микшер на выделенном потоке |
| R5 | Анимации — MT | Свой data-oriented сэмплер `.ogf`/`.omf` (опц. ozz позже) |
| R6 | ИИ на GOAP с MT | Свой планировщик (A*, time-slice, по агентам) — [plans/04](plans/04-goap-ai.md) |
| R7 | Совместимость ресурсов X-Ray/GlobalWar | Только форматы (L0) + семантика данных (L1); L2 (скрипты/шейдеры/UI X-Ray) — нет ([plans/01](plans/01-assets-compat.md) §3) |
| R8 | Кроссплатформенность: Windows, Linux, macOS | `wgpu`/`winit`/`cpal`; CI на 3 ОС — [plans/03](plans/03-architecture.md) §10 |
| R9 | Рендер: полный MT, **мультикамера** (основной вид+HUD, 3D-прицел, вид назад, камеры наблюдения), GPU-нагрузка допустима, CPU — минимально | Контракт `gwe-rhi` + адаптер `wgpu` + свой FrameGraph; `RenderView` — [plans/05](plans/05-render-editions.md) §2.5 |
| R9b | Вторая редакция — слабые ПК | После MVP: wgpu GL/ANGLE + облегчённый forward; `xray-16` не трогаем ([plans/05](plans/05-render-editions.md) §3) |
| R10 | Контрактная архитектура: никаких привязок к реализациям, реализации заменяемы, главное — согласованность контрактов | Контракты + адаптеры + спецификации + конформные тест-киты ([plans/03](plans/03-architecture.md) §2) |
| — | ECS/задачи | `bevy_ecs` 0.20 + собственный DAG/пул (D3) |
| — | Скрипты | Lua-совместимость X-Ray не нужна, скрипты переписываются; LuaBind не используем; выбор LuaJIT (mlua, реком.)/Luau — [plans/08](plans/08-scripting.md) |
| — | Масштаб | **1000 NPC онлайн** без просадки ниже **120 FPS**; мощнее железо — больше NPC; «слишком старое» железо не поддерживаем |
| — | Имя/репозиторий/планы | **GWE (GlobalWar Engine)**, репозиторий `gwe`, планы `gwe/plans` |
| — | Лицензия | Требование: только некоммерческое/open-source использование, коммерческое запрещено. Рекомендация: **PolyForm Noncommercial 1.0.0** (+ коммерческая по запросу) — подтвердить ([plans/07](plans/07-decisions.md) §2) |

## 3. Главные выводы ресерча (проверено 2026-12-23)

1. **RHI — контракт, а не технология.** NVRHI (main) даёт единый API, но только для D3D12+Vulkan
   (D3D11 удалён, Metal-бэкенда нет; FrameGraph — в C++ Donut). Поэтому единый API — свой контракт
   `gwe-rhi`; первый адаптер — `wgpu` 31 (DX12/Vulkan/**Metal**/GL/ANGLE, experimental RT на Vulkan,
   mesh shaders), NVRHI — опциональный адаптер позже (DX12+Vulkan). AI-апскейл/FrameGen — будущие
   отдельные контракты/адаптеры.
2. **Ассеты GW читаемы** (L0/L1): 7 097 `.ogf` + 1 527 на уровнях, 493 `.omf`, 37 уровней (6.7 ГБ),
   19 993 `.dds` + 9 864 `.thm`, 35 759 `.ogg` (7.5 ГБ), 3 030 `.ltx`, 1 089 `.xml`; эталонные
   загрузчики — в `xray-16/src`. Инвентаризация — [plans/01](plans/01-assets-compat.md).
3. **Не совместимы:** шейдеры (r1–r5/gl, `.s`), Lua-скрипты X-Ray (569 файлов, ~248 тыс. строк),
   UI-разметка X-Ray — заменяются новыми (скрипты — [plans/08](plans/08-scripting.md)).
4. **Физика:** Jolt (MIT, C++, MT job system, character controller/рэгдоллы) vs Rapier (Rust) — спайк.
5. **Звук/анимации MT** достижимы: свой микшер (cpal+symphonia) и свой сэмплер скелетов; общего
   мутабельного состояния — нет.
6. **GOAP:** зрелых Rust-библиотек нет → свой планировщик; естественно параллелится по агентам.
7. **Среда:** Rust 1.90 stable (+1.97.1/1.98.1), crates.io/GitHub доступны, `cmake`/`git` есть,
   MSVC `cl` вне Developer Prompt не в PATH.

## 4. Документы

| Файл | Что внутри |
|---|---|
| [plans/01-assets-compat.md](plans/01-assets-compat.md) | Инвентаризация `GlobalWar/gamedata`, форматы X-Ray + эталонные загрузчики, уровни совместимости L0–L2, политика ассет-пайплайна |
| [plans/02-tech-research.md](plans/02-tech-research.md) | Ресерч стека: NVRHI vs wgpu (факты/версии/лицензии), физика, звук, анимации, ECS/задачи, скрипты, текст, GOAP |
| [plans/03-architecture.md](plans/03-architecture.md) | Контрактная архитектура (порты/адаптеры, тест-киты), структура workspace, кадр/тик, MT-модель, подсистемы, стриминг, моды, сейвы |
| [plans/04-goap-ai.md](plans/04-goap-ai.md) | GOAP: модель данных/WS, A*-планировщик (time-slice/параллельно), восприятие, исполнение, отряды, LOD/оффлайн 1000 NPC, PoC |
| [plans/05-render-editions.md](plans/05-render-editions.md) | Редакция A: FrameGraph/мультикамера (`RenderView`), NVRHI как опц. адаптер, апскейл/FrameGen; редакция B (GL/ANGLE); план спайков |
| [plans/06-roadmap.md](plans/06-roadmap.md) | Фазы/спайки S1–S10, критерии выхода, риски, ближайшие шаги |
| [plans/07-decisions.md](plans/07-decisions.md) | Принятые решения; оставшиеся вопросы с вариантами и рекомендациями |
| [plans/08-scripting.md](plans/08-scripting.md) | Скрипты/моды: LuaJIT vs Luau vs WASM vs QuickJS vs Rhai, API без LuaBind, MT-модель, спайк S10 |

## 5. Осталось решить (см. [plans/07-decisions.md](plans/07-decisions.md) §2)

- **D5** — язык/движок скриптов: подтвердить LuaJIT (mlua, реком.) или Luau/WASM/без Lua в MVP;
- **D8a** — лицензия: подтвердить PolyForm Noncommercial 1.0.0 (+ dual commercial) или свой вариант;
- **D7** — GOAP-домены GW: владелец/состав поведения; **D10** — ALife-модель и сейвы (старые не
  поддерживаем); **D11** — обязательные фичи рендера MVP; **D12** — тестовое железо (Mac? слабый ПК?) и
  уровень поддержки Linux/macOS; **D13** — тик симуляции (60 Гц?); **D14** — состав мультикамеры в MVP;
  **D15** — remote/CI; **D16** — роли/объём работ.

## 6. Связанные документы (в воркспейсе)

- [`plans/optimization_mt/00-SUMMARY.md`](../plans/optimization_mt/00-SUMMARY.md) — почему X-Ray упёрся в потолок.
- [`plans/oxr_nvrhi_review/README.md`](../plans/oxr_nvrhi_review/README.md) — ревью NVRHI-рендера OpenXRay PR #2187: грабли (FATAL на ассетах, палитра костей, VRAM, DDS-форматы).
- [`plans/opengl/OPENGL_THREADING_XRAY16.md`](../plans/opengl/OPENGL_THREADING_XRAY16.md) — один GL-контекст и воркеры.
- [`plans/world_simulation/28-research/s6b-owner-stalkers.md`](../plans/world_simulation/28-research/s6b-owner-stalkers.md) — стоимость ИИ/владельцев в X-Ray.
- [`AGENTS.md`](../AGENTS.md) / [`GlobalWar/CLAUDE.md`](../GlobalWar/CLAUDE.md) / [`xray-16/CLAUDE.md`](../xray-16/CLAUDE.md) — правила проекта (в GWE сохраняем «текст через локализацию» и т.п.).
