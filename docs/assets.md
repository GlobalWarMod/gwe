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
| `.ltx` (конфиги X-Ray) | `gwe-assets/src/ltx.rs` (505 стр.); запись — `ltx_edit.rs` + `ltx_write.rs` (§7) | `[section]` (имя к нижнему регистру), наследование `[section]:base1,base2`, `key = value` с сохранением порядка, дубликат ключа заменяет значение, комментарии `;` и `//`, многострочные значения с непарной кавычкой, `#include` относительно включающего файла (включая маски `*.ltx`), защита от циклов; отсутствующие include и диагностики копятся, а не роняют разбор |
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
  `gamedata/sounds/weapons/ak/ak_shoot1.ogg` (`…/ak/ak_shoot.ogg`; файла нет — синтетическая
  заглушка `gwe_sound::synth::gunshot`, голосовая фраза не используется), `ambient` —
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

GWE по умолчанию пишет только в `<root>/appdata/` (не в `gamedata/`). Единственное исключение —
явный `GamedataConfigsTarget` для `<root>/gamedata/configs` (план 50 §10 п.6–7, см. §7.4):

| Путь | Что | Кто пишет |
|---|---|---|
| `appdata/gwe_settings.ltx` | Архив CVars, секция `[cvars]`, строки `name = value` — только `archive`-cvar'ы, отличающиеся от дефолта; при чистом выходе — только изменённые **в рантайме** (не CLI) | `cvars_app::save_on_exit` (`cvars_app.rs:22`), команда `save` |
| `appdata/gwe_console_history.txt` | История консоли (последние 100 строк) | `console_app` (`cvars_app.rs:24`) |
| `appdata/controls.ltx` | Сохранённая раскладка привязок (LTX-формат, `[context.]action=binding`) | `input_app` (`crates/gwe-app/src/input_app.rs:16-18`), `gwe.input.rebind/save` |
| `appdata/gwe_clouds.ltx` | Переопределения облаков, секция `[clouds]`/`[gwe_clouds]`; приоритет `код > LTX > CLI > auto` | читается `gwe-render/src/clouds.rs:506-523` |
| `appdata/shaders_cache/gwe/` | Кэш компиляции шейдеров: SPIR-V (`.spv`) + `pipeline_cache.bin` (Vulkan `PipelineCache`, ~560 КБ) | `gwe-render/src/shader_cache.rs` (`CACHE_SUBDIR`, `shader_files.rs:28`); `--shader-cache on|off`, `--shader-cache-clear` |
| `gamedata/shaders/gwe/*.wgsl` | Копии канонических шейдеров — только по явному `--sync-shaders` (существующие не перезаписываются; `--sync-shaders-force` перезаписывает; по умолчанию синхронизация выключена, см. план 91/A/S1) | `gwe-render/src/shader_files.rs` |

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

## 7. Запись LTX: writer и line-preserving редактор (план 50 §4, W1)

Заготовка под будущий Lua `ini_file`/`system_ini`/`getFS():update_path` (сам Lua-слой — отдельная
задача). Крейт `gwe-assets`, зависимости не добавлялись. Парсер (`ltx.rs`) и `LtxDocument` не
менялись: единственная правка в `ltx.rs` — `strip_comment` стал `pub(crate)`, плюс новый
`impl LtxDocument` в `ltx_write.rs`. По решению владельца (план 50 §10 п.6–7) добавлен явный
write-target в `gamedata/configs` и выбор цели/оверлея (`GamedataConfigsTarget`,
`LtxSaveMode`/`LtxSaveTarget` — §7.4).

### 7.1. Модули и API

| Модуль | Что даёт |
|---|---|
| `gwe-assets/src/ltx_edit.rs` | `LtxEditor` — редактор, правящий **строки файла на месте** (см. 7.2) |
| `gwe-assets/src/ltx_write.rs` | `LtxTextStyle`/`LtxEncoding`/`LtxLineEnding`, `decode_ltx_bytes`, `encode_ltx_text`, `detect_line_ending`, `LtxDocument::to_ltx`/`to_ltx_bytes` (полная сериализация), `LtxWriteTarget`, `LtxFile`, `LtxWriteError`, `MAX_LTX_WRITE_BYTES`; реэкспортирует типы из `ltx_targets` |
| `gwe-assets/src/ltx_targets.rs` | target'ы записи: `MemorySink`, `AppDataTarget`, `GamedataConfigsTarget`, `LtxSaveMode`/`LtxSaveTarget` (реэкспортированы из `ltx_write` и корня `gwe_assets`) |

Всё реэкспортировано из корня `gwe_assets`. Имена не повторяют xray 1:1 (`set_value`/`remove_line`/
`contains_line`/`truncate_section`/`truncate_all`/`add_section`/`insert_section`/`set_section_base`/
`line_at`/`section_for_each`/`line_count`/`section_count`) — маппинг на `ini_file` делает Lua-адаптер.

### 7.2. `LtxEditor`: line-preserving правка

`LtxDocument` после разбора теряет комментарии, пустые строки, отступы, выравнивание `key<pad>=`,
`#include` и `[section]:base`. `LtxEditor` хранит **исходные строки** (`Vec<String>`) + стиль
(кодировка, перевод строк, наличие завершающего перевода), а разобранный вид
(`editor.document()`) переразбирается после каждой правки — чтение всегда совпадает с тем, что
увидит `LtxDocument::parse` после перезагрузки.

* Нетронутый файл возвращается **байт в байт** (`LtxEditor::from_bytes` → `to_bytes`).
* `set_value(section, key, value)` — заменяет только значение в строке `key = value`: отступ,
  выравнивание, регистр ключа и хвостовой комментарий (`; ...`) сохраняются; у многострочного
  значения удаляются строки-продолжения. Ключа нет (в т.ч. он пришёл по `[section]:base`) — новая
  строка дописывается в конец секции с отступом её ключей; нет секции — блок `[section]`
  дописывается в конец файла (имя секции пишется в нижнем регистре, как в движке).
  `set_value_with_comment(..., Some("текст"))` пишет `; текст`, `Some("")` снимает комментарий,
  `None` — оставляет как было.
* `remove_line(section, key)` — удаляет строки ключа (все дубликаты); `truncate_section` — все
  ключи секции, оставляя заголовок и комментарии; `remove_section` — заголовок и тело до
  следующего заголовка; `truncate_all` — весь документ (`ini_file:truncate()` движка стирает
  `DATA` целиком); `add_section`/`insert_section(name, bases)`/`set_section_base` — новые секции
  и правка `[section]:base`.
* Чтение: `get`, `contains_line` (`line_exist`), `contains_section`, `section`, `sections`,
  `section_names`, `section_for_each`, `section_count`, `line_count`, `line_at(section, i)` (`r_line`).
* `set_readonly(true)` запрещает любые правки (`LtxEditError::ReadOnly`), но `save`/`to_bytes`
  разрешены — как `CInifile::save_as` в движке.
* Ошибки ввода: `LtxEditError::{ReadOnly, InvalidSection, InvalidKey, InvalidValue, InvalidComment}`
  (пустое имя секции, `[`/`]`/`;`/`#`, `=` в ключе, перевод строки в значении/комменте).
* `is_dirty()` — была ли правка; `style()`/`set_style()` — кодировка и переводы строк.

### 7.3. Кодировки, переводы строк, комментарии, include/base

* **Кодировки** (`LtxEncoding`): `Utf8`, `Utf8Bom`, `Cp1251`. В GW-конфигах
  (`GlobalWar/gamedata/configs`, 3030 `.ltx`, 26 МБ) — UTF-8 CRLF без BOM, один файл с BOM
  (`plugins/xr_sound.ltx`) и один в CP1251 (`misc/trade/trade_zat_vnz.ltx`, невалидный UTF-8).
  Декодирование — как в `decode_text`: UTF-8, иначе байт-в-байт `U+0000..=U+00FF`, поэтому
  нетронутый CP1251 возвращается точно. Новые символы > `U+00FF` пишутся через таблицу CP1251
  (кириллица, `Ё/ё`, `№`, тире, кавычки, многоточие), непредставимые — `?`.
* **Переводы строк** (`LtxLineEnding`): определяются по исходнику (`CrLf`/`Lf`), по умолчанию
  `CrLf`; можно задать вручную через `LtxTextStyle`/`set_style`.
* **Комментарии** `;` и `//` сохраняются как текст строки (правка значения их не трогает).
* **`#include` и `[section]:base`** в `LtxEditor` не теряются (строки не переписываются), но и не
  резолвятся: `editor.document()` — это `LtxDocument::parse`, без раскрытия include. Полная
  сериализация `LtxDocument::to_ltx(style)` пишет `#include "..."` из `includes()` первыми, затем
  секции в порядке документа (`key = value`, `key =` для пустого значения, пустая строка после
  секции — как `CInifile::save_as`). Оговорка: парсер копирует элементы базовых секций внутрь
  секции, поэтому полная перезапись «сплющивает» наследование (значения те же) — существующие
  файлы править через `LtxEditor`.
* Пустой ключ (`w_string(section, "", value)` из `state_config.script:171`) **отклоняется**:
  парсер не умеет хранить «безымянную» строку (читает её как ключ с пустым значением). Решение —
  за Lua-адаптером (пропустить или отобразить на синтетический ключ).

### 7.4. Куда пишем: `LtxWriteTarget`, `MemorySink`, `AppDataTarget`, `GamedataConfigsTarget`, `LtxFile`

`gamedata` по умолчанию read-only: запись идёт только в переданный target. В `gamedata` пишет
единственный явный target — `GamedataConfigsTarget`, и только под `<root>/gamedata/configs`
(план 50 §10 п.6–7):

| Target | Назначение |
|---|---|
| `MemorySink` | в памяти (тесты, `create_ini_file`, dry-run): `get`/`get_text`/`contains`/`paths`/`len` |
| `AppDataTarget::new(<appdata root>)` | оверлей на диске: `configs/x.ltx` → `<root>/configs/x.ltx`, `$profile$/x` → `<root>/x`, `$addon_data$/<id>/x` → `<root>/addons/<id>/x` |
| `GamedataConfigsTarget::new(<game root>)` | запись в игровые конфиги (как GW): `system.ltx` → `<root>/gamedata/configs/system.ltx`, `misc/trade/x.ltx` → `<root>/gamedata/configs/misc/trade/x.ltx`, `configs/x.ltx` и `gamedata/configs/x.ltx` → туда же |

**`GamedataConfigsTarget`.** `new(root)` принимает корень игры (каталог с `gamedata/`, напр.
`D:\Games\GlobalWarRust` или тестовый корень) либо сам каталог `gamedata/`; методы: `root()`,
`configs_dir()`, `resolve(vpath)` (без I/O), `label()` = `gamedata-configs:<configs_dir>`. Корень,
который сам является `configs`, отклоняется. Виртуальные пути:

* `system.ltx`, `misc/trade/trade_zat_vnz.ltx` — GW-путь относительно `gamedata/configs` (то, во
  что резолвится движковый `$game_config$`);
* `configs/...` — относительно `gamedata/` (та же форма, что у `AppDataTarget`);
* `gamedata/configs/...` — относительно корня игры.

Префиксы `configs`/`gamedata/configs` сравниваются без учёта регистра ASCII, `\` допускается.
Остальные пути отклоняются (`InvalidPath`): `..`, абсолютные пути (`/`, `\`), диск `C:`, NUL,
пустой путь, `$game_config$`/`$game_data$`/`$addon$`/`$addon_data$`/`$profile$` и любые другие
`$alias$` (алиас в `configs/...` резолвит вызывающий адаптер), любой `gamedata/...` вне
`gamedata/configs` (`gamedata/plugins/...`, `gamedata/scripts/...`, `gamedata/x.ltx`), а также
недопустимые в Windows имена файлов (`:`, `*`, `?`, `"`, `<`, `>`, `|`, управляющие символы,
хвостовые точка/пробел, зарезервированные `CON`/`NUL`/`COM1`…). Отсутствующие подкаталоги внутри
`configs` создаются по требованию. После создания каталога назначения его канонический путь
сверяется с каноническим `gamedata/configs`, поэтому запись сквозь символическую ссылку наружу
отклоняется (`InvalidPath`); это best effort — сама `configs` может быть ссылкой/джункшном.
Лимит `MAX_LTX_WRITE_BYTES` (8 МиБ; самый большой GW-конфиг ~350 КБ) проверяется до любой записи;
запись атомарная (временный файл рядом + `rename`, при ошибке временный файл удаляется, прежний
файл не обрезается).

**Безопасность `AppDataTarget`** (`LtxWriteError::{ReadOnly, InvalidPath, TooLarge, Io}`):
`..`, абсолютные пути (`/`, `\`, диск `C:`), NUL, пустой путь, `$game_config$`/`$game_data$`/
`$addon$` и любые неизвестные `$alias$`, компонент `gamedata` — отклоняются; корень-`gamedata`
не принимается как overlay (`AppDataTarget::new`). Лимит размера и атомарность — те же
(`write_atomic` общий для обоих дисковых target'ов).

**Выбор цели/оверлея (`LtxSaveMode`, `LtxSaveTarget`).** Для будущего `ini_file`/`getFS` есть
явный селектор:

* `LtxSaveMode::{AppData, GamedataConfigs, Both}` (+ `as_str()`);
* `LtxSaveTarget::new(appdata_root, game_root, mode)` — держит оба target'а (`appdata()`,
  `gamedata_configs()`), `mode()`/`set_mode(mode)` и сам реализует `LtxWriteTarget`, поэтому
  работает с `LtxFile::save`/`save_as`/`LtxEditor::save` без изменений; `label()` —
  `appdata:<root>` / `gamedata-configs:<configs>` / `both(<...>, <...>)`.

`AppData` пишет только в оверлей, `GamedataConfigs` — только в `gamedata/configs` (GW-путь
допустим), `Both` — в оба: сначала `gamedata/configs`, затем оверлей; это не одна транзакция
(при ошибке второй записи первая остаётся), а путь обязан быть в форме `configs/...` (иначе
`InvalidPath`: в двух деревьях один виртуальный путь разошёлся бы). Молчаливого выбора между
`appdata` и `gamedata` нет — режим задаёт вызывающий код; запись в конкретный target
(`target.appdata()`/`target.gamedata_configs()`) идёт в обход другого.

**Чтение после записи.** `AssetRoot` не кэширует файлы: `AssetRoot::find`/`read` каждый раз идут
на диск (точное совпадение, затем case-insensitive обход), поэтому после `save` через
`GamedataConfigsTarget` (или `LtxSaveTarget`) `LtxFile::read(&root, "configs/...")` и
`AssetRoot::read_text` сразу видят новый файл и новые значения — перезагрузка/`reload` не нужны;
кэш и инвалидация остаются за `gwe-configs`/Lua-адаптером (`gwe.configs.invalidate`). Для
`appdata`-оверлея поведение прежнее: его читает слоистый VFS, а не `AssetRoot`.

`LtxFile` — обвязка «прочитать → править → записать» для Lua-хендла: `LtxFile::read(&root,
vpath)` / `from_bytes` / `from_editor`, `path()`, `editor()`/`editor_mut()`, `save(&target)`,
`save_as(&target, vpath)`, `with_path(vpath)` (перепривязка после `save_as`, как у движка).
Автосохранения «на деструкторе» (`save_at_end`) нет — только явный `save`; флаги
`save_at_end`/`set_override_names` остаются хендлу Lua-адаптера.

### 7.5. Покрытие операций `ini_file` (план 50 §4.1)

| `ini_file` | Чем закрывается |
|---|---|
| `section_exist`, `line_exist`, `line_count`, `r_line`, `section_for_each`, `section_count` | `contains_section`, `contains_line`, `line_count`, `line_at`, `section_for_each`, `section_count` |
| `r_string`/`r_float`/`r_s32`/`r_u32`/`r_bool` | `get(section, key)` + конверсия в адаптере (`LtxSection::get` уже даёт строку) |
| `w_string(s, k, v, comment)` | `set_value` / `set_value_with_comment` |
| `remove_line` | `remove_line` |
| `truncate` | `truncate_all` (весь файл); `truncate_section` — очистка одной секции |
| `save_as`, `save_as_direct` | `LtxFile::save`/`save_as`/`with_path` + target (`AppDataTarget` / `GamedataConfigsTarget` / `LtxSaveTarget` с `LtxSaveMode`); `save_as_direct` = `to_bytes()` в конкретный target в обход другого |
| `set_readonly` | `set_readonly`/`is_readonly` |
| `set_override_names`, `save_at_end`, `fname` | не writer: флаги/путь хендла Lua-адаптера |
| `system_ini()`/`game_ini()`/`create_ini_file` | кэш и синглтоны — `gwe-configs`/Lua-адаптер; `LtxEditor::from_document`/`empty` — для новых документов |
| `getFS():update_path("$game_config$", …)` | алиас резолвится в виртуальный путь `configs/...` (или `gamedata/configs/...`); его принимают оба target'а — `AppDataTarget` и `GamedataConfigsTarget`, а куда реально писать, задаёт `LtxSaveMode` (сам FS — `gwe-lua-api`) |

### 7.6. Тесты и ограничения

* `crates/gwe-assets/tests/ltx_write.rs` (16 тестов) + 5 unit в `ltx_write.rs`:
  round-trip (байты и семантика, комментарии/порядок/include/base), правка/вставка/удаление/
  truncate/`section_for_each`/`line_exist`, новые секции и ключи, CP1251/UTF-8/BOM и переводы
  строк, отклонение `..`/абсолютов/`readonly`/переполнения, атомарная запись в overlay,
  `LtxFile`, большой синтетический документ (2000 секций), smoke на реальных конфигах
  (`faction_editor_config.ltx`, `axr_options.ltx`, `fonts.ltx`, CP1251 `misc/trade/trade_zat_vnz.ltx`,
  BOM `plugins/xr_sound.ltx`, `D:\Games\GlobalWarRust`: `system.ltx`, `fonts.ltx`; без данных — skip)
  и сплошной round-trip всех 3030 `.ltx` из `GlobalWar/gamedata/configs` (26 МБ, ~0.3 с в debug).
* `crates/gwe-assets/tests/ltx_write_gamedata.rs` (9 тестов) + 2 unit в `ltx_write.rs` (маппинг
  путей и режимы `LtxSaveTarget`): запись `GamedataConfigsTarget` только в temp-корень
  `<root>/gamedata/configs` (GW-пути, `configs/...`, `gamedata/configs/...`, создание
  подкаталогов, корень-`gamedata`), отклонение `..`/абсолютов/`C:`/алиасов/
  `gamedata/plugins|scripts`/NUL/пустых/запрещённых Windows-символов без следов на диске,
  атомарность и отсутствие `.tmp-*`, лимит 8 МиБ (ровно лимит — ок, +1 байт — `TooLarge`),
  IO-ошибка (каталог на месте файла; readonly-файл под Windows) с сохранением прежнего
  содержимого, CP1251/UTF-8 BOM/CRLF/LF, read→edit→save→read через `AssetRoot`/`LtxFile`
  (кэша нет — правка видна сразу), выбор `LtxSaveMode::{AppData, GamedataConfigs, Both}` и
  `LtxSaveTarget`, symlink-escape наружу из `configs` (best effort: без привилегии на symlink в
  Windows — skip), копия реального GW-конфига (`axr_options.ltx` или
  `D:\Games\GlobalWarRust\gamedata\configs\system.ltx`) в temp-корне: правка и обратное чтение,
  реальное дерево не пишется (без данных — skip).
* Ограничения: полная сериализация не сохраняет комментарии и «сплющивает» `[section]:base`
  (для существующих файлов — `LtxEditor`); `#include` в редакторе не резолвится (правки идут в
  файл, где строка записана, а не в включающий); многострочные значения при правке становятся
  однострочными; пустой ключ отклоняется; `save_at_end`-автосохранения нет; многопоточного
  доступа к одному `LtxEditor` нет (как и у `LtxDocument`); `GamedataConfigsTarget` пишет только
  под `<root>/gamedata/configs` (каталог создаётся при первой записи), `$alias$` не резолвит
  (это делает FS-адаптер), `Both` не транзакционен, проверка ссылок — best effort; выбор
  режима (`AppData`/`GamedataConfigs`/`Both`) и политика для скриптов (когда писать в
  `gamedata/configs`, а когда в оверлей) — за Lua-адаптером `ini_file`/`getFS`.
