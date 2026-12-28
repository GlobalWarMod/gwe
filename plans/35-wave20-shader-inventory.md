# 35. Волна 20A1 — классификатор blender-имён шейдеров GW, покрытие `factory`/`labx8`, пресеты `--rpreset`/`--rspec`

> **Статус на 28.12.2026 — Реализовано** · [Сводка](README.md#status) · `becdfb2`
>
> Реализованы `classify`, инвентаризация `fsL_SHADERS`, пресеты CLI и отчёт. Есть тесты для factory и labx8.
>
> **Границы реализации**
>
> Сбор имён из OGF и применение всех параметров `rspec` вне 20A1. Deferred-lite и тональное отображение X-Ray добавлены позже.
>
> Проверено по [`render/shader_names.rs:355`](../crates/gwe-render/src/shader_names.rs#L355).

**Исходный статус:** выполнено 2026-12-24 (D25, задача 20A, часть 20A1). Коммитов нет.
Объём: классификатор семейств, сбор имён из материалов уровней, разбор `rspec_*.ltx` /
`shaders_new_*.ltx` / `shaders_vanilla.ltx`, CLI-флаги, отчёт покрытия.
WGSL-пассы `deffer`/`accum`/`combine` (deferred-lite) в эту часть не входили — их ключи
зарезервированы (см. раздел 6).

## 1. Файлы и структуры

| Файл | Что добавлено |
|---|---|
| `crates/gwe-render/src/shader_names.rs` (новый) | `GweShaderFamily` (16 семейств), `classify(name)`, `normalize_shader_name`, `GweShaderFamily::{as_str, human_name, shader_files, is_supported, ALL}`, `FamilyCoverage`, `ShaderCoverage::{from_histogram, supported_percent}` |
| `crates/gwe-render/src/preset.rs` (новый) | `PresetValue` (`Bool`/`Int`/`Float`/`Str`), `RenderPreset` (+ alias `RenderSpec`), `parse_str`/`from_file`/`merge`, `get_*`, `keys`, `type_counts`, `applied_keys`/`reserved_keys`, `RPRESET_NAMES`, `APPLIED_KEYS`, `is_applied_key`, `shadow_quality_to_pcf` |
| `crates/gwe-render/src/lib.rs` | экспорт модулей `preset`, `shader_names` и типов |
| `crates/gwe-render/Cargo.toml` | зависимость на существующий крейт `gwe-assets` (ради `gwe_assets::ltx::LtxDocument`); новых крейтов нет |
| `crates/gwe-assets-xray/src/shader_inventory.rs` (новый) | `ShaderName { name, count }`, `ShaderInventory { level, table_entries, material_entries, named_entries, unnamed_entries, names: BTreeMap<String,u32>, warnings }`, `from_level`, `from_raw_entries`, `unique`, `total`, `sorted_names`, `count` |
| `crates/gwe-assets-xray/src/lib.rs` | экспорт модуля и типов |
| `crates/gwe-assets-xray/tests/shader_inventory.rs` (новый) | проверки реальных таблиц `factory`/`labx8` (числа ниже) |
| `crates/gwe-app/src/shader_report.rs` (новый) | загрузка `levels/<level>/level` без GPU, `report_lines` для `--report-shaders` |
| `crates/gwe-app/src/main.rs` | флаги `--rpreset`, `--rspec`, `--report-shaders`; поля `Config`: `rpreset`, `rspec`, `report_shaders`, `cli_shadows`/`cli_shadow_distance`/`cli_shadow_pcf`/`cli_tonemap`, `sun_lumscale`, `amb_lumscale` (по умолчанию `1.0`); `load_preset`, `preset_summary_lines`, `apply_preset_to_config`; применение яркостей в `apply_render_options`; строка сводки в `print_render_options`; 2 теста |
| `crates/gwe-app/src/main.rs` (`mod shader_report`) | подключение отчёта |

`renderer.rs` не менялся (только использованы существующие `set_shadows`, `set_tonemap`,
`set_environment`, `environment()`). `gwe-app/src/level.rs`, `gwe-headless`, `gwe-ui`,
`gwe-lua-api`, корневой `Cargo.toml` не тронуты.

## 2. Классификатор `blender-имя → семейство GWE`

Нормализация (`classify`): trim, нижний регистр, `/` → `\`; берётся последний компонент
пути (`folder\stem`); от `stem` отрезается `%`-вариант и суффиксы-декорации
(`_msaa*` с цифрами, `_nomsaa`, `_lod0..3`, `_minmax`/`_nominmax`, `_hq`/`-hq`,
`_db-hq`/`_d-hq`/`_db`, `_new`/`_old`, `_d`, `_v`). Пустое/неизвестное имя → `Unknown`
(без паники).

Реальные группы имён (по `gamedata/shaders/r3` и легаси-именам blender'ов из
`xray-16/src/Layers/xrRender/blenders`):

| Семейство | Признаки классификации | Представители файлов r3 | Пайплайн GWE |
|---|---|---|---|
| `deffer` | `stem` начинается с `deffer`; `stem == "default"`; folder `def_shaders`, `flora`, `levels`, `details` | `deffer_base_bump.ps/.vs`, `deffer_base_flat.ps`, `deffer_base_lmh_bump.ps`, `deffer_model_bump.vs`, `deffer_tree_bump.vs`, `deffer_particle.ps`, `deffer_impl_flat.ps` | **supported** (world forward: opaque/alpha-test/blend/additive, lightmap, detail, PBR-lite) |
| `accum` | `accum*` | `accum_sun.ps`, `accum_sun_near/far`, `accum_omni_normal/transluent`, `accum_spot_normal/fullsize`, `accum_indirect`, `accum_volumetric`, `accum_emissive`, `accum_base` | reserved (deferred-lite, 20A2) |
| `combine` | `combine*`, `copy*`, `mark_msaa*`, `create_minmax*`, `gather`, `depth_downs`, `depth_upscale`, `distort*` | `combine_1.ps/.vs`, `combine_2_aa/naa.ps`, `combine_volumetric.ps`, `copy.ps`, `copy_p.ps`, `depth_upscale.ps` | **supported** (Primary Composite: HDR-сумма + tone map + UI) |
| `water` | `water*` или токен `water` | `water.ps/.vs`, `water_soft.*`, `waterd.*`, `waterd_soft.*` | reserved (20B) |
| `flui` | `fluid*` | `fluid_advect`, `fluid_divergence`, `fluid_project`, `fluid_gaussian`, `fluid_raycast_quad`, `fluid_common.h` | reserved (20B) |
| `sky` | `sky*`, `clouds*` | `sky2.ps/.vs`, `clouds.ps/.vs/.s` | **supported** (процедурное небо) |
| `ssao` | `ssao*` | `ssao.ps`, `ssao_blur`, `ssao_calc`, `ssao_hbao`, `ssao_hdao.ps/.cs`, `ssao_hdao_new` | reserved |
| `gloss` | `gloss*`, `ssfx_gloss*` | отдельных `gloss_*` в r3 нет (SSFX-глосс живёт в `rain_apply_gloss*` → `rain` и в `shaders_new_*`: `ssfx_gloss_*`) | reserved |
| `hud` | `hud*`, `gw_bodycam*`, `friendly_indicator*` | `hud3d.ps/.vs`, `hud_font.ps`, `hud_crosshair.s`, `hud_overlay_resolve.ps`, `hud_bodycam_*.s` | reserved |
| `effects` | folder `effects` (кроме уже отобранных `water`), `effects*`, `models_*`, `selflight*`, токены `glow`, `add`/`aadd`, подстроки `wallmark`/`wmark` | `effects_gw_glow.s`, `effects_flare.s`, `effects_wallmark*.s`, `effects_lightplanes.s`, `selflight.s`, `wmark.vs`, `models_selflight.s`, `models_xdistort.s` | reserved |
| `particle` | `particle*` | `particle.ps/.vs`, `particle_hard`, `particle_blend`, `particle_distort`, `particle_s-add`, `particles_xadd.s` | reserved (20B) |
| `rain` | `rain*` (проверяется до `gloss`, поэтому `rain_apply_gloss*` → `rain`) | `rain_layer.ps`, `rain_patch_normal*.ps`, `rain_apply_normal*.ps`, `rain_apply_gloss*.ps` | reserved (20B) |
| `lmap` | `lmape*`, `shadow_direct*`, `base_lplanes*`, `models_lightplanes*`, `light*`, `lightplanes` — при `folder != "effects"` | `lmape.ps/.vs`, `base_lplanes.ps/.vs`, `shadow_direct_base.ps/.vs`, `shadow_direct_model.vs`, `shadow_direct_tree.vs` | **supported** (статические lightmap + CSM-тени) |
| `postprocess` | `postprocess*`, `post_processing*`, `pp_*`, `bloom_*`, `depth_of_field*`, `gasmask*`, `nightvision*`, `yuv2rgb*`, `fxaa*`, `preview_*`, `gw_*` (кроме `gw_bodycam*`), `font2` | `postprocess.ps`, `post_processing.ps`, `postprocess_cm.ps`, `bloom_build.ps`, `bloom_filter.ps`, `pp_blur.ps`, `depth_of_field.ps`, `gasmask_drops.ps`, `nightvision_gen_1.ps`, `fxaa.ps`, `yuv2rgb.ps` | reserved |
| `stub` | `stub*`, `dumb`, `vert`, `editor*`, `simple*`, `portal*` | `stub_default.ps/.vs`, `stub_notransform*.vs`, `stub_screen_space.vs`, `dumb.ps`, `vert.ps/.vs`, `portal.ps/.vs` | **supported** (процедурная заглушка/тест-сцена) |
| `unknown` | всё остальное (включая пустое) | — | — |

`is_supported()` = `true` для `deffer`, `combine`, `lmap`, `sky`, `stub`; остальные —
зарезервированы под deferred-lite (`accum`), водy/жидкости, SSAO, глосс, HUD-шейдеры,
частицы/дождь, пост-обработку.

## 3. Сбор имён из материалов уровней: как лежат материалы

**Находка:** в `D:\Games\GlobalWarRust\gamedata` нет `.ltx`-файлов материалов с ключами
`shader`/`compiler`/`blender` (каталога `gamedata/materials` нет; в `levels/factory` и
`levels/labx8` кроме `level.ltx`/`level_stat.txt` файлов нет). Материалы уровня в этом
контенте — таблица `fsL_SHADERS` файла `levels/<level>/level`: строки вида
`"<blender-имя>/<base-текстура>[,lmap#..,extra...]"` (уже парсится
`gwe-assets-xray::level::LevelShader`, `LevelShader::name` = blender-имя). Поэтому
`ShaderInventory::from_level` считает гистограмму `LevelShader::name` по непустым записям
таблицы; `BTreeMap<String, u32>` в публичном API, без `HashMap`.

`--report-shaders` (без GPU) печатает отчёт по уровню. Реальные числа:

| Уровень | Записей `fsL_SHADERS` | Непустых/именованных | Уникальных имён | Всего использований | `deffer` | `water` | `effects` | Покрыто пайплайном | Зарезервировано | `unknown` |
|---|---|---|---|---|---|---|---|---|---|---|
| `factory` | 1022 (вкл. резервную запись 0) | 1021 | 17 | 1021 | 1013 исп. / 13 имён | 1 / 1 | 7 / 3 | **1013 / 1021 (99.2%)** | 8 | **0** |
| `labx8` | 155 (вкл. запись 0) | 154 | 11 | 154 | 139 / 5 | 1 / 1 | 14 / 5 | **139 / 154 (90.3%)** | 15 | **0** |

Гистограмма `factory` (использований × имя → семейство):

```
 810 default                         deffer  supported
 111 def_shaders\def_vertex          deffer  supported
  24 def_shaders\def_objects_lod     deffer  supported
  18 def_shaders\def_trans           deffer  supported
  13 flora\leaf_wave                 deffer  supported
  11 def_shaders\def_trans_v         deffer  supported
   8 def_shaders\def_aref            deffer  supported
   8 flora\trunk_wave                deffer  supported
   6 def_shaders\def_aref_v          deffer  supported
   3 effects\glow                    effects reserved
   2 effects\lightplanes             effects reserved
   2 selflight                       effects reserved
   1 details\lod                     deffer  supported
   1 effects\water                   water   reserved
   1 levels\la14_rostok_factory_asphalt deffer supported
   1 levels\la14_rostok_factory_earth   deffer supported
   1 levels\la14_rostok_factory_grass   deffer supported
```

Гистограмма `labx8`:

```
  96 default                         deffer  supported
  38 def_shaders\def_vertex          deffer  supported
   4 effects\lightplanes             effects reserved
   3 effects\glow                    effects reserved
   3 selflight                       effects reserved
   2 def_shaders\def_aref            deffer  supported
   2 def_shaders\def_aref_v          deffer  supported
   2 effects\wallmarkblend           effects reserved
   2 effects\wallmarkmult            effects reserved
   1 def_shaders\def_trans           deffer  supported
   1 effects\water                   water   reserved
```

Итог: 100% имён обоих уровней распознаны (`unknown = 0`); непокрытые использования —
аддитивные эффекты (`effects\glow`, `effects\lightplanes`, `selflight`,
`effects\wallmark*`) и единственный `effects\water`, т.е. семьи 20B.

## 4. Парсер пресетов `rspec_*` / `shaders_new_*` / `shaders_vanilla`

Формат: **безсекционный** `key value` (не `key = value`). Парсер нормализует текст
(добавляет синтетическую секцию `[rspec]` и вставляет `=` после первого токена строк без
`=`) и отдаёт его существующему `gwe_assets::ltx::LtxDocument` (комментарии `;` и `//`,
кавычки, склейка строк — на нём). Значение типизируется по синтаксису:
`on/off/true/false/yes/no` → `Bool`, целое → `Int(i32)`, конечное дробное → `Float(f32)`,
остальное (перечисления `st_opt_low`, `auto`, списки `r2_dof`, кортежи `(a,b,c,d)`) → `Str`
(для списков есть `PresetValue::as_floats()`). Источник каждого ключа сохраняется
(`source_of`), `merge` накладывает второй файл поверх первого.

Реальные файлы (`D:\Games\GlobalWarRust\gamedata\configs`):

| Файл | Ключей | bool | i32 | f32 | string | применимо | зарезервировано |
|---|---|---|---|---|---|---|---|
| `rspec_minimum.ltx` | 62 | 19 | 22 | 14 | 7 | 6 | 56 |
| `rspec_low.ltx` | 61 | 18 | 22 | 14 | 7 | 6 | 55 |
| `rspec_default.ltx` | 63 | 18 | 23 | 14 | 8 | 6 | 57 |
| `rspec_high.ltx` | 60 | 18 | 23 | 13 | 6 | 6 | 54 |
| `rspec_extreme.ltx` | 60 | 18 | 24 | 12 | 6 | 6 | 54 |
| `rspec_gw_competitive.ltx` | 61 | 19 | 21 | 14 | 7 | 6 | 55 |
| `shaders_new_default.ltx` | 26 | 1 | 2 | 4 | 19 | 2 | 24 |
| `shaders_new_high.ltx` | 26 | 1 | 2 | 4 | 19 | 2 | 24 |
| `shaders_vanilla.ltx` | 4 | 1 | 0 | 3 | 0 | 2 | 2 |

Объединение по всем 9 файлам — **87 уникальных ключей**: 64 ключа `rspec_*`
(`ai_use_torch_dynamic_lights`, `ph_iterations`, `r1_detail_textures`, `r1_dlights_clip`,
`r1_glows_per_frame`, `r2_detail_bump`, `r2_dof`, `r2_dof_enable`, `r2_dof_far`,
`r2_dof_kernel`, `r2_dof_sky`, `r2_exp_donttest_shad`, `r2_gi`, `r2_ls_bloom_fast`,
`r2_ls_bloom_threshold`, `r2_ls_squality`, `r2_slight_fade`, `r2_soft_particles`,
`r2_soft_water`, `r2_ssao`, `r2_ssao_mode`, `r2_steep_parallax`, `r2_sun`,
`r2_sun_depth_far_bias`, `r2_sun_depth_far_scale`, `r2_sun_depth_near_bias`,
`r2_sun_depth_near_scale`, `r2_sun_far`, `r2_sun_focus`, `r2_sun_lumscale`,
`r2_sun_lumscale_amb`, `r2_sun_lumscale_hemi`, `r2_sun_near`, `r2_sun_near_border`,
`r2_sun_quality`, `r2_sun_shafts`, `r2_sun_tsm`, `r2_sun_tsm_bias`, `r2_sun_tsm_proj`,
`r2_tf_mipbias`, `r2_tonemap`, `r2_tonemap_adaptation`, `r2_tonemap_amount`,
`r2_tonemap_lowlum`, `r2_tonemap_middlegray`, `r2_volumetric_lights`,
`r3_dynamic_wet_surfaces`, `r3_msaa`, `r3_volumetric_smoke`, `r4_enable_tessellation`,
`r__actor_shadow`, `r__detail_density`, `r__detail_radius`, `r__dtex_range`,
`r__geometry_lod`, `r__render_scale`, `r__supersample`, `r__tf_aniso`, `r__wallmark_ttl`,
`rs_skeleton_update`, `rs_vis_distance`, `snd_cache_size`, `snd_targets`, `texture_lod`) и
23 ключа `shaders_new_*`/`shaders_vanilla` (`r4_new_shader_support`, `ssfx_blood_decals`,
`ssfx_florafixes_1/2`, `ssfx_gloss_method/minmax`, `ssfx_grass_interactive/shadows`,
`ssfx_hud_drops_1/2`, `ssfx_int_grass_params_1/2`, `ssfx_is_underground`,
`ssfx_lightsetup_1`, `ssfx_rain_1/2/3`, `ssfx_shadow_cascades`, `ssfx_wetness_multiplier`,
`ssfx_wetsurfaces_1/2`, `ssfx_wpn_dof_1/2`; плюс пересекающиеся `r2_sun_lumscale*`).
Отличия пресетов: `rspec_extreme` — единственный с `r2_sun on`; `r__actor_shadow` есть
только в `minimum` и `gw_competitive` (у них 19 bool-ключей); `r2_ssao_mode` есть в
`default`/`low`/`minimum`/`gw_competitive`, но отсутствует в `high`/`extreme`;
`r2_tonemap_middlegray` и `r__dtex_range` есть только в `default` (у него 63 ключа).

## 5. CLI: флаги и вывод

* `--rpreset <minimum|low|default|high|extreme|gw_competitive>` — читает
  `gamedata/configs/rspec_<name>.ltx`, и если рядом есть `shaders_new_<name>.ltx`,
  накладывает его поверх (там `r2_sun_lumscale 2.5`, `r2_sun_lumscale_amb 1.0`,
  `ssfx_*`). Неизвестное имя — ошибка (`bad --rpreset: ultra (expected minimum|low|...`) и
  код выхода 2 (без паники).
* `--rspec <file>` — явный файл (`rspec_*`, `shaders_new_*`, `shaders_vanilla.ltx`);
  отсутствующий файл — `error: cannot read ...`, код 2. Взаимоисключим с `--rpreset`.
* `--report-shaders` — печатает отчёт по уровню и выходит (GPU не создаётся).
* `--help` дополнен тремя строками.

Лог/вывод при `--rpreset high`:

```
preset: 83 key(s) from ...\rspec_high.ltx, ...\shaders_new_high.ltx | types: bool 19, i32 24, f32 15, string 25 | applied 6, reserved 77
  applied r2_sun = Some(Bool(false)) (from ...\rspec_high.ltx)
  applied r2_sun_far = Some(Int(180)) (from ...\rspec_high.ltx)
  applied r2_sun_lumscale = Some(Float(2.5)) (from ...\shaders_new_high.ltx)
  applied r2_sun_lumscale_amb = Some(Float(1.0)) (from ...\shaders_new_high.ltx)
  applied r2_sun_quality = Some(Str("st_opt_medium")) (from ...\rspec_high.ltx)
  applied r2_tonemap = Some(Bool(true)) (from ...\rspec_high.ltx)
...
shadows: off (2048x2048 per cascade x 2 cascades, distance 180 m, lambda 0.80, pcf 3x3, bias 0.0015/0.040) | tonemap: reinhard exposure 1.00
hdr: on (Rgba16Float scene targets + Composite tone map) | sky: on | weather: none (default clear sky)
preset: --rpreset high (configs/rspec_high.ltx) | sun x2.50, ambient x1.00
```

## 6. Что применено к текущему рендеру и что зарезервировано

Применимо сейчас (6 ключей, `APPLIED_KEYS`), всё через существующие настройки:

| Ключ | Куда применяется | Правило |
|---|---|---|
| `r2_sun` | `ShadowSettings.enabled` (`cfg.shadows`) | `on`/`off` |
| `r2_sun_far` | `ShadowSettings.max_distance` | clamp 1..=5000 |
| `r2_sun_quality` | `ShadowSettings.pcf_radius` | `st_opt_off/low`→0 (1×1), `st_opt_medium`→1 (3×3), `st_opt_high`→2 (5×5) |
| `r2_tonemap` | `TonemapSettings.mode` | `on`→`Reinhard`, `off`→`None` |
| `r2_sun_lumscale` | `Environment.sun_intensity *= x` | clamp 0..=8 (`1.0` без пресета = без изменений) |
| `r2_sun_lumscale_amb` | `Environment.ambient *= x` | clamp 0..=8 |

Явные CLI-флаги (`--shadows`, `--shadow-distance`, `--shadow-pcf`, `--tonemap`) имеют
приоритет над пресетом; без `--rpreset`/`--rspec` поведение идентично базовому (все новые
поля `Config` — `None`/`false`/`1.0`).

Зарезервировано (пишутся в пресет и считаются, но не потребляются): `accum`/`combine`
deferred-lite (`r2_sun_*` bias/scale/tsm/near/far-доп., `r2_gi`, `r2_exp_donttest_shad`,
`r2_volumetric_lights`, `r2_soft_water/particles`), SSAO (`r2_ssao*`), DOF/bloom
(`r2_dof*`, `r2_ls_bloom*`, `r2_ls_squality`), тонмап-параметры
(`r2_tonemap_adaptation/amount/lowlum/middlegray`, экспозиция не задаётся пресетами),
MSAA/тесселяция (`r3_msaa`, `r4_enable_tessellation`), wet surfaces/SSFX
(`r3_dynamic_wet_surfaces`, `r3_volumetric_smoke`, все `ssfx_*`), LOD/анизотропия/детали
(`r__geometry_lod`, `r__render_scale`, `r__supersample`, `r__tf_aniso`, `r2_tf_mipbias`,
`r__detail_*`, `r__dtex_range`, `r__wallmark_ttl`, `texture_lod`, `r__actor_shadow`),
R1-наследие (`r1_*`), звук/скелет (`snd_*`, `rs_*`), `ph_iterations`,
`ai_use_torch_dynamic_lights`, `r4_new_shader_support`.

## 7. Проверки

* `cargo test -p gwe-render`: **58 passed, 0 failed** (было 44; +14: 6 `shader_names`, 8 `preset`).
* `cargo test -p gwe-assets-xray`: **74 passed, 0 failed** (+3: unit-тест `shader_inventory`
  + 2 интеграционных `tests/shader_inventory.rs`; остальные наборы без изменений).
* `cargo test -p gwe-app`: **125 passed, 0 failed** (+5: 3 `shader_report`, 2 `main`).
* `cargo test --workspace`: **1021 passed, 0 failed** (136 наборов; база 999 + 22 новых),
  `$env:CARGO_TARGET_DIR='D:\Games\gwe-targets\agent-shaders'`.
* Release-сборка `cargo build --release -p gwe-app` — успешно (42.8 с; предупреждения
  `dead_code`/линкера существовали и раньше).
* Прогоны release-бинаря:
  * `gwe --root D:\Games\GlobalWarRust --level factory --frames 60 --no-vsync --rpreset high`
    → exit 0, `frames: 60 | avg frame CPU 1.822 ms | wall 168.2 ms (356.8 FPS)`;
    baseline без пресета: `frames: 60 | avg frame CPU 1.796 ms | wall 160.1 ms (374.8 FPS)`.
  * `--rspec ...\shaders_vanilla.ltx` → exit 0, 4 ключа (1 bool, 3 f32), applied 2
    (`r2_sun_lumscale`/`_amb` = 1.0), `frames: 60 ... (394.1 FPS)`.
  * Замер `--play --frames 240 --no-vsync`: **до** — `avg frame CPU 1.014 ms, wall 412.4 ms
    (582.0 FPS)`; **после** (`--rpreset high`) — `avg frame CPU 1.074 ms, wall 422.1 ms
    (568.6 FPS)`; разница ~2.3% (Reinhard-тонмап в Composite + шум), кадр не хуже.
  * `--report-shaders` по `factory`/`labx8` — вывод выше (раздел 3), exit 0.
  * Негативные: `--rpreset ultra` → `error: bad --rpreset: ultra (expected
    minimum|low|default|high|extreme|gw_competitive)`, exit 2; `--rspec D:\nope.ltx` →
    `error: cannot read ...`, exit 2; `--rpreset high --rspec x` → ошибка взаимоисключения.
* Скриншоты (`--fixed-time 1.0 --frames 30 --no-vsync`, 1280×720):
  * `C:\Users\ruut\.pi-desktop\scratch\2c105f17-c181-4e7e-a7d3-9847eb0728ef\w20_preset.png`
    — factory с `--rpreset high`: `mean=(79.2, 80.5, 79.4)`, `max=[161, 162, 163]`,
    `unique_colors=42166`;
  * базовый `w20_baseline.png` (без пресета): `mean=(86.7, 90.9, 95.1)`,
    `max=[217, 221, 226]`, `unique_colors=65088`.
  Разница визуально применима (Reinhard-тонмап сжимает света, солнце ×2.5), выбросов в
  белое нет.
* Каталог сборки `D:\Games\gwe-targets\agent-shaders` после проверок удалён.

## 8. Ограничения

* `.ltx`-материалов с ключами `shader`/`compiler`/`blender` в контенте нет — имена берутся
  из `fsL_SHADERS` уровня (`LevelShader::name`); сбор имён из `.ogf`/иных таблиц не
  добавлялся.
* Deferred-lite (`deffer`/`accum`/`combine` WGSL-пассы) — отдельная задача 20A2; в этой
  части только классификатор, покрытие и пресеты; `accum`/`combine`-семейства и
  большинство ключей `rspec` зарезервированы.
* Типизация значений пресетов — по синтаксису (целое `1` → `Int`, `1.0` → `Float`);
  списки/кортежи остаются `Str` (доступ к числам — `as_floats()`).
* `--rpreset` накладывает `shaders_new_<name>.ltx` (если файл есть), поэтому
  `r2_sun_lumscale` берётся из него (2.5 для `default`/`high`); без файла `shaders_new_*`
  действуют значения `rspec_*` (1.0).
* `r2_tonemap on` отображается на `TonemapMode::Reinhard` (отдельного X-Ray-тонмапа нет);
  параметры `r2_tonemap_adaptation/amount/lowlum/middlegray` не применяются.
* `value`-«политика рендера без новых флагов»: при отсутствии `--rpreset`/`--rspec`
  `Config` даёт `sun_lumscale = amb_lumscale = 1.0` и прежние `shadows`/`tonemap` —
  поведение и картинка не меняются.
