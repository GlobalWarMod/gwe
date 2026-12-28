# 01. Ресурсы GlobalWar и совместимость форматов X-Ray

> **Статус на 28.12.2026 — Реализовано** · [Сводка](README.md#status) · `becdfb2`
>
> Инвентаризация ресурсов завершена. Для проверки реальных файлов доступны ридеры X-Ray и строгий режим `gwe-asset-dump`.
>
> **Границы реализации**
>
> Итог документа — перечень форматов. Применение DLTX, потоковая загрузка mip-уровней и полный охват DDS остаются задачами импорта.
>
> Проверено по [`tools/main.rs:158`](../crates/gwe-tools/src/main.rs#L158).

**Дата разведки:** 2026-12-23. Подсчёт — PowerShell по `GlobalWar/gamedata` (файлы на диске, включая
возможные дубли и `*.gitattributes`). Эталон поведения — исходники [`xray-16/src`](../../xray-16/src).

## 1. Инвентаризация `GlobalWar/gamedata`

| Папка | Файлов | Объём | Основные форматы | Заметки |
|---|---:|---:|---|---|
| `ai/` | 24 | <1 МБ | `.efd` | Таблицы `CPatternFunction` (`xrGame/ef_storage.cpp`), подпапки `alife/`, `common/` |
| `anims/` | 969 | 2.9 МБ | `.anm` 871, `.ppe` 81, `.anm1` 16, `.7z` 1 | Камера-анимации и пресеты пост-эффектов |
| `configs/` | 4 122 | 41.6 МБ | `.ltx` 3 030, `.xml` 1 089 (из них `ui/` — 266) | Вся игровая настройка, UI-разметка, локализация (`text/`) |
| `fonts/` | 68 | 21.3 МБ | `.ttf` | UI-шрифты |
| `levels/` | 3 209 | 6.73 ГБ | 37 уровней: `level`, `level.geom`, `level.geomx`, `level.cform`, `level.ai`, `level.game`, `level.spawn`, `level.details`, `level.hom`, `level.fog_vol`, `level.env_mod`, `level.ps_static`, `level.ltx`, `lmap#*.dds`, `level_lods*.dds`, `build_details.dds`, `*.ogf` 1 527, `*.dds` 1 070 | Геометрия, коллизия, ИИ-графы, лайтмапы, локальные модели |
| `meshes/` | 8 191 | 3.47 ГБ | `.ogf` 7 097, `.omf` 493, `.jpg` 487, `.ltx` 79, `.dm` 13, `.ini` 8, `.png` 4 | Модели, скелетные анимации, `.ltx`-описания |
| `objects/` | 0 | — | — | Пусто |
| `shaders/` | 2 550 | 2.7 МБ | `.ps` 1 165, `.vs` 576, `.s` 423, `.h` 308, `.gs` 14, `.ds` 6, `.cs` 5, `.hs` 3 | Подпапки: `r1` 240, `r2` 313, `r3` 478, `r4` 478, `r5` 541, `gl` 493, `shared` 5. **Пакет `r5` в `xray-16` рендера не имеет** (похоже, из ветки NVRHI-рендера) |
| `sounds/` | 35 776 | 7.56 ГБ | `.ogg` 35 759, `.wav` 1, `mp3` 1 | Звуковые базы |
| `spawns/` | 1 | 104.2 МБ | `all.spawn` (`.spawn`) | ALife-спавн всей игры |
| `textures/` | 30 310 | 12.42 ГБ | `.dds` 19 993, `.thm` 9 864, `.ltx` 259, `.ini` 101, `.seq` 26, `.tga` 13, `.ogm` 6, `.db` 2 | Текстуры + описания `.thm` |
| `scripts/` | 569 | — | `.script`, `.lua` (≈248 256 строк) | Lua-логика игры (X-Ray Lua API), аддоны (`addons.*` и др.) |
| Корень `gamedata/` | — | — | `shaders.xr` 241 КБ, `particles.xr` 3.3 МБ, `gamemtl.xr`, `lanims.xr`, `senvironment.xr`, `shaders_xrlc.xr` | Чанковые бинарные `.xr`-контейнеры |

`configs/` по подпапкам (`.ltx`): `models/capture` 167, `environment/weathers` 113, `weapons/AR` 85,
`misc` 77, `misc/trade` 71, `creatures/spawn_sections` 71, `zaton/smart` 63, `weapons/upgrades` 63,
`scripts/...` и др. — всего ~3 030 `.ltx`.

## 2. Форматы: что это и где эталон в `xray-16`

| Формат | Расширения | Эталонный загрузчик | Что нужно новому движку | Приоритет |
|---|---|---|---|---|
| LTX | `.ltx` | [`xrCore/xr_ini.cpp`](../../xray-16/src/xrCore/xr_ini.cpp); DLTX/слияние контента — [`xrCore/ContentMerge/`](../../xray-16/src/xrCore/ContentMerge/ContentMerge.h) | Свой парсер: секции, наследование, `#include`, подстановки; слой DLTX-патчей для аддонов/модов | **P0** |
| XML | `.xml` (`configs/ui/*`, прочие) | `xrGame/ui/UIXmlInit.*` (разметка `CUIXml`) | UI-схема своя; XML как источник данных/текстов/структуры экранов — по решению D6 | P1 |
| OGF | `.ogf` (меши, скелеты, LOD, деревья, частицы, fluid) | [`xrCore/FMesh.hpp`](../../xray-16/src/xrCore/FMesh.hpp) (типы `MT_*` 0–12, чанки `OGF_*` 1–26, версия формата 4), парсинг — `xrRender/FBasicVisual.cpp`, `xrRender/ModelPool.cpp`, `xrRender_R2/r2_loader.cpp`, `xrGame/level_preview_model.cpp` | Полный ридер: вершины/индексы (FVF-варианты), материалы/текстуры, скелет (`OGF_S_BONE_NAMES`, `S_SMPARAMS`, `S_MOTIONS`, `S_IKDATA`, `S_LODS`, `S_MOTION_REFS*`), дети (`OGF_CHILDREN*`), SWI (slide window), collision verts/idx, fastpath, tree/lod def | **P0** |
| OMF (анимации) | `.omf` | `xrRender/ModelPool.cpp:385`, `xrRender/SkeletonAnimated.cpp:1334` | Ридер motion-дефиниций (треки костей/ключи) → внутренний формат скелетных анимаций | **P0** |
| DDS | `.dds` | `xrRender/TextureDescrManager.*`, `ETextureParams.*`, загрузчик текстур старых рендеров | Ридер всех вариантов: legacy (A8R8G8B8/X8R8G8B8, 565, 5551, 4444, L8, A8L8, 24bpp), DX10-заголовки, кубмапы/массивы/3D; стриминг и mip-цепочки | **P0** |
| THM | `.thm` | [`xrRender/TextureDescrManager.cpp`](../../xray-16/src/Layers/xrRender/TextureDescrManager.cpp) | Параметры текстуры (тип, bump, detail, интенсивности, анимация) → материал-дескриптор | **P0** |
| OGG | `.ogg` (+ `.wav`) | `xrSound` (Vorbis) | Декодер Vorbis (и WAV), потоковое декодирование | **P0** |
| Level | `level`, `level.geom`, `.geomx`, `.cform`, `.details`, `.hom`, `.ps_static`, `.fog_vol`, `.env_mod`, `.ltx`, `lmap#*.dds`, `level_lods*.dds` | [`Common/LevelStructure.hpp`](../../xray-16/src/Common/LevelStructure.hpp) (чанки `fsL_*`, `hdrLEVEL`, `hdrCFORM`, `hdrNODES`), загрузка — `xrEngine/IGame_Persistent.cpp`, `xrRender_R2/r2_loader.cpp`, коллизия — `xrCDB/xrCDB.cpp` | Ридер уровня: статическая геометрия (VB/IB, visuals, шейдер-описания), порталы/секторы/HOM (опционально), лайтмапы, детали, коллизия (`cform` → BVH нового физдвижка) | **P0/P1** |
| AI-графы | `level.ai` (`LEVEL_GRAPH_NAME`), `level.game` | [`xrAICore/Navigation/level_graph.cpp`](../../xray-16/src/xrAICore/Navigation/level_graph.cpp), `game_graph.*`, `AISpaceBase.*` | Свой nav-граф из `level.ai` (узлы/линки), межлокационный граф из `level.game` для ALife/LOD | P1 |
| Spawn | `spawns/all.spawn`, `level.spawn` | [`xrGame/alife_spawn_registry.cpp`](../../xray-16/src/xrGame/alife_spawn_registry.cpp) (`*_header`, `*_spawn`), `Level_load.cpp` | Ридер версионных чанков спавна → сущности ECS/ALife (ALife-объекты, секции LTX, свойства) | P1 |
| ANM (камера) | `.anm`, `.anm1` | [`xrEngine/ObjectAnimator.cpp`](../../xray-16/src/xrEngine/ObjectAnimator.cpp), `xrCore/Animation/Motion.hpp`, `xrEngine/FDemoPlay.cpp` | Опционально: катсцены/камера-скрипты | P2 |
| PPE | `.ppe` | `xrCore/PostProcess/PostProcess.hpp` | Пост-эффекты: параметры из X-Ray → новый пост-пайплайн (или свои пресеты) | P2 |
| SEQ / OGM | `.seq` 26, `.ogm` 6 | `xrRender/D3DUtils.cpp:198`, `dxUIRender.cpp:158`, `ETextureParams.cpp:404` | Анимации текстур UI / видео (`ogm`) — переписать (ffmpeg/собственный декодер — позже) | P2 |
| EFD | `.efd` (24) | [`xrGame/ef_storage.cpp`](../../xray-16/src/xrGame/ef_storage.cpp) | Таблицы функций-оценок; в новом ИИ — заменяются весами/утилитами GOAP (см. [04](04-goap-ai.md)) | P2 |
| `.xr` контейнеры | `shaders.xr`, `particles.xr`, `gamemtl.xr`, `lanims.xr`, `senvironment.xr`, `shaders_xrlc.xr` | `xrRender/PSLibrary.cpp`, `ResourceManager_Loader.cpp`, `xrParticles` | Понадобятся только если захотим тянуть описания материалов/частиц X-Ray; на старте — новый формат материалов | P2 |
| Particles | `particles.xr`, `.pe`/`.ppe` | `xrParticles` (PAPI) | Свой партикл-систем на GPU; конвертер описаний или новые эффекты | P2 |
| Shaders | `.vs/.ps/.gs/.ds/.cs/.hs/.h/.s` (2 550 шт.) | `xrRender/ResourceManager*`, `PSLibrary*` | **Не совместимы.** Новый шейдерный пайплайн (WGSL/SPIR-V); X-Ray-описания используются только как источник «какие эффекты нужны» | — |
| Scripts | `.script`, `.lua` (569 файлов, ~248 тыс. строк) | `xrGame/script_*` (LuaJIT 5.1 / `xrLua`), `addons.*` API | Не совместимы 1:1. Решение о Lua — D5; объём совместимости — D6 | — |
| TTF | `.ttf` (68) | UI-шрифты X-Ray | Новый текст-стек (шейпинг/растеризация) | P1 |

## 3. Что значит «совместимость ресурсов» (три уровня)

| Уровень | Что это | Входит в цель? |
|---|---|---|
| **L0. Форматы** | Движок читает файлы из `gamedata` напрямую: `.ogf`, `.omf`, `.dds`+`.thm`, `.ogg`, `.ltx`, `.xml`, `level.*`, `.spawn` | **Да, база** |
| **L1. Семантика данных** | Значения секций LTX/спавна/погод/оружия/ИИ-настроек сохраняют смысл (то же оружие с теми же цифрами, та же локация, те же NPC) | **Да, для подмножества, нужного новой игре** — объём определяется по мере переноса геймплея |
| **L2. Код модов** | Lua-скрипты X-Ray (`.script`), API `addons.*`, `.s`-шейдеры, UI-XML контролы, нативные плагины `gwp_api.h` | **Нет** без отдельного слоя совместимости; в MVP не обещаем (D6) |

Практическая граница: новый движок **не запускает X-Ray-скрипты**, а наша новая игра/моды пишутся под
новый Lua-API (если Lua остаётся) и новые материалы. Ассеты (модели, текстуры, звук, локации,
конфиги) переиспользуются.

## 4. Политика ассет-пайплайна

1. **Источник истины — исходные файлы `gamedata`** (плюс overlay аддонов и DLTX-патчи, как в моде
   проекта). Прямой ридер форматов X-Ray в рантайме — чтобы моды и аддоны работали без пересборки.
2. **Кэш производных данных** (декодированные DDS-тайлы, распарсенные OGF-меши/OMF-треки,
   BVH из `level.cform`, нормализованные LTX) — в `appdata` по хешу содержимого + версии схемы кэша.
   Никогда не пишем в `gamedata` (грабли из [ревью NVRHI PR](../../plans/oxr_nvrhi_review/README.md): `.ozz`/`skyv`/PBR-конвертер писали в `gamedata`).
3. **Опциональный оффлайн-кукер** (позже) для ускорения загрузки/валидации; не обязателен для запуска.
4. **Отсутствие FATAL на данных:** битые/недостижимые ассеты — предупреждение + fallback (см. 303
   битых `ogf/omf` из ревью PR: там это фаталило запуск на нашем контенте).
5. **Валидатор ассетов** — отдельная CLI-утилита (в духе будущего `gw-asset-dump`), которая прогоняет
   все `ogf/omf/thm/ltx/level.*` и выдаёт отчёт; используется в CI и при отладке контента.

## 5. Что важно знать из прошлых находок (чтобы не наступить дважды)

- **DDS-форматы:** в X-Ray-контенте встречаются legacy-варианты (`565/5551/4444/L8/A8L8/24bpp`) и
  DX10-заголовки/кубмапы — ридер обязан их покрывать (в PR NVRHI это часть ассетов ломалась).
- **Палитра костей/скиннинг:** фиксированные лимиты (16384 матрицы на кадр в PR) ломаются на больших
  боях GW; в новом движке никаких FATAL-лимитов — хранение матриц без глобального потолка, LOD.
- **Стриминг:** в PR не было `texture_lod`/стриминга — 20k DDS грузились синхронно; у нас — стриминг
  и бюджет VRAM с деградацией.
- **Ошибки в моделях:** часть `ogf` ссылается на отсутствующие `omf` (в т.ч. HUD-оружие с костями
  `addon_*`); наш ридер должен деградировать (кость без трека — статичная поза, лог-предупреждение).
- **Объём:** 6.7 ГБ уровней и 12 ГБ текстур — асинхронная загрузка и ленивость обязательны с нуля.
