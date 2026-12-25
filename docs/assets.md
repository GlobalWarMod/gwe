# Ресурсы и форматы X-Ray / GlobalWar в GWE

Что GWE читает из ресурсов игры, каким крейтом и что **не** поддерживается. Форматы
описаны по коду (модули-парсеры — `crates/gwe-assets-xray/src/*.rs` и др.), эталонные
реализации X-Ray указаны в doc-комментариях модулей. Политика совместимости (R7): **L0**
(форматы) + **L1** (семантика данных) — да; **L2** (Lua-скрипты, шейдеры `.s`, UI-разметка
X-Ray) — нет.

## 1. Где лежат ресурсы

* **Корень (`--root`)** — каталог, который *содержит* `gamedata/` (`D:\Games\GlobalWarRust`)
  или сам `gamedata/`. VFS — `gwe-assets/src/vfs.rs`: виртуальные пути всегда через `/`
  (`\` нормализуется), поиск **регистронезависимый**, выход за корень (`..`) запрещён.
* **Проверенный тестовый корень** `D:\Games\GlobalWarRust` (значение `--root` по умолчанию в
  `gwe` и `gwe-headless`): `gamedata/{ai, anims, configs, fonts, levels, meshes, scripts,
  sounds, shaders, spawns, textures}` + `appdata/` в корне. Уровней в нём 3: `factory`,
  `labx8`, `fake_start`. В контенте мода `GlobalWar/gamedata` — **37** уровней
  (`GlobalWar/gamedata/levels`, посчитано на месте).
* **Уровень:** `gamedata/levels/<level>/` — `level`, `level.geom`, `level.cform`, `level.ai`,
  `level.game`, `level.spawn`, `level.details`, `level.ltx`, `build_details.dds`,
  `level_lods.dds`, `level_lods_nm.dds`, `lmap#*.dds`, `terrain/`. GWE читает
  `level`, `level.geom`, `level.cform`, `level.ai`, `level.game`, `level.spawn`,
  `level.details` и текстуры (`materials.rs`: `lmap#*.dds`, LOD, detail).
* **Шейдеры:** канонические — `gwe/shaders/gwe/*.wgsl` (32 файла в репозитории, включая
  `common`-модули); движок читает `<root>/gamedata/shaders/gwe/*.wgsl` (порядок поиска:
  `--shader-dir` → ресурсы игры → рядом с exe → репозиторий), при старте копирует недостающие
  файлы (см. render.md §12). Шейдеры/материалы X-Ray (`.s`, `r1`–`r5`, `gl`) **не
  поддерживаются** — материалы уровней классифицируются по blender-имени
  (`gwe-render/src/shader_names.rs`, отчёт `--report-shaders`).

## 2. Поддерживаемые форматы и модули

| Формат / файлы | Где разбирается | Что читается |
|---|---|---|
| `.ltx` (конфиги X-Ray) | `gwe-assets/src/ltx.rs` (505 стр.) | `[section]` (имя к нижнему регистру), наследование `[section]:base1,base2`, `key = value` с сохранением порядка, дубликат ключа заменяет значение, комментарии `;` и `//`, многострочные значения с непарной кавычкой, `#include` относительно включающего файла (включая маски `*.ltx`), защита от циклов; отсутствующие include и диагностики копятся, а не роняют разбор |
| `level` | `gwe-assets-xray/src/level.rs` | Контейнер чанков `fsL_HEADER`, `fsL_SHADERS` (таблица материалов `<blender>/<texture>[,lmap#..,extra]`), `fsL_VISUALS`, `fsL_PORTALS`, `fsL_LIGHT_DYNAMIC`, `fsL_GLOWS`, `fsL_SECTORS`; визуалы — OGF-потоки, ссылающиеся на общие VB/IB по id |
| `level.geom` | `level.rs` | `fsL_*` контейнер: вершинные буферы (D3D9 vertex declaration + сырые вершины), индексные буферы, slide windows (SWI, `fsL_SWIS`) |
| `level.cform` | `level.rs` | `hdrCFORM` + вершины + треугольники `CDB::TRI` — коллизия уровня (идёт в Rapier как статический тримеш) |
| `level.ai` | `level.rs` (заголовок `hdrNODES`) + `gwe-nav/src/graph.rs` | AI-граф: вершины (позиция, ссылки, cover, plane), поиск ближайшей ноды, A* |
| `level.game` | `level.rs` | Контейнер патрульных путей / `rpoint` |
| `level.spawn` | `level.rs` (`SpawnSummary`) + `gwe-alife/src/spawn.rs` | Плоский список чанков — один spawn-объект на чанк: id, секция, имя, позиция, угол, parent id, флаги |
| `all.spawn` | `gwe-alife/src/spawn.rs`, `game_graph.rs` | Заголовок + spawn-граф (chunk 1) + `CGameGraph` (chunk 4): уровни, вершины графа, CSR-рёбра, детерминированный Dijkstra |
| `level.details` | `gwe-assets-xray/src/details.rs` (2737 стр.) | Чанки: 0 — `DetailHeader` (version, obj_count, offs_x/z, size_x/z), 1 — объекты (`CDetail::Load`), 2 — слоты `DetailSlot` (16 Б, битовая упаковка). Слот = 2×2 м, 4×4 слота = cache cell 8×8 м; декомпрессия слота — детерминированный порт `CDetailManager::cache_Decompress` (Bayer 16×16, bilinear alpha). Отличия от X-Ray: PRNG `SplitMix64` вместо MSVC LCG, нет raycast вниз для `pos_y` |
| `.ogf` (визуалы) | `gwe-assets-xray/src/ogf.rs` (1082 стр.) | Чанки (версия, header, bbox, кости `OGF_S_BONE_NAMES`/`IKDATA`, текстуры, motions, SWI `OGF_SWIDATA`) + fast-path (`OGF_FASTPATH`), `OGF_SWICONTAINER` (id SWI-окна в `level.geom` для `MT_TREE_PM`), `OGF_TREEDEF2` (104 Б: `Fmatrix xform` + `c_scale[5]` + `c_bias[5]` — инстансы деревьев `MT_TREE_ST`/`MT_TREE_PM`). Форматы вершин (FVF-константы, `ogf.rs:88-92`): `1L`, `2L`, `NL`, `3L`, `4L` (+ маска FVF D3D9, `fvf_vertex_size`) |
| `.omf` (анимации скелета) | `gwe-assets-xray/src/omf.rs` (82 стр.) + `gwe-anim` | Чанки `OGF_S_SMPARAMS` (15) — партиция скелета и motion-дефы; `OGF_S_MOTIONS` (14) — count, имя, длина ключей, каналы на кость. Сэмплирование/скиннинг — `gwe-anim` (`Skeleton`, `AnimationClip`, `sample_clip`, `compute_skin_matrices`, IK, батч-скиннинг) |
| `.omf`/модели в `meshes/` | `gwe-app/src/npc.rs`, `sim_view.rs` | Модель NPC: `meshes/actors/stalker_hero/stalker_hero_1.ogf`, анимации из `stalker_animation.omf` (см. `npc.rs`) |
| `.dds` | `gwe-assets-xray/src/dds.rs` (1257 стр.) | Заголовок + декод первого мипа: legacy fourCC `DXT1` (BC1, включая 1-битную альфу), `DXT3` (BC2), `DXT5` (BC3), `ATI1`/`BC4U`, `ATI2`/`BC5U`; `DX10`-заголовок: `R8G8B8A8_UNORM/SRGB`, `B8G8R8A8_UNORM/SRGB`, `B8G8R8X8_UNORM`, `R8G8_UNORM`, `R8_UNORM`, BC1..BC5; маскированные форматы. Генерация мип-цепочек BC1..BC5 для файлов без мипов — `bc_mips.rs` (472 стр.). Кубокарта неба — `dds_cube_atlas`: только 2D-развёртка 3×2 из 6 граней без мипов (мипованные кубокарты отклоняются — фолбэк на процедурный градиент) |
| `.thm` (параметры текстуры) | `gwe-assets-xray/src/thm.rs` (245 стр.) | Чанки `0x0810` версия, `0x0813` тип, `0x0812` `STextureParams` (fmt, flags, border/fade color, mip_filter, width, height), `0x0814` ETType, `0x0815` detail (имя + `detail_scale`), `0x0816` материал, `0x0817` bump (virtual height, mode, имя), `0x0818` normalmap, `0x0819` fade delay. Используется для PBR-lite (bump/spectral) и описаний материалов |
| Секторы/порталы | `gwe-assets-xray/src/portal.rs` (904 стр.) + `bounds.rs` (808 стр.) | Граф секторов/порталов `level` и консервативный портальный куллинг; bounds/box'ы визуалов для фрустум- и far-куллинга (`gwe-app/src/cull.rs`) |
| `.ogg` (Vorbis), `.wav` | `gwe-audio-cpal/src/decode.rs` (symphonia: `decode_file`/`decode_bytes`), банк — `gwe-sound/src/bank.rs` | Декод в `DecodedAudio` (interleaved `f32`), кэш по пути, лимиты размера файла/памяти; ошибки — предупреждениями |
| UI X-Ray: `.xml` | `gwe-ui-xray/src/xml.rs`, `layout.rs` | X-Ray/GlobalWar UI XML (UTF-8 или CP1251, фрагменты, `#include`), `#include` строк; ресурсы: строки `configs/text/<lang>`, шрифты `configs/fonts.ltx` + TTF, `configs/ui/textures_descr`, цвета `color_defs.xml` (`gwe-ui-xray/src/{strings,fonts,textures,ltx}.rs`) |

## 3. Конфиги игры (данные)

* **`gwe-configs`** (`crates/gwe-configs/src/lib.rs`, 695 стр.) — типизированная read-only база
  поверх `.ltx`. Стартует с `configs/system.ltx`, идёт по его `#include` (в т.ч. маски
  `*.ltx`, относительно включающего файла, с защитой от циклов), затем дополнительно
  сканирует каталоги: `creatures/`, `zones/`, `misc/trade/`, `misc/upgrade_infos/`,
  `misc/outfit/`, `misc/outfit_upgrades/`, `misc/squad_descr/`, `misc/simulations/` и
  `trader.ltx` в корне `configs`. Типизированные представления: `CreatureDef`, `ZoneDef`,
  `TradeDef`/`TradeProfileDef`/`DiscountDef`, `UpgradeDef`/`UpgradeGroupDef`/
  `UpgradeEffectDef`/`UpgradeInfoDef`, `SpawnSectionDef` (секции с `class`/`visual`);
  диагностики (`errors`, `warnings`, `stats`, `report_line`).
* **`gwe-items`** (`crates/gwe-items/src/lib.rs`) — предметы/оружие/патроны/экипировка:
  `configs/system.ltx`, `configs/weapons/*.ltx`, `configs/misc/items/*.ltx`,
  `configs/misc/outfit/*.ltx` (с раскрытием `#include` и наследования секций). Сюда же:
  `Inventory` (список предметов + кошелёк), `items_from_spawn` (предметы из `level.spawn`),
  `TradeDb`/`TradeMarket` (`configs/misc/trade/**`), `EquipmentDb`/`EquipmentState`
  (аутфиты, слоты, апгрейды), `UpgradeCatalog` (`configs/misc/upgrade_infos/**`).
* **`gwe-dialogs`** (`crates/gwe-dialogs/src/parse.rs`, 1446 стр.) — XML-диалоги:
  `dialogs*.xml` (`<game_dialogs>` / `<dialog id>`; список файлов из `[dialogs] files` в
  `configs/system.ltx`, иначе все `dialogs*.xml` в каталоге), `character_dialogs*.xml`
  (`<start_dialog>` и подобные фрагменты), `character_desc*.xml` (профили
  `<specific_character id>` с `#include`). Строятся `Dialog`/`Phrase`/`Reply` с типизированными
  условиями/действиями; нечитаемые файлы и битый XML — диагностики, не паника.
* **`gwe-classes`** (`crates/gwe-classes/src/{lib,builtin}.rs`) — дерево классов серверных
  объектов X-Ray как данные: **69** классов `CSE_*` (`ClassRegistry::builtin()`), с
  родителем (первичным и вторичными базами), CLSID, дефолтным Lua-классом (`se_*`) и
  категорией; используется `gwe-configs`, `gwe-alife` и Lua-совместимостью
  (`gwe-lua-api::classes` → `cse_*`/`se_*`, `class`/`super`).
* **`gwe-alife`** — дополнительные данные офлайн-мира: `configs/scripts/<level>/smart/*.ltx`
  (smart-terrain конфиги, сопоставляются по имени с объектами `smart_terrain` из
  `level.spawn`), `configs/misc/squad_descr.ltx` (шаблоны отрядов), `all.spawn` и
  `level.spawn`.
* **Погода и пресеты рендера** — `configs/weathers/<name>.ltx` (`--weather`, секции часа
  `_00.._23`, небо/туман/вода/дождь/облака), `configs/weathers/thunderbolt.ltx`
  (`[thunderbolt_common]`: `altitude`, `delta_longitude`, `tilt`, `min_dist_factor`,
  `second_probability`/`second_propability`, множители `sky_color`/`sun_color`/`fog_color`),
  `configs/weathers/flares.ltx`; пресеты `configs/rspec_<name>.ltx`,
  `configs/shaders_new_<name>.ltx`, `configs/shaders_vanilla.ltx` (`--rpreset`, `--rspec`;
  разбор — `gwe-render/src/preset.rs`, использует 6 ключей из 87, остальные зарезервированы).
  Файлы `configs/weathers/environment.ltx`, `dynamic_weather_sections.ltx` в тестовом корне
  есть, но их **разбор не реализован** (render.md §10).
* **Прочее:** `configs/ui/textures_descr`, `color_defs.xml`, `configs/fonts.ltx`,
  `configs/text/<lang>` — для UI (`gwe-ui-xray`); `[dialogs] files` читается из `system.ltx`.

## 4. Что НЕ поддерживается (L2 и прочее)

* **Lua-скрипты X-Ray** (Lua 5.1 + LuaBind) и **шейдеры X-Ray** (`.s`, `r1`–`r5`, `gl`) —
  заменены собственными: LuaJIT 2.1 через `mlua` (скрипты модов переписываются, `docs/` Lua
  API) и WGSL-шейдеры GWE. UI-разметка X-Ray читается только как legacy-документ
  (`gwe-ui-xray`) для экранов GW (`--ui`), не как исполняемый UI-скрипт.
* **Звуковые классы/темы X-Ray** (`sound_theme`, `sounds_ar*` в конфигах) — не парсятся:
  `gwe-sound::SoundBank` связывает логическое имя с файлом, а приложение регистрирует
  фиксированный список ролей — `ROLE_CANDIDATES` в `crates/gwe-app/src/audio_app.rs:41-70`
  (для каждой роли — список кандидатов, побеждает первый существующий файл: полный контент
  GlobalWar, затем лёгкий тестовый корень): `footstep_a` —
  `gamedata/sounds/material/human/step/asphalt1.ogg` (фолбэк `gamedata/sounds/help_4.ogg`),
  `footstep_b` — `…/asphalt2.ogg` (`help_6.ogg`), `shot` —
  `gamedata/sounds/weapons/ak/ak_shoot1.ogg` (`gamedata/sounds/real/attack_3.ogg`), `ambient` —
  `gamedata/sounds/ambient/background/marsh_bkg_1.ogg` (`intro_music_1.ogg`). Лимиты декода:
  файл > `MAX_FILE_BYTES` (4 МиБ) пропускается, суммарный PCM — `MAX_TOTAL_PCM_BYTES`
  (64 МиБ) (`audio_app.rs:32-36`).
* **`configs/weathers/environment.ltx`, `dynamic_weather_sections.ltx`** — не читаются.
* **`.seq`-анимации, частицы (`level.ps_static`), `.geomx`, `level.hom`, `level.env_mod`,
  `level.fog_vol`** — файлы в уровнях есть, разбора в GWE нет (render.md §10).
* **Материалы X-Ray как LTX-файлы** (ключи `shader`/`blender`/`compiler` в `.ltx` материала) —
  в этом наборе контента их нет: материалами уровня является таблица `fsL_SHADERS` в `level`
  (`gwe-assets-xray/src/shader_inventory.rs:1-13`).
* **Сейвы X-Ray** — не поддерживаются (`docs/README.md` корневого репозитория, D10).
* Кубокарты неба с мипами отклоняются (фолбэк — процедурный градиент), см. §2 (DDS).

## 5. Записываемые файлы (appdata)

GWE пишет только в `<root>/appdata/` (не в `gamedata/`):

| Путь | Что | Кто пишет |
|---|---|---|
| `appdata/gwe_settings.ltx` | Архив CVars, секция `[cvars]`, строки `name = value` — только `archive`-cvar'ы, отличающиеся от дефолта; при чистом выходе — только изменённые **в рантайме** (не CLI) | `cvars_app::save_on_exit` (`cvars_app.rs:22`), команда `save` |
| `appdata/gwe_console_history.txt` | История консоли (последние 100 строк) | `console_app` (`cvars_app.rs:24`) |
| `appdata/controls.ltx` | Сохранённая раскладка привязок (LTX-формат, `[context.]action=binding`) | `input_app` (`crates/gwe-app/src/input_app.rs:16-18`), `gwe.input.rebind/save` |
| `appdata/gwe_clouds.ltx` | Переопределения облаков, секция `[clouds]`/`[gwe_clouds]`; приоритет `код > LTX > CLI > auto` | читается `gwe-render/src/clouds.rs:506-523` |
| `appdata/shaders_cache/gwe/` | Кэш компиляции шейдеров: SPIR-V (`.spv`) + `pipeline_cache.bin` (Vulkan `PipelineCache`, ~560 КБ) | `gwe-render/src/shader_cache.rs` (`CACHE_SUBDIR`, `shader_files.rs:28`); `--shader-cache on|off`, `--shader-cache-clear` |
| `gamedata/shaders/gwe/*.wgsl` | Копии канонических шейдеров (синхронизируются при старте; существующие не перезаписываются; `--sync-shaders-force` перезаписывает) | `gwe-render/src/shader_files.rs` |

## 6. Ограничения и заметки

* Тестовый корень `D:\Games\GlobalWarRust` — урезанный набор (3 уровня; часть `sky_*_cube`
  отсутствует — в волне 20 таких заглушек было 11, вместо них процедурный градиент). Материалы с
  отсутствующей базовой текстурой идут на общей заглушке `textures/ed/ed_not_existing_texture.dds`
  (если файл есть в корне) — см. render.md §11.
* Detail-текстура террейна берётся из THM/материалов (`textures/detail/detail_asfalt_det1`,
  `detail_scale = 16`, затухание к 50 м) — render.md §11.
* Числа из инвентаризации контента (`GlobalWar/gamedata`: 37 уровней и т.д.) — по месту;
  полная инвентаризация ассетов — `plans/01-assets-compat.md`.
* Все парсеры ресурсов собирают диагностики и **не паникуют** на битых файлах: уровни/конфиги
  возвращают `Result`/предупреждения, а приложение при сбое загрузки уровня откатывается на
  процедурную сцену (`--test-scene`).
