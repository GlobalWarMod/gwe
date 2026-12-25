# GWE — планы и ресерч (индекс)

Документы движка **GWE (GlobalWar Engine)**, репозиторий `gwe`. Статус: ресерч/проектирование,
2026-12-23. Сводка проекта — [../README.md](../README.md), принятые решения и открытые вопросы —
[07-decisions.md](07-decisions.md).
**Памятка по окружению (владелец, 2026-12-24):**
- `D:\Games\GlobalWarRust` — **наш рабочий тестовый корень**: сюда перенесено всё, что нужно GWE; **менять можно
  свободно** (добавлять/заменять текстуры, шейдеры, конфиги, данные для отладки).
- `C:\Games\stalker\GW\GlobalWar` — ресурсы мода отдельно, **только чтение** (их использует xray-16).
- `C:\Games\stalker\GW\gw-site` — вики мода xray-16, **не трогать**; доки GWE — только в `gwe/docs/`.
- Шейдеры GWE — WGSL в исходниках `crates/gwe-render/src/*.rs`; HLSL в `gamedata/shaders` движок не читает. (Обновлено 2026-12: WGSL вынесены в `gwe/shaders/gwe/*.wgsl` и читаются из `<root>/gamedata/shaders/gwe/` — план 42.)
- **После перезагрузки ПК (пауза 2026-12-25):** в `crates/gwe-app/src/main.rs` у теста `wave22_water_mode_and_camera_flags_parse` (~строка 4446) отсутствует закрывающая `}` и лишняя `}` в конце файла — из-за этого `cloud_flags_parse_and_fill_the_overrides` и последующие тесты вложены внутрь и не запускаются (`cannot test inner items`); поправить и прогнать `cargo test -p gwe-app --bin gwe`. `D:` почти заполнен (свободно ~3 ГБ) — чистить `D:\Games\gwe-targets\agent-*` и переносить сборки при необходимости. В очереди: врезка CVars+консоли и оверлея статистики (F3/`r_showfps`, ОС-метрики RAM/CPU, VRAM-отчёт) в `main.rs`; перф-оптимизации (кольцо `samples_ms`, скретчи `Renderer::frame`, кэш `TextureView`, `PortalCuller`, seq-скиннинг ≤128 NPC); ревью накопленного диффа; 21C `NetSession`; планы 38 §2 (погода v2), 39 (cutaway).


| Файл | Что внутри |
|---|---|
| [01-assets-compat.md](01-assets-compat.md) | Инвентаризация `GlobalWar/gamedata`, форматы X-Ray + эталонные загрузчики в `xray-16/src`, уровни совместимости L0–L2, политика ассет-пайплайна |
| [02-tech-research.md](02-tech-research.md) | Ресерч стека (версии/лицензии/ссылки): NVRHI vs wgpu, физика (Jolt/Rapier/Avian), звук, анимации, ECS/задачи, скрипты, UI/текст, GOAP |
| [03-architecture.md](03-architecture.md) | Контрактная архитектура (порты/адаптеры, спецификации, конформные тест-киты), workspace, модель кадра/MT, подсистемы, стриминг, моды, сейвы |
| [04-goap-ai.md](04-goap-ai.md) | GOAP: модель данных/WS, A*-планировщик (time-slice, параллельно по агентам), восприятие, исполнение, отряды, LOD/Tier 2 на 1000 NPC, PoC-план |
| [05-render-editions.md](05-render-editions.md) | Редакция A: контракт `gwe-rhi` + адаптер `wgpu`, FrameGraph, мультикамера `RenderView` (§2.5), NVRHI как опц. адаптер, AI-апскейл/FrameGen; редакция B (GL/ANGLE); спайки |
| [06-roadmap.md](06-roadmap.md) | Фазы 0–5, спайки S1–S10, критерии выхода, риски, ближайшие шаги |
| [07-decisions.md](07-decisions.md) | §1 принятые решения (R1–R10, D1–D9); §2 оставшиеся вопросы (D5, D8a, D7, D10–D16); §3 факты |
| [08-scripting.md](08-scripting.md) | Скрипты и моды: сравнение LuaJIT/Luau/WASM/QuickJS/Rhai, рекомендация LuaJIT через `mlua` без LuaBind, MT-модель (потоки/события), спайк S10 |
| [09-profiling.md](09-profiling.md) | Профилирование/метрики/Tracy/GPU-тайминги: рубежи off (feature `tracy` + `ProfileMode`), `gwe-profiler`, GPU-таймеры в RHI, покрытие зон, CLI, критерии приёмки |
| [10-phase0-results.md](10-phase0-results.md) | Итоги фазы 0: цифры всех спайков S1–S11, находка по физике персонажей и её решение, выводы и следующие шаги |
| [11-phase1-wave4.md](11-phase1-wave4.md) | Фаза 1 (волна 4): навигация `level.ai`, анимации OGF/OMF, симуляция 1000 NPC (1.3 мс/тик), зоны физики |
| [12-phase1-wave5.md](12-phase1-wave5.md) | Волна 5: навигация в симуляции 1000 NPC, GPU-скиннинг NPC, ALife (game graph/спавн/отряды), материалы/лайтмапы, Lua API v0 |
| [13-phase1-wave6.md](13-phase1-wave6.md) | Волна 6: материальные батчи в рендере, единый мир WorldSim+ALife+Lua, `gwe-ui` v0 (XML/лок/шрифты/draw list), ввод платформы (клавиши/захват/MouseDelta) |
| [14-ui-architecture.md](14-ui-architecture.md) | Архитектура UI (D19): свой retained-движок (taffy + parley/swash + UI-пасс через `gwe-rhi`), адаптивные единицы/брейкпоинты, темы, Lua-билдер; этапы UI-1…UI-5 |
| [15-render-optimization.md](15-render-optimization.md) | Оптимизации рендера и сборки кадра: zero-alloc кадр, параллельная запись видов, батчи/инстансинг, куллинг/LOD/GPU-driven/BC-текстуры, бюджеты CPU/GPU и этапы R-0…R-6 |
| [16-phase1-wave7.md](16-phase1-wave7.md) | Волна 7: играбельный каркас (камера от 1-го лица, физика игрока, WorldSim в `gwe-app`), рендер (UI-пасс, свет, инстансный скиннинг, адаптивная параллельная запись), `gwe-nav` фильтры (кольцо/этаж/steep/компоненты) |
| [17-ui-1-core.md](17-ui-1-core.md) | UI-1: ядро `gwe-ui` (taffy 0.17 + parley 0.14/swash, темы, адаптивные единицы/брейкпоинты, 9-slice, атлас, `UiDrawList`, hit-test/фокус) и перенос legacy в `gwe-ui-xray` |
| [18-wave8b.md](18-wave8b.md) | Волна 8b: UI-2 (GW-экраны через UI-пасс, реальные DDS), инстансный батч NPC + отсев, nav-фильтры в симуляции, границы визуалов/секторы/порталы, DDS-мипы и BC-данные |
| [19-wave9.md](19-wave9.md) | Волна 9: нативные BC1–BC5 с мипами/анизотропией (167→31 МБ factory), UI-3 (виджеты, virtual list, clip/scissor, ввод, рантайм), снапшоты мира (детерминизм factory, 0.41 МБ) |
| [20-wave10.md](20-wave10.md) | Волна 10: R-1 фрустум/far-куллинг уровня (play GPU −42 %, dc −15.5 %, баг `vertex.base` исправлен), точный снапшот v2 (физика+ALife, labx8 30/30), UI-4 (Lua `gwe.ui.*`) |
| [21-wave11.md](21-wave11.md) | Волна 11: UI-интеграция Lua в `gwe-app` (`gwe.loc`, HUD из `sim_tick`), CSM-тени + тонмаппинг в рендере, портальный куллинг (−65.6 % треуг. labx8) и BC-мипы |
| [22-wave12.md](22-wave12.md) | Волна 12: портальный куллинг + тени/тонмаппинг + BC-мипы в приложении, бой в симуляции (`--combat`, `damage`→Lua), полировка UI; Tracy-графики GPU |
| [23-roadmap-waves13-16.md](23-roadmap-waves13-16.md) | План волн 13–16 (автономно): управление-действия (D20), движение/коллизии, lmap/detail/blend и z-fighting, объекты спавна, экран управления/SDF/HDR, звук/предметы, PBR/LOD/оптимизации |
| [24-roadmap-waves17-20.md](24-roadmap-waves17-20.md) | План волн 17–20 (автономно): классы/конфиги как в xray-16 (D23), поведение NPC — схемы/GOAP/эвалуаторы/анимации/реакции/отряды (D24), торговля/диалоги/предметы/HUD, шейдеры — WGSL-порт семейств GW (D25) |
| [25-network-mp.md](25-network-mp.md) | Идентификаторы объектов `ObjectId = u32` (D26) и клиент-серверный мультиплеер (D27): `gwe-net`/`gwe-net-udp`, хост-игрок (`--host/--connect`), репликация/предсказание, выделенный сервер; волны 21–23 |
| [26-wave13.md](26-wave13.md) | Волна 13: движение/коллизии игрока (импульс в прыжке, KCC), `gwe-input` (D20: действия/биндинги/`controls.ltx`), материалы уровня (lmap/hemi, detail, blend, LOD-окна и дедуп → −58 % треугольников factory); приёмка, ревью, стресс-тесты |
| [27-wave14b-atlas-upload-note.md](27-wave14b-atlas-upload-note.md) | Заметка 14B: что нужно для инкрементального GPU-аплоада атласа UI (`Device::write_texture`, `Renderer::update_ui_atlas_pages`) |
| [28-wave14.md](28-wave14.md) | Волна 14: статические объекты из `level.spawn` и `--draw-colliders`, `gwe.input.*` в Lua + экран `controls`, HDR `Rgba16Float` + тонмап в Composite, небо/погода, SDF-UI; приёмка/ревью/стресс |
| [29-wave15.md](29-wave15.md) | Волна 15: звук (`gwe-sound`/`audio_app`: OGG-банк, шаги/выстрелы/эмбиент, 32 голоса), предметы/инвентарь (`gwe-items`, подбор по E, скрытие в куллинге), Lua API `gwe.items/inventory/actor/events`, HUD `hud_demo`; 759 тестов, ревью 1 major + 3 minor |
| [31-sdk-editors.md](31-sdk-editors.md) | SDK / in-game редакторы (D28, предварительно): отдельный бинарь `gwe-sdk` на общем рантайме `gwe-game` (релизный `gwe` без SDK/ImGui), ImGui-оверлей через `gwe-rhi`, проекты GWE (импорт X-Ray, свои форматы/кэш), Level Editor (полигоны/объекты/детали/секции/порталы/навигация), экосистема редакторов, волны SDK-0…SDK-6 |
| [30-wave16.md](30-wave16.md) | Волна 16: PBR-lite (THM bump/spec, 764 батча factory) + slope-bias теней, возврат NPC на пол (grounded 27.6→99.8 % на 10k), оптимизация симуляции (tick 9.00→6.5 мс), палитры скиннинга (upload 3.79→1.40 мс, 10k FPS 71→143), вики Lua API; 765 тестов |
| [32-wave17.md](32-wave17.md) | Волна 17: `gwe-classes` (69 `CSE_*`, CLSID/алиасы GW, 34→38 `se_*`), `gwe-configs` (952 файла, 17 133 секции, 218 существ/127 зон/70 трейдов/1522 апгрейда, 0 ошибок), Lua-классы `class/super`, `cse_*`, `spawn_all` (8036/22081), ревью 4 major + 8 minor исправлены; 824 теста |
| [33-wave18.md](33-wave18.md) | Волна 18: схемы/селекторы/`gwe.logic` (`gwe-ai/src/scheme.rs`, `gwe-lua-api/src/logic`), автомат анимаций NPC (`gwe-anim/src/state.rs`, 10 клипов OMF, 11 состояний), события/реакции/отряды/`SimBoard`/`gwe.alife` (`gwe-alife/src/board.rs`, `combat.rs`, `lua_bridge.rs`), снапшот `Logic` v1 + `Combat` v2, ревью 2 major + 13 minor исправлены; tick 1000 NPC 1.20 мс / 10k 5.66 мс, 880 тестов |
| [34-wave19.md](34-wave19.md) | Волна 19: торговля (`gwe-items/src/trade.rs`, `gwe.trade.*`: 70 торговцев, 6596 позиций, 120 724 вайтлиста), экипировка/апгрейды (`equipment.rs`/`upgrades.rs`, `gwe.actor.*`: 362 аутфита, 1522 узла/1510 групп/1522 эффекта), HUD+инвентарь (`gwe-ui/src/hud.rs`, `gwe-app/src/hud_app.rs`, `--ui-hud/--hud-inventory`), диалоги (крейт `gwe-dialogs`: 87 XML/841 диалог/4445 фраз, 0 errors/78 warnings; `gwe.dialogs.*`, `--dialog`, ветка `bar_arena_man_job`), ревью 3 major + 9 minor исправлены; 999 тестов |
| [35-wave20-recon.md](35-wave20-recon.md) | Разведка волны 20: семейства шейдеров r3 (deffer 97, accum 76, water/flui 46, …), RT/форматы xray-16 r3, порядок пассов, ключи `rspec`, материалы уровней (`fsL_SHADERS`) |
| [35-wave20-recon-b.md](35-wave20-recon-b.md) | Разведка 20B: `weathers/*.ltx` (27 файлов, 24 часовые секции), кубокарты неба, `water.ps`/`waterconfig.h`, дождь (2500 квадов), `particles.xr`/`env_ambient`/`flares`/`thunderbolt` |
| [35-wave20-shader-inventory.md](35-wave20-shader-inventory.md) | 20A1: классификатор blender-имён (16 семейств), покрытие factory 99.2 % / labx8 90.3 %, `--report-shaders`, `--rpreset/--rspec` (87 ключей, применены 6) |
| [36-wave20b-report.md](36-wave20b-report.md) | 20B: небо из кубокарты (атлас 3×2 BC1), облака `sky_oblaka`, шейдер воды, CPU-дождь; флаги `--no-clouds/--no-water/--no-rain`, `--weather-hour` |
| [37-wave20.md](37-wave20.md) | Волна 20 целиком: deferred-lite (`--deferred`, паритет 0.12–0.27 LSB, G-буфер 24 Б/пикс), небо/облака/вода/дождь, `frame-metrics`, тонмап `xray`, `docs/render.md`; 1048 тестов |
| [38-clouds-and-weather.md](38-clouds-and-weather.md) | План: система облаков слоями-деками (типы cirrus/altocumulus/cumulus/stratus/nimbus/cyclone, тени на земле, медленный дрейф) + настройки под другие игры/RTS (`CloudSettings`, `--clouds rts`) + погодные эффекты v2 (туман, дождь, молнии, флейры, часовой цикл) |
| [39-cutaway-occlusion.md](39-cutaway-occlusion.md) | План: cutaway-окклюзия — cvar (`cutaway`), при выделении NPC/объекта лучи (вверх и к камере) через `cast_ray_world`, вырез (dither/hide) в перекрытии в точке попадания; forward/deferred, ≤0.03 мс GPU, 0 при выкл. |
| [40-console-cvars.md](40-console-cvars.md) | План: CVars (реестр настроек движка/игр, типы/диапазоны/архив `gwe_settings.ltx`, перенос 91 CLI-флага, Lua `gwe.cvars.*`) + встроенная консоль на `gwe-ui` (ввод текста, команды `set/get/toggle/lua/stats`, история/автодополнение, `--console/--exec`) |
| [41-level-details.md](41-level-details.md) | План: `level.details` — формат (49 моделей, 90 601 слот, `build_details.dds`), дизеринг/инстансинг, рендер травы (новый WGSL-модуль, `--details/--detail-radius/--detail-density`), бюджет и приёмка |
| [42-external-shaders.md](42-external-shaders.md) | План: внешние шейдеры — WGSL в файлах ресурсов игры (`gamedata/shaders/gwe/`, канонические в репо `shaders/gwe/`, синк/оверрайды), минимальный препроцессор (`#include`, `#if hdr`), кэш компиляции (SPIR-V naga + Vulkan PipelineCache в `appdata/shaders_cache/gwe/`) |
| [43-perf-churn.md](43-perf-churn.md) | План: перф-чистка — per-frame аллокации `Renderer::frame`, кэш `TextureView`, кольцо `samples_ms`, seq-скиннинг ≤128 NPC, reuse `PortalCuller`, `TransientPool` eviction, Rapier log, `--fps-cap`/`Fifo`, эталонные замеры и приёмка |

Связанные документы воркспейса (вне репозитория `gwe`): `plans/optimization_mt/`,
`plans/oxr_nvrhi_review/`, `plans/opengl/`, `plans/world_simulation/`.
