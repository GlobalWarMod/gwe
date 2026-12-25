# GWE — GlobalWar Engine: ресерч и планы

**Статус:** проектирование/ресерч, 2026-12-24. Код не писался. Репозиторий: `gwe` (эта папка),
документы: `gwe/plans/`. Принятые решения и оставшиеся вопросы — [plans/07-decisions.md](plans/07-decisions.md);
открыт выбор варианта ALife (D10a) и старт фазы 0.

## 1. Цель

`xray-16` (OpenXRay) — форк старого однопоточного X-Ray. Наши MT-работы
([`plans/optimization_mt`](../plans/optimization_mt/00-SUMMARY.md) в воркспейсе) упёрлись в
архитектурный потолок: последовательные «хребты» ODE/путей, тело Game-потока, серийный рендер,
общие мутабельные структуры. Дальше — проценты, а не кратное ускорение.

**GWE (GlobalWar Engine)** — новый движок с нуля, с упором в мультипоточность, который **читает те же
ресурсы**, что и X-Ray/GlobalWar (модели, текстуры, звуки, анимации, LTX/XML, уровни, спавны), но не
тащит код и ограничения X-Ray. `xray-16` не трогаем — это отдельный проект.

**D7 (цель совместимости):** движок делается для того, чтобы на нём можно было запускать моды STALKER
(в частности GlobalWar) — с адаптацией скриптов, шейдеров/материалов и, при необходимости, другого;
игровая логика — нативная (Rust/GOAP/ALife), гибкость моддинга — через данные LTX и Lua-расширения
без Lua в горячем пути ([plans/04](plans/04-goap-ai.md) §11). `smart_terrain`, отряды, ALife-переходы —
нужны ([plans/04](plans/04-goap-ai.md) §12).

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
| — | Скрипты | **Подтверждено: LuaJIT 2.1 через `mlua`**; Lua-совместимость X-Ray не нужна, скрипты переписываются; LuaBind не используем; классы — через userdata ([plans/08](plans/08-scripting.md)) |
| — | Масштаб | **1000 NPC онлайн** без просадки ниже **120 FPS**; мощнее железо — больше NPC; «слишком старое» железо не поддерживаем |
| — | Имя/репозиторий/планы | **GWE (GlobalWar Engine)**, репозиторий `gwe`, планы `gwe/plans` |
| — | Лицензия | **PolyForm Noncommercial 1.0.0** (подтверждено; [`LICENSE`](LICENSE)); коммерческое использование запрещено, некоммерческое/исходники — можно |
| — | Фичи рендера MVP (D11) | CSM-тени, sky/погода с туманом/ветром, PBR/конвертер материалов X-Ray, tonemap/bloom/SSAO, мультикамера `Primary`+`ScopeLens`+`RearView`; RT — позже |
| — | Железо/платформы (D12) | Основное тестирование — текущий ПК (Windows); Linux позже на Acer Swift 5 (i7, iGPU, Arch); Mac нет; код кроссплатформенный |
| — | Тик (D13) | Симуляция/физика — фикс 60 Гц; рендер ≥120 FPS с интерполяцией |
| — | ALife (D10) | Старые сейвы X-Ray не поддерживаем. Вариант ALife — **открыт** ([plans/04](plans/04-goap-ai.md) §12, рекомендация A) |
| — | Remote/CI (D15) | Позже GitHub + CI с матрицей как в `xray-16` |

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
| [plans/09-profiling.md](plans/09-profiling.md) | Профилирование/метрики/Tracy/GPU-тайминги (D18): `gwe-profiler`, CLI `--profile`, GPU-таймеры RHI, покрытие зон |
| [plans/10-phase0-results.md](plans/10-phase0-results.md) | Итоги фазы 0: результаты всех спайков (цифры), физика персонажей, выводы |
| [plans/11-phase1-wave4.md](plans/11-phase1-wave4.md) | Волна 4 фазы 1: навигация, анимации, симуляция 1000 NPC, зоны физики |
| [plans/12-phase1-wave5.md](plans/12-phase1-wave5.md) | Волна 5: навигация в симуляции, GPU-скиннинг NPC, ALife, материалы/лайтмапы, Lua API v0 |
| [plans/13-phase1-wave6.md](plans/13-phase1-wave6.md) | Волна 6: материальные батчи в рендере, единый мир WorldSim+ALife+Lua, `gwe-ui` v0, ввод платформы |
| [plans/14-ui-architecture.md](plans/14-ui-architecture.md) | Архитектура UI (D19): свой retained-движок (taffy + parley/swash + UI-пасс), адаптивность, темы, Lua-билдер, этапы UI-1…UI-5 |
| [plans/15-render-optimization.md](plans/15-render-optimization.md) | Оптимизации рендера/сборки кадра: zero-alloc кадр, параллельная запись видов, батчи/инстансинг, куллинг/LOD/GPU-driven/BC, бюджеты и этапы R-0…R-6 |
| [plans/16-phase1-wave7.md](plans/16-phase1-wave7.md) | Волна 7: играбельный каркас в `gwe-app`, UI-пасс/свет/инстансный скиннинг, адаптивная параллельная запись, nav-фильтры |
| [plans/17-ui-1-core.md](plans/17-ui-1-core.md) | UI-1: ядро `gwe-ui` (taffy + parley/swash) и перенос legacy в `gwe-ui-xray` |
| [plans/18-wave8b.md](plans/18-wave8b.md) | Волна 8b: UI-2 (GW-экраны в `gwe-app`, реальные DDS), инстансный батч NPC + отсев, nav-фильтры в симуляции, bbox/секторы/порталы, DDS-мипы/BC |
| [plans/19-wave9.md](plans/19-wave9.md) | Волна 9: нативные BC-текстуры с мипами (R-4), UI-3 (виджеты/скролл/clip/ввод/рантайм), снапшоты мира |
| [plans/20-wave10.md](plans/20-wave10.md) | Волна 10: R-1 куллинг уровня (фрустум/far, видимые диапазоны, фикс `vertex.base`), точный снапшот v2 (физика+ALife), UI-4 (Lua-биндинги `gwe.ui.*`) |
| [plans/21-wave11.md](plans/21-wave11.md) | Волна 11: UI-интеграция Lua в `gwe-app`, CSM-тени + тонмаппинг (`gwe-render`), портальный куллинг + BC-мипы (`gwe-assets-xray`) |
| [plans/22-wave12.md](plans/22-wave12.md) | Волна 12: портальный куллинг/тени/BC-мипы в приложении, бой в симуляции, полировка UI, Tracy-графики GPU |
| [plans/23-roadmap-waves13-16.md](plans/23-roadmap-waves13-16.md) | План волн 13–16 (автономная работа): действия/биндинги (D20), движение/коллизии, материалы уровня, объекты, UI/HDR, звук/предметы, PBR/LOD |
| [plans/24-roadmap-waves17-20.md](plans/24-roadmap-waves17-20.md) | План волн 17–20: классы и конфиги (D23), поведение NPC — схемы/GOAP/эвалуаторы/анимации/торговля/диалоги (D24), шейдеры — WGSL-порт семейств GW (D25) |
| [plans/25-network-mp.md](plans/25-network-mp.md) | ID объектов `ObjectId = u32` (D26) и клиент-серверный мультиплеер (D27): `gwe-net`/`gwe-net-udp`, хост-игрок `--host/--connect`, репликация/предсказание, выделенный сервер; волны 21–23 |
| [plans/26-wave13.md](plans/26-wave13.md) | Волна 13: движение/коллизии игрока, `gwe-input` (действия/биндинги), материалы уровня (lmap/hemi, detail, blend, LOD-дедуп −58 % tris), ревью и стресс-тесты |
| [plans/28-wave14.md](plans/28-wave14.md) | Волна 14: статические объекты спавна + `--draw-colliders`, `gwe.input.*`/экран управления, HDR + тонмап в Composite, небо/погода, SDF-UI |
| [plans/29-wave15.md](plans/29-wave15.md) | Волна 15: звук (`gwe-sound`, Cpal), предметы/инвентарь (`gwe-items`, подбор по E), `gwe.items/inventory/actor/events`, HUD `hud_demo`; 759 тестов |
| [plans/31-sdk-editors.md](plans/31-sdk-editors.md) | План SDK / in-game редакторов (D28): отдельный `gwe-sdk` на общем рантайме `gwe-game`, ImGui-оверлей, свои проекты/кэш, Level Editor, SDK-0…SDK-6 |
| [plans/30-wave16.md](plans/30-wave16.md) | Волна 16: PBR-lite/тени, возврат NPC на пол (99.8 % grounded), симуляция 10k tick 6.5 мс / 143 FPS, палитры скиннинга ×3, вики Lua API |
| [plans/32-wave17.md](plans/32-wave17.md) | Волна 17: `gwe-classes` (69 `CSE_*`, CLSID/алиасы), `gwe-configs` (17 133 секции), Lua-классы/`cse_*`/`se_*`, `spawn_all` (8036/22081); 824 теста |
| [plans/33-wave18.md](plans/33-wave18.md) | Волна 18: схемы X-Ray/селекторы/`gwe.logic`, автомат анимаций NPC (10 клипов OMF), события/реакции/отряды/`gwe.alife`; tick 1000 NPC 1.20 мс / 10k 5.66 мс, grounded 99.7 %; 880 тестов |
| [plans/34-wave19.md](plans/34-wave19.md) | Волна 19: торговля (`gwe-items/src/trade.rs`, `gwe.trade.*`, 70 торговцев/6596 позиций), экипировка/апгрейды (`gwe.actor.*`, 362 аутфита/1522 апгрейда), HUD+инвентарь (`gwe-ui/src/hud.rs`, `--ui-hud`), диалоги (`gwe-dialogs`, `gwe.dialogs.*`, экран `--dialog`, ветка `bar_arena_man_job`); 999 тестов |
| [docs/lua_api.md](docs/lua_api.md) | **GWE Lua API** (движок): `gwe.input`, `gwe.items`/`gwe.inventory`/`gwe.actor`/`gwe.events`, `gwe.classes`, `gwe.logic`/`gwe.ai`, `gwe.alife`, `gwe.trade`, экипировка/апгрейды, `gwe.dialogs`; английская версия — `docs/lua_api.en.md` |
| [docs/render.md](docs/render.md) | **Рендер GWE**: forward и deferred-lite (G0/G1/G2 + depth, пассы, память, отличия от r3 X-Ray), классификатор шейдеров GW (`--report-shaders`), пресеты `--rpreset`/`--rspec` и сверка с ориентирами X-Ray, погода/небо/облака/вода/дождь, флаги рендера CLI, метрики (`frame-metrics`, `tools/w20_baseline.py`) и финальные замеры волны 20 |
| [docs/console.md](docs/console.md) | **CVars и встроенная консоль GWE**: реестр CVars (типы, флаги, архив `appdata/gwe_settings.ltx`, приоритет CLI > файл > дефолт), таблица cvar'ов по подсистемам, маппинг всех флагов CLI → cvar'ы, `--cvar`/`--console`/`--exec`/`--showfps`, клавиши и команды консоли (`stats`/`profile`/`cam`/`weather`/`time`/`clouds`/`water`), история/автодополнение, оверлей статистики (F3, `r_showfps`, строки FPS/GPU-пассы/ОЗУ/VRAM/сим), ограничения |
| [docs/changelog.md](docs/changelog.md) | Changelog движка GWE (волны 13–19 и далее) |

## 5. Открытые вопросы

Нет: D10 (ALife) — **вариант A**, D17 — старт фазы 0 подтверждён (2026-12-24). Ход работ — [plans/06-roadmap.md](plans/06-roadmap.md); решения — [plans/07-decisions.md](plans/07-decisions.md).

## 6. Связанные документы (в воркспейсе)

- [`plans/optimization_mt/00-SUMMARY.md`](../plans/optimization_mt/00-SUMMARY.md) — почему X-Ray упёрся в потолок.
- [`plans/oxr_nvrhi_review/README.md`](../plans/oxr_nvrhi_review/README.md) — ревью NVRHI-рендера OpenXRay PR #2187: грабли (FATAL на ассетах, палитра костей, VRAM, DDS-форматы).
- [`plans/opengl/OPENGL_THREADING_XRAY16.md`](../plans/opengl/OPENGL_THREADING_XRAY16.md) — один GL-контекст и воркеры.
- [`plans/world_simulation/28-research/s6b-owner-stalkers.md`](../plans/world_simulation/28-research/s6b-owner-stalkers.md) — стоимость ИИ/владельцев в X-Ray.
- [`AGENTS.md`](../AGENTS.md) / [`GlobalWar/CLAUDE.md`](../GlobalWar/CLAUDE.md) / [`xray-16/CLAUDE.md`](../xray-16/CLAUDE.md) — правила проекта (в GWE сохраняем «текст через локализацию» и т.п.).

## 7. Сборки и место на диске

- Диск `C:` ограничен — **все сборки вести на диск `D:`**: `CARGO_TARGET_DIR=D:\Games\gwe-targets\<имя>`
  (общий каталог для ручных сборок — `D:\Games\gwe-targets\main`; агенты — `...\agent-<имя>`).
- Не дублировать target-каталоги: один каталог на задачу; после завершения задачи агент удаляет свой
  `D:\Games\gwe-targets\agent-<имя>` (и не оставляет копий в `gwe\target`).
- `gwe/target` на `C:` не использовать; старые `C:\Games\stalker\GW\gwe\target\agent-*` при обнаружении
  удалять (на 2026-12-24 так освобождено ~65 ГБ на C:).
- Тестовые ресурсы — `D:\Games\GlobalWarRust` (включая `gamedata\textures\ui`, 1.37 ГБ); исходники в
  `C:\Games\stalker\GW\GlobalWar` не изменять.
