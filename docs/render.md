# Рендер GWE

Справка по пайплайну рендера **GWE (GlobalWar Engine)**: forward и deferred-lite,
классификатор шейдеров GW, пресеты `--rpreset`/`--rspec`, погода/небо/облака/вода/дождь,
флаги CLI, инструменты метрик и финальные замеры волны 20.

Код рендера: `crates/gwe-render/` (`renderer.rs`, `framegraph.rs`, `shaders.rs`, `shadow.rs`,
`sky.rs`, `environment.rs`, `world.rs`, `skinned.rs`, `view.rs`, `scene.rs`, `ui.rs`,
`preset.rs`, `shader_names.rs`), контракт RHI — `crates/gwe-rhi/`, адаптер wgpu —
`crates/gwe-rhi-wgpu/`, CLI и сцены — `crates/gwe-app/src/main.rs`.

## 1. Кадр и виды

Кадр строится на FrameGraph (пул транзиентных текстур, один граф на вид; до 12 слотов
GPU-таймеров на вид). Виды по умолчанию (`view.rs`):

| Вид | Назначение | Цель | Размер | Интервал | Приоритет |
|---|---|---|---|---|---|
| `Primary` | основной вид (swapchain/окно) | swapchain | `--width` × `--height` (по умолчанию 1280×720) | 1 | Critical |
| `ScopeLens` | 3D-прицел | offscreen | 320×320, FOV 28°, zoom 2.0 | 1 | High |
| `RearView` | вид назад | offscreen | 320×180, FOV 70°, lod_bias 1 | 2 (каждый 2-й кадр) | Low |

Общие параметры:

* **HDR** — `RendererConfig::hdr` (`--hdr` по умолчанию, `--no-hdr` — legacy): при HDR сцена
  рисуется в `Rgba16Float`, экспозиция и тонмап выполняются в пассе **Composite** (только
  `Primary`); при `--no-hdr` сцена пишется в LDR `Rgba8Unorm`, а экспозиция/тонмап встроены в
  шейдеры (`tonemap_color`). `--no-hdr` полезен как A/B-переключатель старого
  LDR-конвейера (без HDR-цели и Composite-квада).
* **Окружение** (`Environment`, `environment.rs`): `sun_dir` (направление *на* солнце),
  `sun_color`, `sun_intensity` (по умолчанию 0.70), `ambient` (0.30,0.30,0.30), `fog_color`,
  `fog_density` (0 — туман выключен). Дефолт подобран под прежний вид сцены и **не меняется**
  без явных флагов/погоды/пресета.
* **Тонмап** (`TonemapSettings`, `shadow.rs`): `exposure` (0..=100, по умолчанию 1.0) и
  `mode`: `None` (x), `Reinhard` (`x/(1+x)`), `Aces` (Narkowicz), `Xray`
  (`x*(1+x/1.7²)/(x+1)`, кривая X-Ray из `r3/common_functions.h`, с 20C используется для
  `r2_tonemap on`).
* **Очистка**: `CLEAR_BG = (0.045, 0.06, 0.09)` (8-бит `(12, 15, 23)`), этот же цвет
  возвращает lighting-пасс для пикселей без геометрии.
* **FrameGraph: read-only depth.** Пасс, который только тестирует по depth-attachment (Sky,
  Transparent, Water; `PassNode::depth_write = false`), не считается писателем глубины: иначе
  Lighting (читает G-буфер + depth) и Sky/Transparent (читают цвет + depth) давали бы RAW+WAR,
  граф уходил бы в fallback на порядок объявления с `warn` на каждый вид каждый кадр. Depth в
  `writes` у таких пассов не указывается; графы deferred и forward планируются по зависимостям
  без цикла (тесты `framegraph.rs`: `deferred_graph_schedules_without_cycle`,
  `forward_water_graph_schedules_without_cycle`).
* Завершение кадра — Present-блит (`Present/BlitPass`).

## 2. Forward-пайплайн (по умолчанию, `--no-deferred`)

Для каждого активного вида в этом кадре:

1. **Shadow** — `N` depth-only проходов (по одному на каскад, `--shadows`; по умолчанию
   выключены и пассов нет). Кастеры — world opaque + alpha-test (aref), скиннинг NPC и
   тест-сцена. CSM: `ShadowSettings` по умолчанию 2 каскада × 2048², `max_distance` 120 м,
   `split_lambda` 0.8, `depth_bias` 0.0015, `normal_bias` 0.04, PCF 3×3 (`--shadow-*`
  переопределяют). Каскады считаются на CPU (`compute_shadow_cascades`), выбор каскада по
  глубине вида, PCF вручную в WGSL (`shadow_visibility`, `textureLoad` без sampler-compare).
  Схема стабильная (без shimmer при движении): границы светового ортобокса задаются
  bounding-сферой среза фрустума (`radius = sqrt((tan_x*end)² + (tan_y*end)² + (half_depth)²)`,
  зависит только от fov/aspect/сплитов, не от поворота камеры), световая база фиксирована
  направлением солнца, центр сферы привязывается к целому текселу этой сетки — тексели стоят
  в мире, пока камера бежит; глубина `near = 64`, `far = 2R + 64`.
  Кастеры мира с `AlphaTest` (`flora\leaf_wave`, `def_aref[_v]`, `models\model_aref`)
  рисуются отдельным пайплайном `shadow_world_alpha_pipeline` (`shaders/gwe/shadow_alpha.wgsl`:
  тот же VS, FS сэмплит базовую текстуру материала из group 1 = `world_texture_layout` и
  делает `discard` при `base.a < 0.5`, как `world.wgsl`), поэтому листва даёт тень по
  силуэту листьев, а не сплошные угловатые блобы. Opaque-батчи идут прежним
  `shadow_world_pipeline` без FS (лишней выборки текстуры нет), прозрачные
  (AlphaBlend/Additive) кастеры не рисуются.
  Скиннинг-кастеры NPC: по умолчанию материал opaque (`SkinnedMaterial { alpha_test: false }`,
  `Renderer::skinned_material()`), идут прежними depth-only пайплайнами
  `shadow_skin_pipeline` / `shadow_skin_batch_pipeline` (`shaders/gwe/shadow_skinned*.wgsl`,
  без FS — лишней выборки текстуры нет, кадр бит-в-бит как раньше). Флаг alpha-test
  (`SkinnedMaterial::alpha_test()`, `Renderer::set_skinned_material`; сбрасывается в `false`
  при каждом `set_skinned_mesh`) переключает кастеры (per-instance и пакетный путь) на
  `shadow_skin_alpha_pipeline` / `shadow_skin_batch_alpha_pipeline`
  (`shaders/gwe/shadow_alpha_skinned*.wgsl`): тот же skinning-VS и group 1
  (`skin_layout` / `skin_batch_storage_layout`), FS сэмплит альбедо-текстуру скиннинг-меша
  из group 2 (`skin_alpha_layout`: binding 0 текстура, 1 repeat-sampler; bind group
  создаётся один раз в `set_skinned_mesh`) и делает `discard` при `base.a < 0.5` (тот же
  порог, что у мира), поэтому вырезанные скиннинг-материалы (NPC-полосы с alpha-дырами)
  дают тень по силуэту, а не сплошной блоб. Draw calls/треугольники теневого прохода не
  меняются (`discard` во FS). Цветовой пасс скиннинга не меняется (`skinned*.wgsl` /
  `skinned_gbuffer*.wgsl` alpha-test не делают). Тест
  `alpha_test_skinned_casters_cast_cutout_shadows` (GPU, 128×72, forward и deferred):
  непрозрачная текстура с флагом даёт пиксель-в-пиксель тот же кадр, что depth-only;
  полностью прозрачная — 4935 пикселей тени убираются (порог >4 LSB), счётчики теневого
  прохода (60 draw calls / 680 tris) совпадают; legacy и пакетный пути идентичны.
2. **Scene** — один MRT-проход в HDR-цель вида (в legacy — LDR):
   * тест-сцена (`--test-scene` / без ассетов);
   * world opaque + alpha-test: material batches, `world_pipeline` (замена цвета) —
     base-текстура, alpha-test `discard`, detail-текстура (THM `detail_scale`, затухание
     по глубине), bump-нормаль (THM, encoding 1/2) через TBN из `dpdx/dpdy` (тангентов в
     уровне нет), lightmap `lmap#N_1` + hemi/статическая маска `lmap#N_2` (`g` — sun mask,
     `a` — occlusion), Blinn-Phong-спекул (`spec_weight`, gloss), экспоненциальный туман
     `mix(color, fog_color, 1-exp(-density*depth))`, PCF-тень;
   * скиннинг NPC: per-instance (`skin_pipeline`) и пакетный (`skinned_batch_pipeline`,
     storage-буфер инстансов и палитр);
   * прозрачные материалы мира: `world_blend_pipeline` (AlphaBlend) и
     `world_additive_pipeline` (Additive — `effects\glow`, `lightplanes`, `selflight`);
     alpha-blend-ветка `effects\water` идёт через `water_pipeline` (см. §6);
   * дождь (CPU-квады, см. §6) — после неба, чтобы far-plane треугольник неба не затирал
     штрихи;
   * **небо** — полноэкранный треугольник на дальней плоскости (`z=1`, depth LessEqual, без
     записи глубины), процедурный градиент или кубокарта/облака из погоды (§6).
3. **Composite** (только `Primary`, HDR) — тональный квад `Rgba16Float → LDR`: экспозиция и
   кривая тонмапа (`TONEMAP_QUAD_WGSL.tonemap_hdr`).
4. **UI** (если включён `--ui`/`--ui-lua`/`--ui-hud`/`--dialog`) — отдельный UI-пасс поверх.
5. **Present** — блит итогового изображения `Primary`.

Формула света world-шейдера (`shaders.rs`, `world_wgsl_for`):

* без lightmap: `albedo * (ambient + sun_color * sun_intensity * ndl * vis)`;
* с lightmap: `light = 2 * (lm.rgb + ambient * (0.6 + 0.4 * hm.a) + sun * hm.g)`,
  `sun = sun_color * sun_intensity * ndl * vis` (как `lmape.ps`/`combine_1.ps` X-Ray;
  `hm.g` — статическая маска солнца, `hm.a` — hemisphere occlusion; при отсутствии второй
  страницы биндится белая 1×1);
* спекул только при `spec_weight > 0`: `pow(ndh, gloss) * spec_weight * vis * sun_mask`,
  добавляется `0.85 * sun_color * sun_intensity`.

## 3. Deferred-lite (`--deferred`)

Включается флагом `--deferred` (`Renderer::set_deferred`), пайплайны и G-буферы создаются
один раз при включении; выключение возвращает картинку forward пиксель-в-пиксель
(проверяется тестом `deferred_matches_forward_and_toggle_restores_the_forward_image`).

### 3.1 G-буфер (на каждый вид)

| Цель | Формат | Содержимое | Байт/пиксель |
|---|---|---|---|
| `G0` | `Rgba8UnormSrgb` | albedo.rgb (sRGB-кодированные 8 бит) + `a = gloss/256` | 4 |
| `G1` | `Rgba16Float` | world-space нормаль после bump (xyz) + `.w` — множитель солнца (`1` без lmap, `2*hm.g` с lmap) | 8 |
| `G2` | `Rgba16Float` | статический свет (`ambient` без lmap; `2*(lm.rgb + ambient*(0.6+0.4*hm.a))` с lmap) + `.a = spec_weight * hm.g` | 8 |
| `Depth` | `Depth32Float` | глубина сцены (в GBuffer-пассе — attachment `Store`, в Sky/Transparent — read-only тест) | 4 |

Итого **24 байта/пиксель**: `G0 4 + G1 8 + G2 8 + Depth 4` (до 20C в `print_summary`
считалось 20 Б/пикс из-за ошибки в константе `GBUFFER_COLOR_BYTES_PER_PIXEL = 16`; исправлено
в 20C: `20 + 4`).

Память при 1280×720 (все три вида: 921 600 + 102 400 + 57 600 = 1 081 600 пикселей):

| Вид | Пикселей | G-buffer, МБ |
|---|---|---|
| `Primary` 1280×720 | 921 600 | 21.09 |
| `ScopeLens` 320×320 | 102 400 | 2.34 |
| `RearView` 320×180 | 57 600 | 1.32 |
| **Σ (3 вида)** | 1 081 600 | **24.76** |

Forward дополнительных целей не требует (HDR-цель `Rgba16Float` есть в обоих режимах).
Строка `print_summary`: `deferred: on | G-buffer 24.76 MB (G0 Rgba8UnormSrgb + G1/G2 Rgba16Float + Depth32Float, all views)`.

### 3.2 Порядок проходов вида

1. **Shadow** — без изменений (тот же CSM/PCF, что в forward).
2. **GBuffer** (`deffer`-вариант world/skinned/тест-сцены, MRT `G0+G1+G2+Depth`): только
   opaque и alpha-test (alpha-blend/additive пропускаются). В G-буфер пишутся base/detail →
   albedo, bump → нормаль, lmap/hemi → статический свет и множители. Никаких PCF-теней,
   спекула и тумана в G-буфере нет.
3. **Lighting** (`accum`-вариант, один полноэкранный треугольник): по `Depth` +
   `inv_view_proj` восстанавливается world-позиция, читаются `G0/G1/G2`, один раз на пиксель
   считаются CSM + PCF, солнечный член, статический свет, Blinn-Phong-спекул и туман; выход —
   в HDR (в legacy — сразу с тонмапом). Пиксели без геометрии (`depth >= 1`) получают
   `CLEAR_BG`, поэтому выключенное небо даёт тот же фон, что forward.
4. **Sky** — тот же sky-треугольник, но поверх lighting (`AttachmentLoad::Load` в HDR).
5. **Transparent** (forward) — alpha-blend/additive мира (включая воду) и дождь поверх
   готового HDR, с depth-test по глубине G-буфера (без записи глубины).
6. **Composite / UI / Present** (`Primary`) — как в forward.

Parity с forward (тесты и замеры 20C): mean abs diff 0.12–0.25 LSB, PSNR 48.7–55.5 dB,
пикселей с разницей >4 LSB — ≤0.25% (различия — порядок вычислений и квантование `G0`/`G2`,
`gloss` 8 бит).

### 3.3 Отличия от r3 X-Ray и что не перенесено

| Механизм X-Ray r3 | GWE |
|---|---|
| G-буфер `rt_Position A16B16G16R16F` + `rt_Normal` + `rt_Color`/`rt_Accumulator` | `G0/G1/G2 + Depth32Float`; позиция не хранится, восстанавливается из глубины |
| 3 каскада теней 20/40/160 (жёстко) | 2 каскада 2048², 120 м, lambda 0.8 (настраивается `--shadow-*`) |
| `combine_1` + `combine_2_aa/naa` (LDR MRT `low/high`, `rt_Generic_0/1`) | один HDR-пасс Lighting + один Composite-квад (тонмап в `Primary`) |
| тонмап `low = rgb*(1+rgb/1.7²)/(rgb+1)` + `tm_scale` из `rt_LUM_pool`/адаптации | кривая `Xray` в Composite (`--tonemap xray`) без адаптации; `r2_tonemap_*` зарезервированы |
| ССAO (HBAO/HDAO, half-res + blur, `ssao*`) | не перенесено |
| объёмные лучи/дым (`accum_volumetric*`, `r3_volumetric_smoke`) | не перенесено |
| min/max-SM (`create_minmax_sm`) | не перенесено |
| GI `accum_indirect`, `r2_gi` | не перенесено |
| динамические мокрые поверхности (`rain_apply_gloss/normal`, `rt_smap_rain`) | не перенесено |
| MSAA (`*_msaa`, `mark_msaa_edges`) | не используется (1 семпл), `*_nomsaa`-путь |
| bloom + luminance (`bloom_*`, `rt_LUM_*`), `r2_ls_bloom_threshold` | не перенесено |
| DOF (`depth_of_field`), distortion-пасс, грязь/маска/газ/`nightvision`, `img_corrections` | не перенесено |
| `rt_secondVP` и второй вьюпорт прицела | вид `ScopeLens` — отдельный вид со своим G-буфером |
| спекул по 3D LUT `s_material` 128×256×4 | упрощён до Blinn-Phong (`pow(ndh, gloss) * spec_weight`) |
| вода `water_soft`/`waterd`/distortion/пена/`.seq`-анимации | упрощённая вода (§6), soft/distort отложены |
| TSM, 3D-флюид (`fluid_*`), `lmape`-forward | не перенесено / LOD-архитектура своя |

## 4. Классификатор шейдеров GW (`gwe-render/src/shader_names.rs`)

`classify(name) -> GweShaderFamily` нормализует имя блендера из таблицы материалов уровня:
trim, нижний регистр, `/` → `\`, последний компонент пути; от `stem` отрезаются `%`-вариант и
декорации (`_msaa*`, `_nomsaa`, `_lod0..3`, `_minmax`, `_hq`/`-hq`, `_d`/`_db`/`-hq`, `_new`,
`_old`, `_d`, `_v`). Неизвестное/пустое имя → `Unknown` (без паники).

16 семейств: `deffer`, `accum`, `combine`, `water`, `flui`, `sky`, `ssao`, `gloss`, `hud`,
`effects`, `particle`, `rain`, `lmap`, `postprocess`, `stub`, `unknown`.
Пайплайн GWE есть (`is_supported()`) у `deffer`, `combine`, `lmap`, `sky`, `stub`; остальные
зарезервированы под будущие пассы (часть из них уже используется приложением напрямую:
`water` — шейдер воды, `rain` — штрихи дождя; см. §6).

Сбор имён (`gwe-assets-xray/src/shader_inventory.rs`): `ShaderInventory::from_level` читает
`fsL_SHADERS` файла `levels/<уровень>/level` (отдельной папки материалов в контенте нет).
`--report-shaders` печатает отчёт без GPU (`gwe-app/src/shader_report.rs`):

| Уровень | Записей таблицы | Именованных | Уникальных имён | `deffer` | `water` | `effects` | Покрыто пайплайном | Зарезервировано | `unknown` |
|---|---|---|---|---|---|---|---|---|---|
| `factory` | 1022 | 1021 | 17 | 1013 исп. / 13 имён | 1 / 1 | 7 / 3 | **1013 / 1021 (99.2%)** | 8 | **0** |
| `labx8` | 155 | 154 | 11 | 139 исп. / 5 имён | 1 / 1 | 14 / 5 | **139 / 154 (90.3%)** | 15 | **0** |

Пример вывода `--report-shaders` (`factory`):

```
shader report: level factory
  shader table: 1022 entries (1021 non-empty, 1021 named, 0 unnamed), 17 unique names, 1021 total uses
  families (pipeline: supported/reserved):
    deffer        1013 uses  13 names  Deferred base (deffer)  [supported]
    water            1 uses   1 names  Water surfaces (water)  [reserved]
    effects          7 uses   3 names  Effects: glow/wallmark/flare  [reserved]
  coverage: 1013/1021 uses (99.2%) in families with a GWE pipeline, 8 reserved, 0 unknown
```

## 5. Пресеты `--rpreset` и `--rspec` (`gwe-render/src/preset.rs`)

* `--rpreset <minimum|low|default|high|extreme|gw_competitive>` — читает
  `gamedata/configs/rspec_<name>.ltx`; если рядом есть `shaders_new_<name>.ltx`
  (`default`, `high`), он накладывается поверх (там `r2_sun_lumscale 2.5`,
  `r2_sun_lumscale_amb 1.0`, `ssfx_*`).
* `--rspec <путь>` — явный файл (`rspec_*.ltx`, `shaders_new_*.ltx`,
  `shaders_vanilla.ltx`); взаимоисключим с `--rpreset`.
* Формат `rspec` — безсекционный `key value`; синтаксис типизируется (`on/off` → bool,
  целое → i32, дробное → f32, прочее/кортежи → строка). Объединение 9 файлов —
  **87 уникальных ключей** (64 из `rspec_*`, 23 из `shaders_new_*`/`shaders_vanilla`).
* Вывод при загрузке: `preset: 83 key(s) from …, … | types: bool 19, i32 24, f32 15, string 25 | applied 6, reserved 77`
  и список `applied`-ключей с источником.

Применяются к рендеру 6 ключей (`APPLIED_KEYS`); явные CLI-флаги (`--shadows`,
`--shadow-distance`, `--shadow-pcf`, `--tonemap`) имеют приоритет:

| Ключ | Куда | Правило |
|---|---|---|
| `r2_sun` | `ShadowSettings.enabled` (`cfg.shadows`) | `on`/`off` |
| `r2_sun_far` | `ShadowSettings.max_distance` | clamp 1..=5000 |
| `r2_sun_quality` | `ShadowSettings.pcf_radius` | `st_opt_off/low`→0 (1×1), `st_opt_medium`→1 (3×3), `st_opt_high`→2 (5×5) |
| `r2_tonemap` | `TonemapSettings.mode` | `on`→`Xray` (кривая X-Ray, с 20C; до этого был `Reinhard`), `off`→`None` |
| `r2_sun_lumscale` | `Environment.sun_intensity *= x` | clamp 0..=8 (`1.0` без пресета — без изменений) |
| `r2_sun_lumscale_amb` | `Environment.ambient *= x` | clamp 0..=8 |

Остальные 77 ключей сохраняются в пресете и считаются (`reserved`): группа `accum/combine`
deferred-lite (`r2_sun_*` bias/scale/tsm/near/far-доп., `r2_gi`, `r2_exp_donttest_shad`,
`r2_volumetric_lights`, `r2_soft_water/particles`), SSAO (`r2_ssao*`), DOF/bloom
(`r2_dof*`, `r2_ls_bloom*`, `r2_ls_squality`), параметры тонмапа
(`r2_tonemap_adaptation/amount/lowlum/middlegray`), MSAA/тесселяция (`r3_msaa`,
`r4_enable_tessellation`), влажные поверхности/SSFX (`r3_dynamic_wet_surfaces`,
`r3_volumetric_smoke`, все `ssfx_*`), LOD/анизотропия/детали (`r__geometry_lod`,
`r__render_scale`, `r__supersample`, `r__tf_aniso`, `r2_tf_mipbias`, `r__detail_*`,
`r__dtex_range`, `r__wallmark_ttl`, `texture_lod`, `r__actor_shadow`), R1-наследие (`r1_*`),
звук/скелет (`snd_*`, `rs_*`), `ph_iterations`, `ai_use_torch_dynamic_lights`,
`r4_new_shader_support`.

### Сверка с ориентирами X-Ray (волна 20C)

Числовые ориентиры (конфиги `GlobalWar/gamedata/configs/rspec_*.ltx`, `shaders_new_*.ltx`,
`shaders_vanilla.ltx`; исходники `xray-16`):

* `r2_sun` — `off` во всех rspec GW, кроме `extreme` (`on`); `shaders_new_*` задают
  `r2_sun_lumscale 2.5`, `r2_sun_lumscale_amb 1.0`, `r2_sun_lumscale_hemi 1.1`
  (`shaders_vanilla`: 1/1/1). `Light_DB.cpp:273`: цвет солнца = `sun_color * lumscale`.
* `r2_sun_far 180`, `r2_sun_near 30`, `r2_sun_quality st_opt_medium`, `r2_sun_depth_*`
  bias 0.00007 / −0.00002; `r2_ssao st_opt_low/medium`, `r2_ls_bloom_threshold 1`,
  `r2_gi off`, `r3_msaa off`.
* `r2_tonemap on`, `r2_tonemap_adaptation 0.2`, `_amount 1`, `_lowlum 0.4`,
  `_middlegray 1.1`; кривая (`r3/common_functions.h:15-26`):
  `low = rgb * (1 + rgb / 1.7²) / (rgb + 1)`, `rgb *= tm_scale` (масштаб из адаптации
  яркости `rt_LUM_pool`), `high = rgb / 8`.
* Смешивание (`combine_1.ps`): `color = D * (L + hdiffuse) + spec`; статическое солнце
  `L += Ldynamic_color * sun_occ * plight_infinity(...)`; lmap-ветка GWE
  `2*(lm + amb*(0.6+0.4*hm.a) + sun*hm.g)` совпадает с формулой X-Ray.

Таблица кривых (входная линейная яркость → выход):

| x | X-Ray (`white 1.7`) | GWE Reinhard | GWE ACES | линейный clamp |
|---|---|---|---|---|
| 0.1 | 0.094 | 0.091 | 0.093 | 0.10 |
| 0.25 | 0.207 | 0.200 | 0.238 | 0.25 |
| 0.5 | 0.391 | 0.333 | 0.460 | 0.50 |
| 1.0 | 0.673 | 0.500 | 0.803 | 1.00 |
| 2.0 | 1.000 (1.128→clamp) | 0.667 | 0.973 | 1.00 |

**Что подтянуто в 20C:** `r2_tonemap on` в `--rpreset` переведён с generic Reinhard на
кривую X-Ray (`TonemapMode::Xray`, `--tonemap xray`; коды 0..3 в униформе). До/после на
`factory --play --shadows --weather weather_default_clear --rpreset high` (1280×720,
headless, `--fixed-time 1.0`):

| Вариант тонамапа | mean RGB | luma mean | median | p5 / p95 | clip >250 |
|---|---|---|---|---|---|
| Reinhard (до) | (53.5, 51.9, 51.1) | 52.16 | 43.86 | 29.50 / 117.85 | 0.000% |
| X-Ray кривая (после) | (61.1, 59.0, 57.9) | 59.35 | 47.00 | 30.78 / 152.84 | 0.000% |

Разница между вариантами: mean abs 7.18 LSB, PSNR 26.0 dB, 72.0% пикселей >2 LSB (из-за
нелинейной кривой). Прирост среднего +13.8% (в линейном свете — совпадает с разницей кривых
на 0.5–1.0); клиппинга нет у обоих.

**Оценка соответствия:** дефолтный кадр GWE (без пресета, `--weather weather_default_clear`,
`--play --shadows`) — luma mean 73.18, median 63.57, p5/p95 36.21/127.02, клиппинг >250 —
0.000%, <5 — 0.001% (нет ни пересвета, ни провала). Дефолтный `Environment` (sun 0.70,
ambient 0.30, без тонмапа) решено **не менять**: он даёт нейтральную экспозицию без клиппинга,
эталона X-Ray (RenderDoc-кадра) нет, а изменение сломало бы совместимость дефолтного вида.
`--rpreset high` после подтяжки даёт mean luma 59.35 (см. таблицу выше); оставшаяся разница с
дефолтом — из-за самого пресета (`r2_sun_far 180`: 75.7→62.0 luma mean при
`--shadow-distance 180` без пресета) и `r2_sun_lumscale 2.5` (солнце 1.75), а не из-за
кривой. Пресеты `low`/`extreme` (без `shaders_new_*`-оверлея: `r2_sun_lumscale 1`,
`_amb 0.5`) дают mean luma 36.96 — тоже без клиппинга.

## 6. Погода, небо, облака, вода, дождь

### 6.1 Погода (`sky.rs`, `Weather`)

`--weather <name>` читает `gamedata/configs/weathers/<name>.ltx`. Секция выбирается по часу:
`--weather-hour HH` (0..=23, по умолчанию 12 → `*_12`), иначе первая секция с ключами
погоды. Читаются ключи: `sky_color`, `sky_texture`, `sky_rotation`, `clouds_texture`,
`clouds_color` (4 или 5 чисел: rgb, w = прозрачность слоя, опциональный 5-й = множитель,
по умолчанию 1.0 — у `weather_surge.ltx` 4 значения; эффективный цвет
`rgb * 0.5 * multiplier`), `clouds_rotation` (по умолчанию = `sky_rotation`), `far_plane`
(лог/информ.), `fog_color`, `fog_density`, `fog_distance` (→ плотность тумана
`fog_density / fog_distance` в `Environment`), `sun_color`, `sun_dir` (`[высота, азимут]`,
`setHP`), `hemi_color` (информ.), `ambient` (только парсится), `rain_density` (clamp 0..1),
`rain_color`, `wind_velocity`, `wind_direction`, `water_intensity` (масштаб поглощения
воды режима `high`, дефолт 1.0; ключ есть только в `weather_arena`).

`Weather::apply_to_environment` меняет только `fog_color` (производный от `fog_color` цвет
горизонта) и `fog_density`; `sun_intensity`/`ambient` остаются дефолтными (умножаются
`--rpreset`). Нет файла/секции → предупреждение и дефолтное чистое небо.

### 6.2 Небо и облака

* Без `sky_texture` (или при отсутствии DDS) рисуется прежний процедурный градиент
  (`zenith_color → horizon_color` по `pow(dir.y, 0.55)`, полоса дымки, диск/ореол солнца по
  `sun_dir`/`sun_color`).
* С `sky_texture` (например `sky\sky_19_cube`): DDS-кубокарта раскладывается в атлас 3×2
  (`gwe_assets_xray::dds_cube_atlas`, BC1..BC5, порядок фейсов `+X -X +Y -Y +Z -Z`), в
  шейдере выбор фейса по направлению луча, `pow(cube, 2.2) * sky_color`, поворот
  `sky_rotation`, слияние с горизонтом/землёй.
* Кубокарта — без мипов: `dds_cube_atlas` отклоняет `mip_levels != 1` (в DDS у
  каждого фейса своя цепочка мипов, stride фейса был бы неверным → мусор вместо честной
  ошибки), вызывающий код пишет одну строку и остаётся на градиенте; все 20 текущих
  `sky_*_cube.dds` — 512² BC1 без мипов. Атлас 3×2 без gutter, поэтому `sky_cube_uv` вдвигает
  UV на полтексела внутрь ячейки (`clamp(fuv, 0.5/face_px, 1 − 0.5/face_px)`,
  `face_px = textureDimensions(sky_tex).x / 3`) — билинейные тапы не затекают в соседний фейс
  (швы неба и отражений воды).
* **11 из 27 имён `sky_texture` в контенте отсутствуют** (`sky_1_cube`, `sky_11_cube`,
  `sky_21_cube`, `sky_yantar_cube`, `sky_black`, `sky_{3,8,17,18,19,20,21}_dx9_cube`) — для
  них фолбэк на процедурный градиент и одна строка в логе
  (`weather sky: … missing — keeping the procedural gradient`).
* Облака (`clouds_texture`, `sky\sky_oblaka`, BC3 512²): купол-полусфера (масштаб
  `(10, 0.4, 10)`), два прокручиваемых слоя (`CLOUD_TILE0 0.7 / SPEED0 0.05·2`,
  `TILE1 2.8 / SPEED1 0.025·2` из `cloudconfig.h`), `alpha = clouds_alpha * dome.y^25 * sum.a`,
  цвет `mix(sky, clouds_color.rgb * sum.rgb, a)`. `--no-clouds` обнуляет `clouds_alpha` и не
  грузит текстуру.
* `--no-sky` отключает sky-пасс и uniform целиком.


### 6.2.1 Процедурные облака, ветер и тени

При `r_sky_clear 1` (по умолчанию) вместо рисунка погодного куба используется градиент.
Цвет зависит от тумана, оттенка неба и солнца. Так исчезают неподвижные облака, а вместе с ними
и прочие детали куба. Ночью звёзды и Луна рисуются отдельно. Для возврата исходной текстуры задайте `r_sky_clear 0`.
Профиль `legacy` всегда использует старый фон и `sky_oblaka`.
Команда `r_clouds_mode off` убирает процедурные слои и их тени.
В `auto` при `weather_default_clear` через просветы между небольшими кучевыми облаками видно солнце.
Часы погоды (`r_weather_hour`, при активном цикле — его текущее время) управляют цветом неба,
облаками, звёздами и освещением поверхностей. Параметры перечислены в [справочнике](cvars.md).
Для ясной ночи задайте `r_weather_hour 0`, для первой четверти — `r_moon_phase 0.25`.
Карта включает 51 яркую звезду из [Йельского каталога](https://vizier.cds.unistra.fr/viz-bin/VizieR?-source=V/50)
с координатами J2000, слабый фон воспроизводим. Яркость полосы Млечного Пути задаёт
`r_sky_milky_way`, силу мерцания звёзд задаёт `r_sky_twinkle`.
По умолчанию при `r_sky_day -1` сохраняются прежние суточные кривые, зимняя ориентация
звёзд и ручная фаза Луны. Значения 0–364 задают начальный день года от 1 января.
При включённом календаре используется местное солнечное время на широте 51,3°.
Сезонная модель приближённая, с круговыми орбитами и годом 365 дней.
`r_moon_phase` задаёт начальную фазу на 1 января. Лунный цикл длится 29,53059 суток
и продолжается при переходе через Новый год. Свет Луны зависит от высоты, фазы
и пропускания облаков. Уличный запечённый свет ночью приглушается отдельно от ламп.
Оттенок сумерек учитывает утро или вечер, облачность и дождь.
`r_sky_scattering` включает приближение однократного рассеяния Рэлея и Ми.
`r_sky_haze` меняет дымку у горизонта и вокруг Солнца. При нулевом рассеянии
остаётся прежний градиент. Вода отражает это же небо, облака, звёзды и Луну.

`r_weather_effect blowout` выбирает при запуске `fx_blowout_day` или `fx_blowout_night`.
Доступны также `weather_surge`, `weather_surge:sect_surge_day` и `full_fx_surge_day`.
Ключи читаются из `configs/environment/weather_effects` или `configs/weathers`. На время показа используется
авторское небо без процедурных слоёв, добавляются красное свечение неба и отражений, окраска света и тумана.
Подсветка нарастает к середине события, ночью она слабее.
Между соседними ключами одновременно смешиваются две текстуры неба и их отражения.
`r_surge_blend` задаёт долю интервала перехода. Ноль оставляет переключение в середине.
`r_surge_front` управляет красной волной, `r_surge_arcs` яркостью разрядов во время вспышек.
По окончании или команде `r_weather_effect off` восстанавливается обычная погода.
Это визуальный эффект, без игрового урона и сценария эвакуации.

**Пар на морозе.** Для проверки в режиме игрока задайте `g_seasons 1`, `g_temperature_override -15` и `r_cold_breath 1`. При нуле и положительной температуре, в лаборатории, в свободной камере и внешних видах пар скрывается. Интенсивность плавно растёт до −10 °C. Допустимы значения от 0 до 2, ноль отключает. Отдельное включение объёмного снега или льда не требуется.

Для головного убора и костюма значение `gwe_closed_face = true` в секции предмета скрывает выдох, `false` оставляет лицо открытым. Признак читается по изменению экипировки. Для старых предметов учитываются штатные маски и их варианты по визуалу, а у костюма явное `helmet_avaliable = false` считается встроенной защитой. Для открытого капюшона с запретом шлема укажите `gwe_closed_face = false`. Неизвестный головной убор без признака считается открытым. Когда нет подключённого инвентаря, используется открытое лицо. Паузу, снаряжение и мир обрабатывает клиент, дополнительных данных в слот не требуется.

**Лёд и край снежного покрова, 30.12.2026.** [Проверка этапа 49](../plans/visual-controls-49.md) и [CVar](cvars.md).

Для ускоренного опыта на открытом водоёме в автономном режиме без симуляции кампании задайте по очереди

```text
g_seasons 1
g_temperature_override -15
g_snow_initial 0
g_calendar_day_seconds 24
g_water_initial_c 4
g_ice_heat_exchange 1
g_water_freeze 1
r_ice_quality 2
```

Одни сутки здесь проходят за 24 секунды. В кампании водоём следует игровым часам.
Вода начинает с +4 °C. При −15 °C первые кристаллы появляются у кромки через 0,91 игрового часа, в средней полосе через 4,57 ч, в центре через 16,77 ч. Для образования заметной плёнки требуется дополнительное время.
Для оттепели установите `g_temperature_override 8`. На одном и том же водоёме можно остановить теплообмен через `g_ice_heat_exchange 0` и сравнить `r_ice_quality` 0, 1 и 2. Скрытие материала сохраняет состояние. Выключение `g_water_freeze` или смена `g_water_initial_c` сбрасывает его. Для обычной игры верните `g_calendar_day_seconds 0`, `g_temperature_override -80` и `g_ice_heat_exchange 1`.

Один уровень хранит три тепловых состояния. Их привязка к расстоянию от берега приближённая. Карта берега строится один раз по CFORM при наличии материалов `water` или `water_radiation`. Размер до 1024 × 1024, формат R8, без обновлений каждый кадр. Карта готова и при выключенной опции. При отсутствии разметки используется средняя полоса. Нужны внешние `water_high.wgsl`, `water_xray.wgsl` и `water_ice.wgsl` из `gamedata/shaders/gwe`. Глубина цвета и микротрещины меняются с толщиной. Профиль 1 пропускает расчёт трещин. Замёрзшие участки гасят волны, в режиме high пропускают трассировку отражений. Оба режима сохраняют отражение неба.

Строка `climate:` содержит температуру верхнего слоя, толщину в сантиметрах и эталонную долю покрытия `ice_ref_*` в трёх точках при среднем шуме. Для площади всего водоёма этот показатель неприменим. Строка `ice draw:` показывает переданные рендеру величины. Под землёй обмен теплом приостанавливается. Слот сохраняет энергию, включая незавершённое охлаждение или таяние. [Этап 50](../plans/visual-controls-50.md) добавил опору, повреждения и слой снега.

**Сезонная растительность и лёд.** Перед загрузкой уровня для локальной игры включите

```text
g_seasons 1
g_water_freeze 1
g_ice_support 1
r_ice_quality 2
r_ice_snow 1
r_season_foliage 1
r_season_foliage_strength 1
```

Начинайте с `g_ice_min_cm 5`, `g_ice_load_kg 80` и `g_ice_break_radius 1.15`. Это параметры игрового баланса. Верхний слой воды должен успеть остыть. Положительная толщина ещё не гарантирует опору. Приземление и продолжительная нагрузка разрушают пограничный лёд. Мороз постепенно закрывает полынью. В режиме с опорой даже при `r_ice_quality 0` виден простой материал. При отключённой опоре можно скрыть лёд полностью.

Для проверки листвы задайте `g_calendar_start_day` до начала новой игры. Сравните 15, 106, 197 и 289 для зимы, весны, лета и осени. Листва реагирует на календарь на открытых уровнях. Для слоя на льду используется тот же запас снега, что на грунте. Вода под мостом остаётся открытой от снега. [Галерея и замеры](file:///D:/Games/gwe-targets/visual-acceptance/stage50/compare.html).

**Плавание и нагрузка на лёд.** [Проверка этапа 51](../plans/visual-controls-51.md). Для одиночной игры с `--play` до загрузки уровня можно добавить к настройкам выше

```text
g_water_fast 1
g_ice_npc 1
g_ice_npc_kg 80
g_ice_npc_budget 64
g_ice_props 1
g_ice_prop_scale 1
g_swim 1
g_swim_depth 1.2
g_swim_speed 2.1
g_swim_vertical 1.4
```

Плавание по умолчанию выключено. Для открытой воды достаточно `g_swim 1`. При движении вперёд наклоните взгляд вниз для погружения или вверх для подъёма. Действие прыжка поднимает к поверхности, на мелководье возвращается ходьба. На контрольном участке под мостом `factory` глубина около 1,02 м. Сравните `g_swim_depth 1.2` и `g_swim_depth 0.8`. Начальная глубина задаётся в метрах, скорости в м/с.

Для проломов нужны сезонное замерзание и опора на лёд. Запускайте `--sim` для NPC и `--moving-prop interactive` для поддерживаемых физических предметов. `g_ice_npc_budget` ограничивает число новых проверяемых слотов за тик, уже начавшиеся падения продолжаются отдельно. Множитель `g_ice_prop_scale` меняет нагрузку на лёд без изменения массы тела в Rapier. `g_water_fast` выбирает при загрузке ускорение для статического дна и отдельной поверхности воды. При наличии дополнительных физических тел применяется общий путь. Настройки и ограничения перечислены в [справочнике](cvars.md).

**Выход NPC, течение и звуки плавания.** [Проверка этапа 53](../plans/visual-controls-53.md). При включённом плавании NPC и нагрузке на лёд `g_ice_npc_exit 1` разрешает искать выход. Продолжительность задаёт `g_ice_npc_exit_time` в секундах, горизонтальный радиус поиска задаёт `g_ice_npc_exit_reach` в метрах. Стартовые значения составляют 0,8 с и 1,5 м.

Для проверки сноса задайте `g_water_current_x 1` и `g_water_current_z 0`. Направление задаётся в мировых осях, единицы измерения — м/с. Оба нуля отключают течение. Включите до загрузки уровня необходимые механики — `g_swim 1`, `g_swim_npc 1`, `g_buoyancy 1`. Для звуков плавания используются `g_swim_sound 1` и `g_swim_sound_volume 1`. Полный список диапазонов приведён в [справочнике](cvars.md).

**Плавание NPC, выход из полыньи и плавучесть.** [Проверка этапа 52](../plans/visual-controls-52.md) и [сравнение кадров](file:///D:/Games/gwe-targets/visual-acceptance/stage52/compare.html). Для одиночной игры с `--play` добавьте перед загрузкой уровня нужные строки. Здесь включены оба новых режима и приведены исходные значения регуляторов.

```text
g_swim_npc 1
g_swim_npc_depth 1.2
g_swim_npc_speed 1.6
g_swim_npc_vertical 1.4
g_ice_exit 1
g_ice_exit_time 0.65
g_ice_exit_reach 1.15
g_buoyancy 1
g_buoyancy_density 1
g_buoyancy_drag 3
g_buoyancy_angular_drag 2
```

- Для открытой воды `g_swim_npc` и `g_buoyancy` независимы от сезонов и плавания игрока. Оба по умолчанию выключены. Нужны соответственно `--sim` и динамические предметы, например `--moving-prop interactive`. Бюджет новых проверок задаёт `g_ice_npc_budget`. Порог глубины и обе скорости относятся к NPC. На мелкой воде под мостом можно сравнить пороги 0,8 и 1,2 м.
- Для выхода игрока нужны `g_seasons 1`, `g_water_freeze 1`, `g_ice_support 1`, `g_swim 1` и прочная кромка в пределах досягаемости. Двигайтесь к кромке и нажмите назначенное действие прыжка. Его можно удерживать, пока ищется опора. Сохраняйте направление до конца подъёма. Для отмены отпустите направление или поверните назад. Параметр `g_ice_exit` по умолчанию включён.
- Плавучесть вычисляется по объёму погружённой части повёрнутого кубоида и массе предмета. Увеличение `g_buoyancy_density` повышает осадку, `g_ice_prop_scale` отдельно меняет нагрузку на лёд. Двери и неподвижная геометрия исключены.

На базовой модели NPC настройка `r_npc_face_material 1` включает отдельную текстуру лица. Поставьте `0` до запуска для сравнения с прежним общим материалом. При нехватке бюджета на второй материал движок сохраняет целую исходную модель.

**Объёмный снег, 30.12.2026.** [Проверка этапа 48](../plans/visual-controls-48.md) и [справочник CVar](cvars.md).

Для проверки на `factory` задайте в консоли по одной команде на строку.

```text
g_seasons 1
g_temperature_override -5
g_snow_initial 22
r_snow_quality 2
r_snow_mesh 2
r_snow_mesh_height 1
r_snow_mesh_tracks 1
r_snow_mesh_budget_kib 192
```

Команда `g_snow_initial` при изменении сбрасывает накопленный слой. Для сравнения
в текущей игре достаточно менять `r_snow_mesh`, сохранив прежние осадки и историю.
Профиль 0 оставляет обычное покрытие, 1 ставит вершины через 12,5 см,
2 дополнительно уточняет центр до 3,125 см. Оба профиля работают в основном
виде forward и deferred. Угол обзора, высота камеры, сопротивление движению
и масса снега от этих настроек не зависят. Для отдельной проверки рисунка
подошвы используйте `r_snow_mesh_tracks 0`. Команда `r_snow_tracks 0` убирает
и рисунок, и примятие. `r_snow_mesh_height 0` отключает геометрию.

На открытом уровне с маской осадков индекс `SnowField` строится при загрузке,
в том числе для профиля 0, чтобы переключение работало в игре. Внутри окна
16 × 16 м вершины опираются на верхние статические треугольники. Перекрытия,
вода и обрывы ограничивают сетку. При движении камеры меняются только
недостающие образцы высот. Рабочий поток готовит следующее окно, старое
видно до его замены. Первая подготовка синхронная. Дальнейшие сдвиги обновляют второй комплект буферов порциями.
Параметр `r_snow_mesh_budget_kib` ограничивает объём передачи на кадр после первой загрузки. Допустимы 0 для снятия лимита и 1–1024 КиБ с нижней границей 32 КиБ. По умолчанию действует 192 КиБ. У края участка и возле пропусков высота снега плавно снижается. Шаг не вызывает сдвига
и не требует новой сетки. Последний компонент второй четвёрки каждого
контакта хранит глубину в метрах с округлением до миллиметра.

Нужны внешние `snow_mesh.wgsl`, `snow_mesh_gbuffer.wgsl`,
`snow_mesh_surface.wgsl` и существующий `snow_tracks.wgsl` в
`gamedata/shaders/gwe`. Глубина поступает в буфер основного вида.
Сетка получает освещение и тени. В RT, картах теней и вторичных
видах остаётся исходная геометрия. Под землёй и при нулевой массе
отрисовки нет. Диагностика в конце headless-прогона — строка
`snow mesh` и зоны `render/snow_mesh`, `render/snow_support`,
`render/snow_shift_first`, `render/snow_shift_worker`, `render/snow_upload`.

**Следы игрока и NPC, 30.12.2026.** [Сценарии и ограничения](../plans/visual-controls-47.md).
CPU хранит до `g_snow_history` контактов по картам. Поиск под ногой учитывает
соседние ячейки размером 4 м и разницу высот до 18 см. Под водой, под крышей
и в подземной локации новые отпечатки не создаются. При наличии более 64 следов
отбор учитывает положение основной камеры и обновляется при смещении от 0,5 м
или изменении следов. Совпадающий набор с той же силой отпечатков повторно
не загружается. Объём буфера и число проверок пикселя не изменились.

**Следы в снегу, 30.12.2026.** [Снимки, звук, настройки и замеры](../plans/visual-controls-46.md).
Бит 18 в `env.rain_dynamic.w` включает выборку следов на непрозрачных
заснеженных поверхностях вблизи камеры. Материал мира в forward и deferred
использует один общий uniform на 3072 байта, группа 1, привязка 11.
Первые 1024 байта хранят 16 × 16 ячеек по 1 м с четырьмя индексами.
Остаток содержит 64 пары vec4 с центром, силой, ориентацией и стороной стопы.
Проверка трёх координат отсекает коллизии сетки и другие этажи.
При нулевой силе или пустом списке остаётся обычное покрытие.
Директива `// @gwe-v2 #include` подключает расширение через штатный
загрузчик WGSL. Сборки со старой схемой привязок видят комментарий.

**Климат и снег, 30.12.2026.** [Снимки и замеры](../plans/visual-controls-45.md).
`g_seasons 1` включает календарь, температуру и фазу осадков. Дождь и снег делят
бюджет частиц, мокрый материал и круги на воде используют жидкую часть.
`r_snow_quality` задаёт слой на существующей геометрии, `r_snow_particles` ограничивает
снежинки. Уровни с листвой получают вторую плоскость R32Float под картой дождя.
Знак четвёртой компоненты `rain_cover_grid` отмечает двойную высоту атласа.
Первая плоскость сохраняет верхнюю границу для дождя. Вторая исключает листву
и сохраняет сплошную крышу под ней. Для `leaf_wave` используется `material.params2.w`.
В `env.rain_dynamic.zw` лежат видимая глубина в сантиметрах и целое число,
где биты 0–1 задают качество, 2–9 и 10–17 кодируют `r_snow_canopy` и
`r_snow_foliage` в UNORM8. Оба режима рендера используют один расчёт материала.

**Погода и тени вставки, 30.12.2026.** [Покадровое сравнение и профиль боя](../plans/visual-controls-44.md).

При `r_weather_dynamic 1` и автоматическом профиле `r_cloud_weather_blend 1`
меняет слои облаков, их цвет и тени в такт освещению и осадкам. Время перехода
задаёт `r_weather_dynamic_blend` в секундах. Слои дождя и грозы используют
общие каналы шума, поэтому их параметры можно интерполировать напрямую.
Разные поля шума сохраняют собственную проекцию и меняют непрозрачность.
При нехватке слоёв замена происходит при нулевом весе. Сохраняются фильтры
высоты и типа, лимиты качества и выбор профиля вручную. При значении 0 профиль
переключается целиком в конце перехода. Ключ текстур не зависит от фазы облаков.

`r_shadow_share_views 1` позволяет диагностической вставке ScopeLens читать
карты теней основной камеры того же кадра. Обе камеры должны совпадать по
положению, направлению, вертикали, ближней и дальней плоскостям и маске слоёв.
Конус вставки должен помещаться в основной вид по обеим осям. Сначала GPU
рисует каскады, затем вставку, затем основную сцену с готовой вставкой.
При 0 у вставки свои каскады, что полезно при сильном увеличении. Режим
одной камеры, штатная оптика оружия и задний вид работают как раньше.
Обе новые настройки применяются без перезапуска и по умолчанию включены.

**Остановка при 30 FPS и дождь, 30.12.2026.** [Снимки и замеры](../plans/visual-controls-43.md).
При включённых `r_cloud_temporal`, `r_cloud_rejection` и `r_cloud_time_response`
параметр `r_cloud_stop_stability` (0–1, по умолчанию 1) регулирует первую выборку
после остановки камеры. Поправка растёт от нуля при шаге 1,1 до полной при шаге 2
в единицах 1/60 с. При полной коррекции вес истории на первом неподвижном кадре
составляет до 0,84 перед проверкой смещения, видимости и смены ветра. Таймер
восстановления остаётся прежним. Значение 0 возвращает поведение этапа 42.

При `r_rain_share_views 1` (по умолчанию) вид использует буфер вершин полос дождя
другого вида, если позиции глаз точно совпадают в этом кадре. Поворот и FOV
не входят в расчёт вершин. Матрицы проекции и проверка укрытия сохраняются
для каждого вида. На платформах little-endian загрузка идёт прямо из массива
вершин без промежуточного копирования. При 0 каждая камера строит и загружает
свои данные с явным преобразованием в байты. Зона `render/rain_vertices` охватывает
все виды за кадр с осадками, число вызовов `render/rain_view_upload` показывает,
сколько раз создавались и загружались вершины. В подземелье эти зоны не вызываются.

**Переменный FPS и ветер, 30.12.2026.** [Проверка двух карт](../plans/visual-controls-42.md).
Управление через `r_cloud_time_response` от 0 до 1, по умолчанию 1. Действует
при включённых `r_cloud_temporal` и `r_cloud_rejection`. При 1 и полной коррекции
пороги движения и длительность восстановления зависят от интервала визуальных кадров.
Шаг ограничен диапазоном 0,25–4 интервала по 1/60 с. Восстановление занимает около
133 мс в пределах этого диапазона. На коротких кадрах увеличивается вес истории.
При остановленных часах сохраняется исходная последовательность выборок.
Плавное изменение ветра учитывается поворотом предыдущей проекции и поправкой
на сдвиг слоёв. В кадре смены ветра вес истории дополнительно умножается
на 0,75, чтобы ограничить запаздывание мелких деталей. При повороте более 2,5° за кадр или сдвиге более 24 м при смене
ветра история сбрасывается. При 0 смена ветра всегда сбрасывает историю.

Для повторения интервалов нужны `--headless --fixed-time 1 --visual-fps 120,30,120,60`.
Можно задать от 1 до 64 частот в пределах 1–1000 Гц. Кадр 1 использует начальное
время. Движение `--camera-sweep` интерполируется по прошедшим секундам.
`--wind-sweep 8,359,20,1,1.4` меняет скорость с 8 до 20 м/с и направление
с 359° до 1° за 1,4 с по короткой дуге. Частота симуляции и фактическая скорость
вывода остаются независимыми от заданных интервалов.

**Освещение NPC.** При `--floor-probes` и `r_floor_probe_cache 1` (по умолчанию)
пакетная отрисовка хранит до 1024 точных результатов выборки в текущем мире.
Ключ включает позицию XYZ и эффективный солнечный свет. Цвет экземпляра применяется
отдельно. При загрузке нового мира кэш создаётся заново по первому запросу.
При `0` запрос всегда вычисляется напрямую. Сравнивайте p95 зон `frame` и
`render/skinned_batch_pack`.

**Остановка камеры при 60 FPS, 30.12.2026.** [Покадровое сравнение](../plans/visual-controls-41.md).
При `r_cloud_temporal 1` и `r_cloud_rejection 1` вес истории на первом неподвижном
кадре равен 0,78. Затем он плавно растёт до 0,84 за восемь кадров. Шейдер временно
ограничивает отбрасывание истории на неподвижных кромках. При неподвижной сцене
первая новая фаза вносит 22%. При движении облаков порог уменьшается со смещением
проекции и не удерживает открывшееся небо. Для этого используется четвёртая компонента
`sample_phase`. Дополнительные текстуры и проходы не нужны. Интенсивность задаёт
`r_cloud_rejection`. Восстановление начинается после перемещения камеры
на 2 см либо поворота или смены FOV на 0,1° за один кадр. Мелкое дрожание и один
лишь ветер его не запускают. При полностью неподвижной камере и остановившемся
переносе облаков после движения шейдер читает точно тот же пиксель истории.
Это исключает накопление ошибок перепроекции. При разрыве истории счётчик сбрасывается.

**Параллельная запись команд камер.** При `r_encode_primary_inline 1` основной вид
записывается на вызывающем потоке, пока выделенный пул записывает остальные виды.
Это сокращает ожидание запуска самой длинной задачи. Порядок отправки команд на GPU,
интервалы камер и ограничения пула сохраняются. Режим требует параллельной записи,
активного основного вида, хотя бы одного дополнительного, достаточного числа рабочих
потоков и от 700 вызовов отрисовки на предыдущем кадре. Иначе действует штатный путь.
Начальное значение `0`. Переключение само по себе не сбрасывает историю RT и бюджет лучей.
Сравнивайте p95 зон `frame` и `render/parallel_views` при сопоставимой нагрузке CPU.

**Дождь и движение облаков, 30.12.2026.** [Пять регуляторов и методика сравнения](../plans/visual-controls-39.md).
Все пять работают в диапазоне от 0 до 1, по умолчанию выключены.

* `r_rain_dynamic_cover` дополняет статическую маску укрытий. После обновления физики
  в список попадают до восьми ближайших ориентированных параллелепипедов в пределах
  32 м от камеры. Дистанция считается до поверхности. Шейдер проверяет направление
  против дождя, в том числе при наклоне. Форма повторяет коллайдер приблизительно.
* `r_cloud_rejection` снижает вес истории по смещению видимых слоёв, учитывая
  непрозрачность и обратную глубину. Нужна активная `r_cloud_temporal` для кучевых
  облаков. Дополнительных целей рендера нет. Для воспроизведения проезда
  используйте `--camera 120,47,62,109.4,16 --camera-sweep 12,32,175,47,62,137.4,16`.
  Два первых числа задают кадры начала и конца движения, остальные задают конечную позу.

**Атмосфера и поверхность, 30.12.2026.** [Сценарии, профили и измерения](../plans/visual-controls-38.md)
дополняют [справочник CVar](cvars.md). Все 19 регуляторов принимают значения от 0 до 1
и по умолчанию равны нулю. Настройки применяются к текущему рендеру без перезапуска.

* `r_sky_lut` смешивает процедурное дневное небо с результатом интегрирования оптической
  толщины. 24 направления от горизонта до зенита, по 24 шага, три RGB-вектора на направление.
  Солнце и аэрозоль задают ключ таблицы. Поворот камеры, фонарь или изменение влажности
  при прежних входах используют готовую таблицу. `r_sky_multiscatter` добавляет приближённое
  многократное рассеяние при активной таблице. Ночное и авторское небо сохраняют свои режимы.
* `r_aerial_perspective` окрашивает удалённые поверхности с учётом горизонта.
  `r_fog_volume` меняет оптическую толщину вдоль луча с учётом высоты и положения в мире.
  Это аналитическая модель без воксельной сетки и отдельных карт теней для тумана.
* `r_cloud_structure` смешивает три наклонных сечения шума Worley и FBM. `r_cloud_scatter`
  регулирует подсветку и рассеяние в облаке. Для сравнения используйте `r_clouds_quality high`,
  `r_cloud_relief 1`, `r_cloud_volume 1` и профиль с кучевым слоем.
* При `r_cloud_temporal > 0` в этом режиме основной вид вычисляет объём в половинном
  разрешении по каждой оси. Два буфера RGBA16F занимают 7,91 МиБ при 1920 × 1080.
  В луче 10 шагов, фаза повторяется через 8 кадров. Вес предыдущего кадра ограничен
  величиной 0,84 × настройка. Перенос учитывает движение камеры и ветер одного слоя.
  Скачок камеры, времени, смена параметров или размеров сбрасывают историю.
  Вспомогательные виды не читают историю главной камеры.
* `r_terrain_stochastic` смешивает три смещённых участка карты детализации с явными
  производными для выбора mip. Базовые UV и запечённое освещение сохраняются.
  `r_terrain_relief` усиливает мелкие нормали вблизи. Разрешение исходных DDS не меняется.
* Для мокрых поверхностей нужен `r_weather_visual 1`. `r_wet_patches` распределяет воду
  по уклону и фактуре. `r_rain_slant` смещает проверку статических укрытий по ветру,
  `r_rain_splashes` добавляет ближние брызги на открытых участках при дожде.
  При `r_weather_wet -1` и спаде влажности `r_wet_drying` ускоряет высыхание вплоть
  до четырёх раз на солнце и ветру. Ручная влажность и скорость накопления сохраняются.

См. [проверку движения тени, воды и отдельных настроек](../plans/visual-controls-37.md)
и [первое сравнение неба](../plans/visual-controls-36.md).

`clouds.rs` создаёт текстуру шума и задаёт настройки, `clouds_profile.rs` хранит профили высот,
параметры ветра и CPU-модель тени без конвекции. Внешние шейдеры `clouds_common.wgsl`, `cloud_sky_functions.wgsl`
и `cloud_shadow.wgsl` используют одно поле плотности в мировых координатах.
Для каждого вида выделено 256 байт. Сортировка трёх слоёв при передаче на GPU обходится без
выделения памяти в куче. Основная стоимость приходится на видимое небо и тени на поверхности.

**Шум.** Процедурная тайлящаяся текстура 256×256 RGBA8 (256 КБ), генерируется детерминированно
в Rust при старте (`cloud_noise_texture`, splitmix64 → value/FBM + Worley): `R` — выпуклые
«купола» кучевых (Worley F1), `G` — гладкий FBM, `B` — мелкий высокочастотный FBM, `A` —
ridged-полосы для перистых. Загрузка в RHI одна (`sky-clouds-noise`), мипы не нужны (в шейдере
`textureSampleLevel(..., 0.0)`). Тесты: детерминизм, диапазон каналов, отсутствие шва на стыке
тайла (сравнение крайних строк/столбцов) и wrap билинейной выборки CPU.

**Профили по погоде** (`CloudProfiles::for_weather`, план §1.3):

| Профиль | Погода / триггер | Слои (высота, м) | Форма / покрытие | Тени на земле |
|---|---|---|---|---|
| `clear` | `weather_default_clear` (или `clouds_alpha ≤ 0.25`) | низкий слой 1300 до конвекции | кучевые, параметр покрытия 0.30, непрозрачность 0.81 | до 0.78 × 0.81 прямого света при обычной непрозрачности |
| `cirrus` | `--clouds cirrus` | high 8800 | полосы/пряди, покрытие ~45 %, полупрозрачные | 0.06, широкий порог |
| `altocumulus` | `clouds_alpha ≥ 0.5` у прочих погод | mid 4200 + high 8800 | «барашки» (`R`), покрытие ~40 % | 0.20, мягкие |
| `cumulus` | `weather_default` (и `default`-погоды) | low 1500 + high 8800 | кучевые с неровным краем, параметр покрытия 0.42 | до 0.45 |
| `mixed` | `--clouds mixed` | 1500 + 4200 + 8800 | кучевые, высококучевые и перистые. При `low` пропускается средний слой | суммарно до 0.45 |
| `stratus` | `weather_default_pasmurno` (`pasmurno`/`overcast`/`clouds_alpha ≥ 0.82`) | low 1050 | ровная пелена (`G`), покрытие ~95 % | 0.20, мягкие, 2 тапа |
| `nimbus` | `weather_default_rain` (`rain`/`rain_density ≥ 0.5`) | mid 3000 + low 950 | плотная тёмная масса, покрытие 96–100 % | 0.22·(1−0.75·storm), мягкие, 2 тапа |
| `storm` | `weather_default_groza` (`groza`/`storm`/`surge`) | mid 3200 + low 1000 | циклон: swirl-закрутка вокруг дрейфующего центра + спиральные полосы, покрытие 100 % | 0.18·(1−0.75·0.8), мягкие, 2 тапа |

**Движение.** Ветер берётся из погоды. Скорость слоя равна скорости переноса облаков
(`0.35 × wind_velocity` с ограничением от 1,5 до 24 м/с, в штиль используется 5 м/с),
умноженной на `r_cloud_speed` и коэффициент слоя. У трёх слоёв `mixed` снизу вверх
коэффициенты равны 1, 0,7 и 0,45. Мелкие детали меняются медленнее общего переноса.
При `r_cloud_speed 0` замирают и форма, и положение. Положение рассчитывается по времени
`Renderer::set_time`. Для повторяемых кадров используется `--fixed-time` в секундах.

**Форма и свет.** При `r_cloud_relief 1` (по умолчанию) края кучевых облаков формируются из
нескольких масштабов FBM и ячеистого шума Worley. Нижние слои перекрывают верхние.
Быстрый режим оценивает освещённость по соседней колонке в сторону солнца. При
`r_cloud_volume 1` и `r_clouds_quality high` луч камеры проходит до 16 сечений по высоте.
Без конвекции толщина слоя составляет 490 м для кучевых и 245 м для высококучевых.
При малом угле к горизонту длина шага в плоскости слоя плавно ограничивается, чтобы между
сечениями не появлялись полосы.
Порог плотности растёт квадратично с высотой. Интерполяция срезов шума разбивает гладкий
контур, у основания и на вершине плотность плавно стремится к нулю. Через каждое сечение
проходит доля света `T = exp(−τ)`, где оптическая толщина зависит от плотности и длины шага.
Две дополнительные пробы к солнцу оценивают самозатенение. При непрозрачности от 0,995
цикл завершается. Это визуальная модель с заданным ветром и приближённым рассеянием.
Яркость `r_cloud_brightness` можно менять отдельно от `r_cloud_opacity`. Оттенок солнца
утром и вечером сохраняется. `r_cloud_relief 0` возвращает прежние плоские слои.

**Конвекция.** При `r_cloud_physics 1` и `r_cloud_relief 1` локальная относительная влажность
`r_cloud_humidity` задаёт основание нижнего слоя. В модели используется оценка
`H = clamp(−ln(RH)/(0.065 × 0.008), 420, 2650)` в метрах. Коэффициенты аппроксимируют
изменение давления насыщенного пара и разность вертикальных градиентов температуры
и точки росы. Параметр не влияет на мокроту материалов. Солнечный нагрев зависит от
высоты и интенсивности видимого солнца. Его произведение на `r_cloud_updraft` и коэффициент
влажности определяет толщину нижнего слоя от 160 до 1420 м. Для высококучевых используется
половина этой толщины при постоянной средней высоте. В объёме срезы шума поднимаются,
ветер сдвигает вершины, подсушивание ослабляет верхнюю границу, вторичное рассеяние
смягчает затенение. Модель не рассчитывает динамику атмосферы на сетке.

**Тени.** Из каждой точки поверхности шейдер проводит луч к солнцу и на высоте каждого
слоя вычисляет ту же крупномасштабную плотность с учётом времени, ветра и вращения циклона.
Пропускание слоёв перемножается. Средний и верхний слои могут затенять просветы в нижнем.
В режиме `high` это две выборки шума на слой, в `low` одна. Тень использует проекцию
слоя по средней высоте и не повторяет мелкие детали объёмной интеграции.
В рельефном режиме тень и отражение следуют положению солнечного диска в небе.
Ограничение силы тени применяется один раз, с плавным ослаблением в сумерках.
Тени затрагивают прямой солнечный или лунный свет. Лампы и фонарь освещают сцену независимо.
Для отключения используйте `r_cloud_shadow 0`, для регулировки силы `r_cloud_shadow_strength`.
При ясной погоде `r_cloud_cell_scale 0.62` задаёт масштаб кучевых облаков на небе,
в воде и на земле. `r_cloud_shadow_edge 0.58` задаёт ширину полутени. Единица в обоих
параметрах восстанавливает старые размеры и мягкость. В режиме `r_cloud_shadow_debug 1`
оранжевый цвет показывает ослабление прямого света на поверхности. Для игры верните 0.
В рельефном режиме `r_cloud_moon_shadow 1` добавляет к общему ослаблению лунного света
движущуюся проекцию слоёв в направлении Луны.

Для полосы повышенной облачности включите `r_cloud_front 1`. По умолчанию она выключена.
`r_cloud_front_width` задаёт полуширину в метрах (1500), `r_cloud_front_offset` начальное
смещение по ветру (0), `r_cloud_front_speed` множитель скорости (1). Шаг повторения равен
четырём полуширинам. При нулевой скорости фронта ветер продолжает перемещать облака
внутри полосы. `r_cloud_speed 0` останавливает оба движения.
При нулевой плотности, прозрачном слое или отсутствии солнца дополнительная тень исчезает.

**Настройки (`CloudSettings`, план §1.9)** — настраиваемая подсистема, не «погода STALKER»:
`enabled`, `preset` (`stalker` по умолчанию, `cinematic` — слои/октавы на максимум и медленнее,
`rts` — только разреженные высокие перистые: `density_scale 0.3`, `opacity_scale 0.35`,
`shadow_strength_scale 0`, `max_layers 1`, `min_altitude 6000`, `types = cirrus`, `quality low`;
`clear-to-high` — только высокие/средние), `density_scale`, `opacity_scale`,
`shadow_strength_scale`, `speed_scale`, `scale`, `min_altitude`, `max_layers`, `types`
(битовая маска `cirrus|altocumulus|cumulus|stratus|nimbus|cyclone`), `quality` (`low` — 1 октава
и ≤ 2 слоёв, `high` — 2 октавы и до 3 слоёв), `horizon_fade`, `mode` (`auto|off|legacy|профиль`).
Приоритет источников: **код игры > `appdata/gwe_clouds.ltx` > CLI > `auto` (погода)**
(`resolve_clouds`). LTX читается из `<root>/appdata/gwe_clouds.ltx` (секция `[clouds]`: те же
ключи; неизвестные ключи игнорируются, битое значение — `warn` и файл игнорируется).
`effective_profile` применяет `min_altitude`/`max_layers`/`types`/`quality` и обнуляет тени,
если слоёв нет или `shadow_strength_scale = 0`.

**Униформа облаков.** `CloudUniform` занимает 16 векторов `vec4` (256 байт на вид).
За `params`, `shape`, `wind`, `tint`, `shadow` следуют три слоя по три вектора и два
вектора `footprint` и `front` для управления тенью и погодным фронтом. Данные передаются
в `encode_view`. Небо использует группу 0, привязку 6. Для теней это группа 2 в `world`
и 1 в `lighting`, привязки 5/6/7 для параметров, шума и сэмплера. В режиме `legacy`
привязка 4 неба указывает на `sky_oblaka`, в процедурном режиме на текстуру шума.
Когда старые пороги не нужны, `shadow.yzw` хранит вектор к солнцу длиной `2 + интенсивность`.
В режиме конвекции отрицательный `dens.w` хранит толщину слоя, положительный задаёт вращение циклона.

**Архивные замеры до изменения облаков (factory, 1280×720, forward, RTX 5070)**: GPU-пасс `Primary Scene` (небо рисуется в нём
же, отдельного пасса нет) `--profile metrics`, 120 кадров: `--clouds off` 0.389 мс (медиана
3 прогонов), `cumulus` 0.476 мс (**+0.087 мс**), `storm` 0.468 мс (+0.079), `legacy` 0.423 мс
(+0.034). FPS `--play --frames 400 --no-vsync`: off 374.1 (среднее 4 прогонов), cumulus 365.4
(−2.3 %, шум ±3 %; по времени кадра +0.07 мс ≈ 1.3 % бюджета 6–7 мс). CPU-зона облаков — 0.

**Архивная приёмка волны 21**. `--clouds legacy` совпадает с прежним кадром 1:1 (0.000 LSB по всем
пикселям), `--clouds off` = `--no-clouds` = 0.000 LSB; `cumulus` против `off` — 56 % пикселей
неба отличаются (до 63 LSB), тени на земле — до −24 LSB (−17.8 % яркости в тени, −7.2 % в
среднем по затенённым пикселям), `--cloud-shadow 0` убирает разницу полностью (0.000 LSB);
у `stratus`/`nimbus`/`storm` тени слабее и мягче (−7.7 / −6.6 / −4.1 % максимум);
`--clouds rts`: в небе 9.4 % пикселей отличаются более чем на 2 LSB (до 12.7 LSB), земля —
0.000 LSB (теней нет); `--fixed-time 0` против `30` на `cumulus`: 99.7 % пикселей кадра
отличаются (среднее 21.5 LSB), т.е. облака сдвинулись.

**Вода.** При `r_water_clouds 1` оба режима воды используют `water_sky.wgsl` и те же
функции плотности, что и небо. Направление отражённого луча задаёт сглаженная нормаль воды.
Для объёмных облаков в отражении используется быстрый рельеф. При попадании SSR геометрия
перекрывает отражение неба. Если `r_cloud_relief 0`, для освещения отражения используется
направление солнца сцены. Тени на поверхности вычисляют `world` и `lighting`.

### 6.3 Вода

`r_water_ripples` задаёт силу мелкой ряби в обоих режимах. При нуле остаются исходные волны.
Значение по умолчанию 1 добавляет четыре короткие волны длиной примерно 6–19 см.
Направление отсчитывается от ветра, фаза меняется со временем и положением в мире.
Одно чтение уже загруженной текстуры шума нарушает регулярность гребней. Каждая волна
затухает при уменьшении экранного размера. При нулевой силе или масштабе от 9 см на пиксель
расчёт пропускается. В режиме `high` мелкая рябь не отклоняет луч SSR.
Для проверки подойдёт `factory` с камерой `-179.5,1.3,188,145,-38` в полночь без фонаря.
`r_water_moon_path` меняет яркость дорожки, `r_water_stars` управляет отражением звёзд.
Диск Луны, её фаза и ориентация звёзд совпадают с небом. Вариант с SSR использует
отдельную группу привязок облаков и укладывается в лимит 16 текстур фрагментного шейдера.

Режим выбирается флагом `--water <xray|high>` (алиасы: `--water-quality xray|high`,
`--water-mode xray|high`; `low` = `xray`). Голый `--water` по-прежнему просто
включает ветку воды; `--no-water` возвращает обычный alpha-blend. Дефолт —
**`xray`**. Оба режима рисуют
материалы с последним компонентом блендера `water`(`is_water_shader`;
`effects\water` → вода; `def_aref\water\water_pool1` — лужи — остаются alpha-test),
имя шейдера/пайплайна у режимов своё.

**Режим `xray` (порт X-Ray `water_soft`, по умолчанию).** `water_pipeline`:
base-текстура (alpha = прозрачность), `water\water_normal` (две прокрутки UV по
`watermove.h`: tile 1.0/1.1, amp 0.15/0.55), TBN из `dpdx/dpdy`, рябь от
`rain_density`, отражение неба (sky-атлас ×2 или процедурный градиент), fresnel
`pow(saturate(dot(vreflect, v2point)), 9)`, `amount = 0.15 + 0.25*power`, смешение
`mix(env*amount, base*light, base.a)`, туман, альфа `(1-fog)^2`. Яркость/цвет
согласованы с `sky_color`/`fog_color`/`sun_color` (ночью/в тумане вода тёмная).

**Режим `high` (GWE water v2, `crates/gwe-render/src/water.rs`).** Отдельный
шейдер `water_high_wgsl` и пайплайн `water-high-pipeline`.
Оба режима используют `WaterUniform` из 16 векторов `vec4` (256 байт).

| Слот | Содержимое |
|---|---|
| `params` | время, дождь, режим неба или сила сумерек, сила мелкой ряби |
| `misc` | `sky_rotation`, эффективная скорость ветра (м/с), `wind_dir.xz` |
| `zenith`/`horizon`/`ground`/`sky_color` | небо/горизонт/земля/тинт (как в `xray`) |
| `wave` | `amplitude`, `roughness`, `foam`, `absorb_scale` (из `water_wave_params`) |
| `extra` | цвет источника неба и флаг отражения облаков |
| `stars` | яркость звёзд, звёздный угол, яркость Млечного Пути, мерцание |
| `moon` | яркость диска, фаза, сила лунной дорожки, доля ночи |
| `optics` | преломление, мелководье, флаг SSR и три упакованных веса, плавный переход отражений |
| `motion` | волны, круги, вес RT, дальность RT в метрах |
| `contacts[4]` | координаты контакта игрока с водой и игровое время в секундах |

В `optics.z` функция `pack_optics` упаковывает три веса UNORM8 от младшего байта
к старшему. Это высота волн, рябь дождя и уточнение RT. При активном SSR хранится
целое значение плюс один, при выключенном используется противоположное число.
`water_tuning` распаковывает веса. Буфер воды остаётся равным 256 байтам.

* `r_water_displacement` поднимает вершины воды high по волнам ветра. Уточнённая сетка
  строится по запросу и кэшируется на уровне. Высота затухает от 25 до 60 м.
  Края закреплены, коллизии и глубина для передвижения игрока сохраняются.
* `r_water_rain_rings` действует на почти горизонтальной поверхности воды high в дождь.
  Краткая впадина переходит в расходящийся гребень с двумя склонами и слабым следом.
  Наклон задаётся производной радиального профиля. При размере пикселя на воде
  от 6 до 22 мм вклад плавно затухает. Меняются локальная нормаль, блик и преломление.
  Для SSR и RT сохраняется крупномасштабная нормаль. Новых вершин и лучей нет.
* `r_water_rt_resolve` расширяет область с низкой уверенностью SSR (порог от 0,25
  до 0,61). При совпадении проекции попадания с видимой поверхностью шейдер
  использует HDR-цвет кадра. Иначе используется оценка освещения статического меша.
  Число подходящих пикселей растёт, лимит на пиксель остаётся равен одному лучу.
  Вне кадра шейдер декодирует нормаль и видимость солнца треугольника. В отсутствие
  карты освещения применяется единичный коэффициент солнца, чёрная маска его блокирует.
  В помещениях сохраняется запечённый свет. Если на GPU не помещается таблица
  материалов, действует прежний упрощённый расчёт. С ростом `r_water_rt_resolve`
  начало затухания по шероховатости смещается с 0,55 до 0,74. Отсечка остаётся 0,8.
* `r_water_rt_debug 1` при доступной трассировке переключает вариант шейдера
  основной камеры. Используйте вместе с `r_water_rt_resolve 1`. Синий показывает SSR,
  зелёный — RT с подтверждённым HDR-цветом, оранжевый — попадание вне кадра,
  пурпурный — попадание внутри кадра с преобладанием цвета материала. Чёрный
  обозначает отсутствие попадания. Переключение может потребовать пересоздания
  ресурсов воды, в обычном варианте шейдера нет кода раскраски.

**Оптика high.** `r_water_shallow` ослабляет вклад дна по длине пути.
`r_water_refraction` на основном виде с deferred и HDR использует снимок непрозрачной
сцены и глубину. Четыре проверки около выборки отбрасывают передний план и края.
Снимок общий с SSR, само преломление можно включать отдельно. `r_water_swell`
меняет наклон по производным волн Герстнера, сохраняя плоскую сетку водоёма.
`r_water_impacts` добавляет круги от дождя и до четырёх последних контактов игрока.
Время жизни следа 1,4 с. Координаты передаются из обоих путей симуляции.

При `r_water_ssr 1` параметр `r_water_reflection_fade` смягчает потерю отражения
у края экрана и при низкой достоверности повторяет короткий поиск по средней нормали.
`r_water_rt` при доступной трассировке разрешает до одного луча к статике из общей
структуры ускорения освещения. Отбор учитывает уверенность SSR, угол, шероховатость
и дистанцию до камеры. Дальность ограничена профилем, бюджетом и 16 метрами.
При отсутствии данных сохраняется отражение неба. Вода в режиме `xray` сохраняет прежнюю оптику.

* **Нормали/волны.** `water_normal` 3 прокрутки: два X-Ray тапа (tile 1.0/1.1,
  amp 0.15/0.55) + мелкий третий тап той же карты (tile 2.7, свой ход —
  заменяет вторую карту `water_dudv`, отдельный DDS не грузится) + 3
  аналитические капиллярные волны (синусы по world XZ с дисперсией
  `w = sqrt(g*k)`: λ = 1.30 / 0.57 / 0.21 м, повороты +15° / −55° / +100° от
  направления ветра). Крутизна (высота × волновое число) — ripple-масштаба:
  0.15 / 0.10 / 0.055; прежние `0.62*k`, `0.30*k`, `0.12*k` давали наклоны 3–4
  (наклон нормали ~70°), из-за чего зеркальное отражение неба/горизонта
  распадалось на периодическую «мозаику» бликов (заметную на умеренных углах
  обзора; под камерой Френель ≈ 0.02 её гасила). Высокочастотные волны
  полосно ограничены по `footprint = length(fwidth(p))` (метры на пиксель в
  мире): волна гаснет раньше, чем её период станет меньше ~2 пикселей
  (`smoothstep` 0.32–0.65 / 0.14–0.29 / 0.05–0.11 м/пиксель). Амплитуда/шероховатость от ветра и дождя:
  `wind_speed = wind_velocity + 1.5 + 8*rain`, `amplitude = clamp(0.18 + 0.028*wind_speed,
  0.18..1.1)`, `roughness = clamp(0.12 + 0.03*wind_speed + 0.25*rain, 0..1)`,
  `foam = clamp(0.8*clamp((wind−9)/14,0..1) + 0.9*rain, 0..1)`; направление ветра —
  `wind_direction` в градусах (`cos/sin`), при штиле фиксированное `(0.8, 0.6)`.
  Капиллярный градиент добавляется в нормаль в мире (проекция на плоскость), TBN
  по-прежнему из производных. Рябь от дождя (`0.25*rain`) и мелкая «дождевая
  сыпь» (0.04*rain) добавляются к нормали.
* **Френель по Шлику:** `F = F0 + (1−F0)*(1−cosθ)^5`, `F0 = 0.02`; отражение неба
  (атлас/градиент) умножается на `0.72`, вес `refl_weight = clamp(F*(1 − 0.85*roughness)*0.16,
  0..0.20)` — рябь гасит зеркальность, на скользящих углах остаётся лишь слабый отблеск
  (прежние 0.40 и `sky*1.1` превращали пруд в молочно-светлое полотно; правка только `high`).
* **Солнечный блик:** нормированный Blinn-Phong `pow(N·H, shininess)*(shininess+8)/8π`,
  `shininess = mix(1400, 70, roughness)`, `lobe` ограничен `0..3`, множитель 0.10 (было
  mix(900,40) / 8 / 0.30 — сильный блик), цвет `sun_color * sun_intensity`, гаснет при
  заходе (`smoothstep(-0.02, 0.06, sun_dir.y)`) и ночью (по `sun_intensity`).
* **Глубина/кромка (soft water).** Сэмплируется линейная глубина сцены →
  `thickness = clamp(scene_depth − frag_depth, 0..60 м)`; поглощение
  `absorb = vec3(1.35, 0.55, 0.40) * absorb_scale` (сильное красное — мутная тёмная
  зелёно-бурая толща), `depth_t = 1 − exp(−1.15*thickness*absorb_scale)`; тело:
  `shallow = body*(0.62,0.74,0.54)`, `deep = body*((0.16,0.24,0.17) + (0.09,0.06,0.025)*(1−trans.r))`,
  взвесь `murk = surf_light*(0.11,0.135,0.085)*(0.35+0.65*depth_t)`, shore-fade
  `smoothstep(0, 0.08 м, thickness)`. Непрозрачность тела
  `(0.80 + 0.20*depth_t)*(0.84 + 0.16*base.a)` (пол ~0.67): дно и подводная трава не
  просвечивают. Пены у берега нет (тонкая пенная полоса `shore_foam` давала линию-
  артефакт при ходьбе по кромке); остались «барашки» от ветра
  (`smoothstep(0.78..0.97)`, вес 0.45) и дождевые пятна (`rain`, вес 0.20), цвет
  `(0.62,0.68,0.70)`. Туман `1 − exp(−density*depth)`, альфа `(1−fog)^2`. При
  `water_intensity` из погоды (ключ `water_intensity`, дефолт 1.0; есть в
  `weather_arena`) масштабируется поглощение (clamp 0.05..4).
* **Поле поверхности воды (`water_field.rs`).** Из водных батчей уровня
  (`effects\water`, `AlphaBlend`) берутся почти горизонтальные треугольники
  (`|ny| ≥ 0.7`) и растеризуются в сетку высот 1 м (`WATER_CELL_SIZE`); на `factory`
  1 853 треугольника, 477×246 ячеек (0.45 МБ), 24 988 влажных ячеек, растр 0.42–0.46 мс.
  `WaterField::surface_y/submergence/wade_speed_scale/is_below_surface`: брод замедляет
  игрока (1.0 сухо/до 0.12 м → 0.72 от 0.90 м, умножается на замедление листвой 0.80),
  а detail-трава с основанием под водой отсекается в `DetailsGather::gather` (запас
  `WATER_DETAIL_MARGIN = 0.02` м; на `factory` это 6 816 из 471 827 баз, 1.44 %; у пруда
  видимых инстансов 1 442 → 1 051).
* **Depth-copy (почему нужен пасс).** Глубину нельзя сэмплировать, пока она
  attachment; в deferred это persistent G-buffer depth, но в forward Scene-пасс
  один. Решение: один полноэкранный пасс `WaterDepth` (`water_depth_copy_wgsl`)
  читает `Depth32Float` (`textureLoad`, bind-тип `Texture2DDepth`) и пишет
  линейную view-глубину в метрах в per-view `R32Float` текстуру (bind-тип
  `Texture2DUnfilterable`, `textureLoad` в water-шейдере, новый формат
  `Format::R32Float` в RHI). В forward для `high` scene depth — persistent
  per-view `Depth32Float` (sampleable), поэтому Scene-пасс пишет depth (`Store`),
  затем `WaterDepth`, затем отдельный пасс `Water` только с water-диапазонами
  (color `Load`, depth `Load`, без записи). В deferred `WaterDepth` идёт после
  `Sky`, вода рисуется в `Transparent` (bind-группа 3 water-пайплайна включает
  `depth_tex` на binding 5). Стоимость (замер 1280×720, RTX 5070, `--profile metrics`,
  `factory --play --shadows`): forward — `WaterDepth` 0.0088 мс + `Water` 0.0041 мс
  на Primary (+0.003–0.004 мс на малых видах), ΣGPU 1.0015 vs 0.9730 мс у `xray`
  (+0.028 мс); deferred — `WaterDepth` 0.0075 мс, ΣGPU 0.9554 vs 0.9350 мс
  (+0.020 мс); `cpu render/frame` в пределах шума (0.995 vs 0.970–1.005 мс).
  Аллокаций CPU на кадр в water-пути нет: `WaterUniform` пишется со стековым
  scratch, все bind-группы/таргеты создаются один раз при `set_water_mode(High)`
  (`ensure_water_high_ready` на обычном кадре — no-op). Память: 3 вида ×
  (R32Float copy + forward `Depth32Float`) = 8.25 МБ (`Renderer::water_high_bytes`),
  в deferred forward depth не аллоцируется.
* **Флаги/API:** `Renderer::set_water_mode(WaterMode)`, `water_mode()`,
  `water_high_active()`, `set_water_intensity(f32)`; в CLI `--water <xray|high>`,
  `--water-quality`, `--water-mode`; `WaterMode::parse`. Старый `water_wgsl`/
  `water_pipeline` сохранён.

Отложено для воды: SSR/рефракция (distort-копия кадра), FFT-спектр волн,
загрузка `water_dudv.dds` отдельной картой, `.seq`-анимация `water_normal`,
подповерхностное рассеяние, пена из `water_foam` текстуры.

### 6.4 Дождь

CPU-квады в стиле `dxRainRender.cpp`/`Rain.cpp`: до 2500 квадов (`RAIN_MAX_QUADS`),
`source_radius 12.5`, `source_offset 40`, длина капли 5, ширина 0.30, скорость 40..80 м/с,
наклон от ветра. Число квадов `floor(0.5*(1+rain_density)*2500)` (0 → 0, 0.5 → 1875,
0.85 → 2312, 1.0 → 2500). Вершины — детерминированная функция времени (`Renderer::set_time`),
цвет `rain_color`, текстура `fx\fx_rain` (или встроенный процедурный штрих). Рисуется
alpha-blend пассом: в forward — в Scene после неба, в deferred — в Transparent; +1 draw call
на вид при `quads > 0`. `rain_density < eps` или `--no-rain` → 0 вершин, кадр без изменений
(`--no-rain` vs rain: mean 1.39 LSB, 25.3% пикселей >2 LSB — доля дождя).
Дождь строится на каждый вид отдельно (свой VB `rain-vbs[view]`, облако капель вокруг камеры
этого вида: `ScopeLens`/`RearView` получают дождь в своём фрусте; для `Primary` это прежнее
облако). `set_rain_texture(None)` (или невалидная текстура) пересобирает bind groups на
встроенный процедурный штрих — как `set_water_normal(None)`.

Дополнение волны 24 (ядро, `weather_visual.rs`, см. §6.5.1): второй слой
дождя (`rain_layers = 2`, ближние крупные + дальняя тонкая пелена; буфер до
3000 квадов, один draw call) и порывы ветра (`wind_gust_factor`/`period`,
модулируют скорость/прозрачность/наклон). Дефолт (1 слой, порывы 0) —
прежний буфер бит-в-байт.
Отложено: брызги, `env_ambient.particles`, `level.ps_static`/`env_mod`/`fog_vol`, парсер
`particles.xr`, снег (данных `snow` в ltx нет), маршруты/переходы `environment.ltx` и
`dynamic_weather_sections.ltx`. Молнии/флейры и часовой цикл — §6.5 (режим `--weather-fx high`).

### 6.5 Погодные эффекты v2 (`--weather-fx high`: молнии, флейры, часовой цикл)

Отдельный модуль движка `crates/gwe-render/src/weather_fx.rs` + канонический шейдер
`shaders/gwe/lightning.wgsl` (копия в `<root>/gamedata/shaders/gwe/`). Всё — чистые функции
часов анимации (`Renderer::set_time`): SplitMix64 выбирает цикл вспышки, форму ломаной и
смещения флейров, поэтому `--fixed-time` воспроизводит кадр бит-в-бит (два прогона цикла на
08:30 — 0.0000 LSB). Режим по умолчанию `low` (`r_weather_fx low`): геометрия не строится,
0 вызовов, 0 памяти, 0 времени — `--weather-fx high --no-lightning` на кадре вспышки совпадает
с `low` 1:1 (0.0000 LSB по всем пикселям), как и `--no-flares` на кадре флейра (0.0000 LSB).

**Молнии** (`thunderbolt.ltx` `[thunderbolt_common]` + ключи погоды `bolt_period`,
`bolt_duration`, `far_plane`). Парсятся `altitude = 10,20` (градусы над горизонтом),
`delta_longitude = 30`, `min_dist_factor = 0.94`, `tilt = 17`, `second_probability = 0.5`
(в файле опечатка `second_propability` — принимаются оба), множители вспышки `sky_color = 0.1`,
`sun_color = 0.9`, `fog_color = 0.1`; значения зажимаются в разумные диапазоны, битые ключи —
дефолт. Расписание `flash_at`: раз в `bolt_period` секунд стартует окно `bolt_duration` со
случайным сдвигом внутри цикла; огибающая — основной импульс (атака 12 % окна, спад степень
1.6) + второй импульс 0.75× с вероятностью `second_probability`. Ломаная: 9 сегментов от
облачного угла (`altitude + 0.30..0.44 рад`) вниз к горизонту, боковой затухающий случайный
дрейф в пределах `tilt`, 2 ветви по 3 сегмента; ширина 0.55–0.9° на дистанции
`far_plane * min_dist_factor` (≈329 м), азимут — курс камеры вида ± `delta_longitude/2`
(у каждого вида свой болт: `Primary`, `ScopeLens`, `RearView`). Квады — камера-фейсинг
ленты (`lightning.wgsl`: яркое ядро `pow(across, 1.0)` + мягкое голубое свечение), один
аддитивный индексный draw call на вид (≤ 512 квадов, обычно 15). Вспышка: sky-uniform
(`zenith`/`horizon`/`sun_color`/`clouds`/`sky_color` × множители `thunderbolt.ltx`) и
короткий флэш окружения (fog / ambient / sun_color в общем env-uniform; после спада
восстанавливается). Погода без `bolt_period` (> 0) или `--no-lightning` молний не рисует.
Замер (`factory`, `weather_default_groza`, час 12: `bolt_period 5.0` / `bolt_duration 0.25`,
пик `--fixed-time 2.062`): `low` mean RGB (48.7, 48.4, 46.7); `high` в пике (57.5, 57.7, 56.6),
max 255 (ядро болта); diff 9.30 LSB mean, max 233, >8 LSB 47.4 %, >16 LSB 19.4 %;
`weather_default_rain` — 9.51 LSB mean. GPU-пасс `Primary Scene` (`--profile metrics`, 60
кадров, 1280×720): `low` 0.7074 мс, `high` в пике 0.7114 мс (+0.004 мс, в шуме ±0.01 мс),
`high` без вспышки 0.7181 мс — бюджет +0.08 мс соблюдён; CPU — сборка ~15 квадов на вид
(микросекунды), аллокаций в кадре нет (staging/буферы переиспользуются).

**Флейры** (`flares.ltx`, ключ погоды `flares = <секция>`): `flares`, `source`, `gradient`,
`source_radius`, `gradient_opacity`, `gradient_radius`, `flare_opacity/position/radius`
(первые 3 из 6); `fx_flare*.dds` не загружаются — свечение процедурное в `lightning.wgsl`
(радиальное `pow(1 − length(uv), p)`), аддитивные билборды на дистанции фонаря: диск
источника, широкий градиент-ореол и до 3 «призраков» вдоль линии солнце→центр экрана
(`flare_position`: отрицательные — на стороне солнца, положительные — зеркально). Направление
— видимое солнце = `−sun_dir` погоды (в `weathers/*.ltx` `sun_dir` — направление света вниз,
как `n.y < 0` в X-Ray), яркость = `sun_color` × `sun_intensity`, затухание при уходе солнца
из вида/под горизонт. Замер (`weather_default_clear`, камера `120,12,62,-100,47` — взгляд на
солнце): `high` против `low` — 1.09 LSB mean, max 144, 14.96 % пикселей отличаются (>8 LSB
4.98 %, >16 LSB 1.45 %); `high --no-flares` = `low` 1:1 (0.0000 LSB). Секции с
`sun_color = 0,0,0` (ночь/гроза) флейр не рисуют.

**Часовой цикл** (`WeatherDay` в `sky.rs`, `--weather-cycle <секунд на игровые сутки>`):
файл погоды читается целиком (24 секции `_00.._23`), `Weather::lerp` линейно интерполирует
числовые ключи (цвета, плотности, ветер, `sun_dir`/`wind_direction` по кратчайшей дуге,
`bolt_period`/`bolt_duration`, `water_intensity`), а текстуры/секция/`flares` следуют
В каждом кадре `hour = (time / seconds_per_day * 24) mod 24` (0 — часы заморожены на
`--weather-hour`); `Renderer::apply_weather_cycle` обновляет sky/rain/fog/water_intensity
и пишет env-uniform. Замеры ядра (`weather_default_clear`, `--weather-cycle 60`):
`--fixed-time 30` (12:00) против замороженного часа 12 — 1:1 (0.0000 LSB, одинаковый
размер PNG); `--fixed-time 5` (02:00) против `--weather-hour 2` — 3.36 LSB mean (тогда
оставалась стартовая кубокарта неба); 02:00 против 12:00 — 57.93 LSB mean; повторный
прогон 08:30 — 0.0000 LSB. С волной 25 (`weather_app.rs::frame_cycle`) при смене часа
runtime подгружает кубокарту неба/облака (кэш декодированных DDS, GPU-загрузка только
при смене имени текстуры) и пересчитывает профиль облаков — троттлинг по границе часа;
sky/rain/fog/fx по-прежнему сэмплирует рендерер каждый кадр. Ограничения: высотный
туман/мокрые поверхности/2-й слой дождя (§6.5.1) и dynamic-переходы (§6.6) подключены
через cvars/CLI (`r_weather_visual`, `r_weather_dynamic`); `env_ambient.particles` и
брызги не сделаны.

**Флаги/API**: `--weather-fx low|high` (`r_weather_fx`), `--lightning`/`--no-lightning`
(`r_lightning`), `--flares`/`--no-flares` (`r_flares`), `--weather-cycle S` (флаг без cvar'а);
все три cvar'а архивные и применяются на лету (`ChangeKind::Weather` →
`apply_sky_options`). API: `Renderer::set_weather_fx` / `weather_fx()` / `flash_intensity()`
/ `fx_quads()` / `set_weather_cycle(day, seconds_per_day, base_env, sky, clouds, rain)`;
`ThunderboltSettings::parse_ltx`, `parse_flare_section`, `flash_at`, `push_lightning`,
`push_flares`, `build_fx_vertices`. Тесты: `weather_fx::tests::*` (10),
`sky::tests::wave23_*` (2), `shaders::tests::wave23_lightning_*`, `naga`-валидация,
`shader_cache_tests` (`lightning.wgsl`), `wave23_weather_fx_flags_and_cvars_parse` (gwe-app).

### 6.5.1 Погодные эффекты v2: высотный туман, мокрые поверхности, 2-й слой дождя (волна 24)

Рендер-ядро оставшихся эффектов плана 38 §2 — отдельный модуль
`crates/gwe-render/src/weather_visual.rs` (+ тонкие правки `renderer.rs`,
`env.wgsl`, `world.wgsl`, `world_gbuffer.wgsl`, `lighting.wgsl`, `sky.wgsl`,
`scene.wgsl`, `skinned*.wgsl`, `details.wgsl`). **Дефолт — всё выключено**
(`WeatherVisualSettings::default()`), кадр бит-в-бит прежний; подключение в
`gwe-app` (cvars/CLI/консоль) — волна 25, см. ниже и §6.6.

**API (`gwe-render`).**
* `WeatherVisualSettings { fog: HeightFogSettings, wetness, rain_layers,
  rain_far_length_scale, rain_far_width_scale, rain_far_opacity,
  rain_far_speed_scale, wind_gust_factor, wind_gust_period }` —
  `sanitized()` зажимает все поля (NaN/inf → дефолт поля), `active()`,
  `affects_env()`. Дефолт: `wetness 0`, `rain_layers 1`, `wind_gust_factor 0`,
  `wind_gust_period 4.0`, far-слой: длина ×2.0, ширина ×0.4, прозрачность
  0.35, скорость ×0.85.
* `HeightFogSettings { enabled, density, falloff, base_height, top_height,
  color, sun_scatter_color, sun_scatter_intensity, anisotropy, far_plane }`:
  `density` 1/м на `base_height` (clamp 0..1), `falloff` 1/м (0..10),
  `base_height`/`top_height` (м, `top >= base`; clamp −1000..5000 / до 10000),
  `color`/`sun_scatter_color` (0..8), `sun_scatter_intensity` 0..8,
  `anisotropy` ±0.95, `far_plane` >0 либо 0 (без зажима). Дефолт: выкл;
  density 0.004, falloff 0.12, base 0, top 300, цвет (0.55,0.62,0.70),
  scatter (1.0,0.93,0.78)×0.6, g 0.6, far_plane 0.
* `Renderer::set_weather_visual(settings)` / `weather_visual()`.
* CPU-эталоны (те же формулы, что в WGSL): `height_fog_antiderivative`,
  `height_fog_optical_depth`, `height_fog_transmittance`, `height_fog_mix_cpu`,
  `henyey_greenstein_phase`, `wet_albedo_factor`, `wet_gloss`, `wet_spec_weight`,
  `wet_ripple`, `wet_normal`, `rain_layer_quads`, `wind_gust_envelope`,
  `wind_gust`, `build_rain_vertices_visual`, `pack_env_uniform`.

**Униформа окружения.** Текущий `EnvironmentUniform` занимает 2912 байт.
Первые 48 чисел хранят освещение, туман, погодные эффекты и параметры фонаря.
Далее идут 32 лампы по 8 чисел, 4 параметра поверхности и таблица атмосферы
из 72 векторов `vec4`. Последние 132 числа задают параметры подвижных укрытий.
Свободные компоненты первых трёх векторов таблицы
отведены под цвет горизонта. `write_env_uniform` заполняет буфер на стеке.
`ENV_UNIFORM_BYTES` и `ENV_UNIFORM_FLOATS` определяют размеры для всех видов.

**Высотный туман** (`env.wgsl`: `height_fog_*`, `height_fog_mix`). Профиль
плотности `sigma(y) = density * exp(-falloff * (clamp(y, base, top) - base))`
(1/м; ниже `base` — const `density`, выше `top` — floor). Аналитический
интеграл вдоль луча от высоты камеры: первообразная `G(y)` кусочно
(`y<=base`: линейная; `base..top`: `density*(1-exp(-falloff*(y-base)))/falloff`;
`y>top`: `span + floor*(y-top)`), `tau = max((G(y1)-G(y0))/dir.y, 0)`; при
`|dir.y| < 1e-3` — горизонтальное приближение `sigma(cam_y)*dist`, при
`falloff = 0` — `density*dist`. Дистанция — евклидова до фрагмента, зажата
`far_plane` (>0); для неба (`sky.wgsl`) интегрируется до `far_plane`, иначе
1000 м. `T = exp(-clamp(tau, 0, 80))`, `fog = 1 - T`;
`fog_col = fog_color_h + fog_sun.rgb * (sun_scatter_intensity * HG(dot(dir,sun),
g) * smoothstep(-0.08, 0.12, sun.y))`, `out = color*T + fog_col*fog` (HG
нормирована: g=0 → 1, `(1-g²)/(1+g²-2g·cos)^{3/2}`). Применяется в
`world.wgsl` (forward), `lighting.wgsl` (deferred-lite), `sky.wgsl` (фон),
`scene.wgsl`/`skinned*.wgsl` (через `shade_surface`) и `details.wgsl` с
одинаковой математикой (forward/deferred паритет). При `enabled = false`
(`env.visual.z = 0`) ветка не исполняется — работает прежняя экспоненциальная
формула по view-depth. **Когда включён — заменяет старый fog** в этих шейдерах
(не суммируется). Вода (`water_*`) и `rain.wgsl` пока используют прежний
туман. Для тумана от камеры вида в `ObjectUniform`/`SceneUniform`/
`BatchSceneUniform` добавлен `cam_pos` (+16 байт: буферы 144/144/96 байт).

**Мокрые поверхности** (`env.wgsl`: `wet_*`; `world.wgsl` и
`world_gbuffer.wgsl` — идентичный блок после bump-карты):
`wetness = clamp(env.visual.x, 0, 1)`; при `wetness > 0` и `blend_code < 2.5`:
`albedo *= 1 - 0.15*wetness` (×0.85 на 1.0), `gloss = clamp(gloss*(1 +
1.5*wetness), 1, 256)`, `spec_weight += 0.55*wetness`, нормаль
`normalize(n + (ripple.x, 0, ripple.y)*wetness*0.06)`, где `ripple` —
детерминированные синус-косинусы от `world_pos.xz` и времени
(`env.visual.y`). В deferred G-буфер получает уже мокрые albedo/gloss (G0),
нормаль (G1) и specular-вес (G2), `lighting.wgsl` считает блик по ним —
паритет с forward; рябь анимируется `set_time`. `wetness = 0` — 0 LSB.

**2-й слой дождя и порывы** (`weather_visual.rs`, `prepare_frame_weather`):
`rain_layers = 2` делит `rain_quad_count(density)` на ближний слой (0.65×,
прежние длина/ширина/скорость; префикс вершин совпадает с одиночным слоем) и
дальнюю тонкую пелену (0.55×, длина ×`rain_far_length_scale`, ширина
×`rain_far_width_scale`, скорость ×`rain_far_speed_scale`, прозрачность
×`rain_far_opacity`, радиус облака 2.2×, свой хеш-поток). Оба слоя — в один VB
(ёмкость `RAIN_TWO_LAYER_MAX_QUADS = 3000` квадов, индексный буфер тоже) и
один индексный draw call на вид. Порывы:
`wind_gust = wind_gust_factor * 0.5*(1 - cos(2π·t/wind_gust_period))` в
`0..=factor`; множители скорости `1+0.30·gust`, прозрачности `1+0.35·gust`
(alpha ≤1), наклон `+9°·gust`. Всё — чистая функция `time` (детерминизм
`--fixed-time`); `rain_layers = 1, wind_gust_factor = 0` вызывает прежний
`build_rain_vertices` (буфер бит-в-байт прежний, 0 LSB).

**Тесты/числа (test-сцена 128×72 HDR, RTX 5070):** `gwe-render` lib **178**
(+15: 10 CPU `weather_visual`, контракт WGSL
`wave24_weather_visual_shaders_contract`, 4 GPU `wave24_*`),
`shader_cache_tests` 5, `shader_files_tests` 8 — все зелёные (включая
naga-валидацию изменённых WGSL). GPU: height fog (density 0.1/м, falloff 0,
far_plane 30 м, светлый цвет) — mean **58.23 LSB** к базе (100 % пикселей
>2 LSB), falloff 0.5 → **29.26 LSB**; forward vs deferred с тем же туманом —
mean **0.100 LSB**, >8 LSB 0.00 %. Wetness 1.0 на мире со specular 0.35/gloss 16
(включая insets `ScopeLens`/`RearView`): **759 px** изменено, mean luminance
64.46 → 64.35, рябь меняется с временем; wet forward vs deferred — mean
**0.155 LSB**, >8 LSB 0.00 %. Дождь 2 слоя: 2312 → 2775 квадов, кадр
детерминирован по времени и отличается от 1 слоя; возврат к 1 слою/0 порывов —
бит-в-байт прежний кадр; `set_weather_visual(default)` и выключенные поля —
0 отличий; 2-й слой рисуется и в deferred Transparent.

**Шейдеры в корне игры:** `env.wgsl`, `world.wgsl`, `world_gbuffer.wgsl`,
`lighting.wgsl`, `sky.wgsl`, `scene.wgsl`, `skinned.wgsl`,
`skinned_batch.wgsl`, `details.wgsl` синхронизированы вручную в
`D:\Games\GlobalWarRust\gamedata\shaders\gwe\` (SHA-256 совпадают, список
неизменен, новых файлов нет).

**Интеграция (волна 25):** подключено в `gwe-app` (`crates/gwe-app/src/weather_app*.rs`,
`cvars_app`, `cvars_runtime`, `console_host`): cvar'ы `r_weather_visual` (мастер),
`r_weather_fog`, `r_weather_fog_density` (0 = авто из `fog_density/fog_distance`),
`r_weather_fog_falloff` (0.12), `r_weather_fog_base` (0), `r_weather_fog_top` (300),
`r_weather_wet` (-1 = авто из `rain_density`, 0..1 явно), `r_weather_rain_layers` (1|2),
`r_weather_gust`, `r_weather_gust_period` (4 с); CLI `--weather-visual`/`--no-weather-visual`,
`--weather-fog`/`--no-weather-fog`, `--weather-fog-density/-falloff/-base/-top`,
`--weather-wet`, `--weather-rain-layers`, `--weather-gust`, `--weather-gust-period`;
консоль `weather visual ...`. Цвет тумана выводится из горизонта текущей погоды
(`fog_color*1.15+0.04`), `far_plane` — из `Weather::far_plane`; настройки применяются
через `Renderer::set_weather_visual` только при изменении (сравнение `PartialEq`), мастер
выкл возвращает `WeatherVisualSettings::default()` (бит-в-бит прежний кадр). Работает с
`--weather weather_default_clear|rain|groza`, `--weather-cycle` и dynamic-режимом (§6.6).
**Осталось:** `env_ambient.particles` / `fog_stormy`-клочья; брызги/капли на земле;
высотный туман в воде/`rain.wgsl`; снег; Lua API (`gwe.weather.*`).

### 6.6 Динамические переходы погоды (ядро и интеграция)

Отдельный модуль `crates/gwe-render/src/weather_dynamic.rs` (план 38 §2): разбор реальных
`weathers/dynamic_weather_sections.ltx` (384 секции `dw_<from>_<to>_<N>` = 4×4×24: классы
`clear`, `pasmurno`, `rain`, `groza`, в секции 4 часовых строки `HH:MM:SS = weather_section`),
`weather_dynamic_graphs.ltx` (граф `dynamic_default`: `clear 0.5`, `pasmurno 0.3`, `rain 0.1`,
`groza 0.1`) и `weathers/environment.ltx` (16 базовых имён, 384 `dw_*`); парсеры толерантны к
мусору (warnings, не паника). Детерминированная машина `DynamicWeather` на SplitMix64: выбор
следующего класса по весам графа, выдержка `hold_secs` 240 с (1..=3600) и бленд `blend_secs`
10 с (0.5..=120) через smoothstep (`blend_factor`) и `Weather::lerp` (`blend_weather`);
состояние PRNG — один `u64` (`rng_state()/set_rng_state`), `update(dt)` без аллокаций.
11 unit-тестов (реальные файлы, детерминизм по seed, непрерывность бленда, fallback слота).
**Подключено (волна 25, `crates/gwe-app/src/weather_app*.rs`)**: `r_weather_dynamic`
(`--weather-dynamic [seed]`, по умолчанию выкл) в окне и `--headless`:
`DynamicWeather::update(dt)` на времени симуляции (headless — фиксированный шаг 1/60 с
на кадр; окно — реальный dt кадра ≤0.25 с; `--fixed-time`/`r_fixed_time` замораживают
только часы анимации рендерера, не расписание погоды — поэтому
`--headless --fixed-time 0 --weather-dynamic N --frames K` бит-в-бит воспроизводим),
выборка текущего/целевого класса из `weather_default_<class>.ltx` на активном
часе и бленд `Weather::lerp` (allocation-free `blend_weather_into`, бит-в-бит равен
`Weather::lerp`); применение к `Renderer` — `set_sky`/`set_rain`/`set_environment`/
`set_water_intensity` (каждый кадр бленда), `set_weather_fx` (ключи `bolt_period`/
`bolt_duration`/`far_plane`/`flares` — при смене класса/часа, flare-секция кэшируется),
`set_clouds` (профиль — при смене класса/часа), `set_sky_textures` (куб/облака — при
смене имени текстуры, DDS декодируется один раз и кэшируется, GPU-загрузка только на
смену). Seed/выдержка/бленд — cvar'ы `r_weather_dynamic_seed`/`_hold`/`_blend`
(SplitMix64; `--weather-dynamic [seed]`, `--weather-dynamic-hold/blend`); состояние
машины (`DynamicWeatherState`) сериализуется в `r_weather_dynamic_state` (не в архив,
синхронизируется ≤1 раз в секунду симуляции и на каждом переходе) и сохраняется в
секции `Weather/Time` (старые сейвы без новых записей грузятся, новые поля — дефолты).
Детерминизм: одинаковый seed + последовательность `dt` даёт одинаковое состояние;
`--headless --weather-dynamic 7 --frames N` воспроизводим. При включённом dynamic
внутренний часовой цикл рендерера отключается (runtime сам сэмплирует час из
`--weather-cycle`, если задан). Дефолт (всё выключено) — 3 булевы проверки в кадре,
без файловых операций, аллокаций и обращений к GPU (кадр бит-в-бит прежний).
Машина получила `state()`/`restore_state()` (`DynamicWeatherState` с seed; seed
проверяется при восстановлении).

**Замеры и приёмка волны 25** (release, factory, RTX 5070/Vulkan; окно 1920×1080 из
архива `appdata/gwe_settings.ltx`):
* **Паритет дефолта (0.000 LSB)**: `--headless --fixed-time 0 --frames 3` два прогона —
  mean 0.000 LSB, max 0 (0% пикселей); `--weather weather_default_rain` + включенные
  `--weather-fog --weather-fog-density 0.02 --weather-rain-layers 2 --weather-gust 0.5`
  без мастера `--weather-visual` против простого `--weather weather_default_rain` —
  mean 0.000 LSB, max 0; `--weather-cycle 60 --fixed-time 5` (час 2.0) против
  `--weather-hour 2` и `--weather-cycle 60 --fixed-time 30` (час 12.0) против
  `--weather-hour 12` — 0.000 LSB (кубокарта/профиль облаков на границе часа
  перезагружаются и совпадают со статичным часом; в логе `sky textures reloaded`).
* **Визуалы v2 включены** (против базы без `--weather-visual`, `--fixed-time 0`):
  `clear` + `--weather-fog --weather-fog-density 0.02` — mean 9.92 LSB, max 146,
  >2 LSB 73.85%, >8 LSB 29.94%; `rain` + `--weather-visual --weather-fog` (авто
  плотность/влажность) — mean 6.26 LSB, max 106, >2 LSB 71.75%; `rain` +
  `--weather-fog-density 0.02 --weather-rain-layers 2 --weather-gust 0.5` — mean
  5.80 LSB, max 96, >2 LSB 74.27%; `groza` + fog 0.02/layers 2 — mean 6.41 LSB,
  max 108, >2 LSB 76.81%. (Изменения — высотный туман поверх старого, мокрые
  поверхности, дальний слой дождя.)
* **Dynamic-погода**: `--weather-dynamic 7 --weather-dynamic-hold 1
  --weather-dynamic-blend 0.5 --fixed-time 0 --frames 195` (3.25 s, середина
  бленда `clear -> groza`, переход начат на 3.0 s, 16 применённых сэмплов) против
  повтора — **mean 0.000 LSB, max 0** (детерминизм); `--frames 330` (2 перехода:
  `clear -> groza -> pasmurno`, 63 сэмпла, 2 перезагрузки текстур, 2 смены профиля
  облаков) повтор — 0.000 LSB; середина бленда против статичного `clear` (тот же
  кадр) — mean 6.11 LSB, max 65, >2 LSB 74.63%; dynamic + `--weather-visual
  --weather-fog --weather-fog-density 0.01` против dynamic — mean 7.73 LSB, max 109.
* **Сейв/лоад**: сейв на кадре 195 с dynamic (16 сэмплов) пишет `Weather/Time` с
  `r_weather_dynamic*` и `r_weather_dynamic_state`; `--load` в новом процессе —
  `weather dynamic: restored state 'clear' -> 'groza' (transition true, 3.3 s,
  transitions 1)`, далее переход продолжается (`transition 'clear' -> 'groza'`,
  текстура `sky_13_cube`). Старый payload без новых записей декодируется и грузится с
  дефолтами (тест `weather_integration_fields_roundtrip_and_old_slots_load`).
* **Оконный FPS** (`--frames 400 --no-vsync`, 1920×1080, 3 прогона, среднее):
  дефолт (всё выкл) — 363.2 / 373.4 / 401.1 FPS (среднее 379.2), frame CPU 1.443 ms;
  dynamic — 333.4 / 348.7 / 361.4 (среднее 347.8; range пересекается с шумом),
  frame CPU 1.445 ms (+0.002 ms — CPU-стоимость нулевая; разница FPS — профиль
  облаков/небо грозы в переходе); visual вкл (`rain`, fog 0.02, layers 2, gust 0.5) —
  294.1 / 281.5 / 268.5 (среднее 281.4), frame CPU 2.078 ms (+0.64 ms — высотный
  туман во всех шейдерах + мокрые поверхности + 2-й слой дождя; ожидаемая цена
  включённой фичи, дефолт не затронут).
* **Тесты**: `gwe-app` 241 passed / 2 ignored (в т.ч. 7 `weather_app_tests`: бит-в-бит
  `blend_weather_into` == `Weather::lerp` и `day_at_into` == `WeatherDay::at` по всем
  полям/битам, классы файлов, визуалы/дефолт, cvar-снапшот, детерминизм+state
  roundtrip, sample класса; `wave25_weather_integration_flags_and_cvars_parse`;
  `weather_integration_fields_roundtrip_and_old_slots_load`); `gwe-render`
  `weather_dynamic` 11 passed. Модули: `weather_app.rs` 485, `weather_app_math.rs`
  398, `weather_app_ops.rs` 675, `weather_app_tests.rs` 456 строк (≤800).

## 7. Флаги рендера CLI (`gwe-app/src/main.rs`)

| Флаг | Назначение / диапазон |
|---|---|
| `--root <path>` | корень контента (по умолчанию `D:\Games\GlobalWarRust`) |
| `--level <name>` | уровень (`factory` по умолчанию/первый) |
| `--test-scene` | процедурная тест-сцена без ассетов |
| `--backend <auto\|vulkan\|dx12>` | `r_backend`, по умолчанию `auto`. Для окна и `gwe --headless`. Явный выбор ограничивает поиск адаптера одним API. При недоступности запуск завершается с ошибкой. Проверить выбранный API можно в строке `adapter: ... \| backend: ...` |
| `--frames N` | число кадров (0 = бесконечно) |
| `--width W`, `--height H` | размер Primary (по умолчанию 1280×720); побеждают `r_resolution`/`--resolution` |
| `--resolution WxH` | разрешение окна и целей рендера, алиас `r_resolution` (320..7680 × 240..4320); со старта из архива, на лету меняет только клиентский размер окна |
| `--window-mode <windowed\|borderless\|fullscreen>`, `--fullscreen`, `--borderless`, `--windowed` | режим окна, алиас `r_window_mode` (winit `set_fullscreen`; exclusive — по текущему размеру/видеорежиму монитора, иначе borderless) |
| `--screenshot <png>` | сохранить последний Primary-кадр и напечатать статистику пикселей |
| `--headless` | offscreen-рендер без окна (детерминированный шаг 1/60 с для `--play`/`--sim`) |
| `--no-vsync` | отключить вертикальную синхронизацию (оконный режим); с `r_vsync 1` поверхность конфигурируется явным `PresentMode::Fifo` (кадр на каждый vblank — FPS = герцовке монитора; `AutoVsync` на Vulkan давал `FifoRelaxed` без ограничения) |
| `--fps-cap N` | лимит FPS оконного цикла, 0..1000 (0 = без лимита; `r_fps_cap`); остаток бюджета кадра добирается сном + коротким спином; также пишется строка распределения времени кадра раз в ~300 кадров (avg/p95/p99/max, FPS, GPU, draws, sim/real) |
| `--fixed-time S` | заморозить часы анимации (орбита и `--play`: облака/вода/дождь, `set_time`) |
| `--profile off\|metrics\|tracy\|all` | режим профилирования (env `GWE_PROFILE`); `metrics` включает GPU-таймеры пассов |
| `--metrics-out <json>` | записать метрики CPU/GPU в JSON |
| `--npcs N` | декоративные скиннинг-NPC (по умолчанию 6) |
| `--play`, `--sim`, `--sim-agents N`, `--sim-render N`, `--sim-distance M`, `--combat` | игрок/симуляция (влияют на сцену и нагрузку) |
| `--cull-stats` | Статистика по видам. В штатном режиме `frustum + far` каждая камера отбирает геометрию мира по своему объёму видимости и дальности |
| `--cull-budget N` | Бюджет диапазонов на видимый пакет. По умолчанию 2, при 0 сохраняются точные диапазоны |
| `--no-cull` | Диагностика `all allowed`. Отключает пространственное отсечение мира, сохраняя исключения для подобранных предметов и запрещённых диапазонов в цвете и тенях |
| `--no-portal-cull` | Совместимость со старыми командами. Портальное отсечение удалено. При любом значении `r_portal_cull` рендер не строит граф секторов |
| `--view-far M` | дальняя плоскость камер всех видов, м (для `--play` по умолчанию 700) |
| `--no-statics` | не спавнить статические объекты `level.spawn` |
| `--draw-colliders` | оверлей коллайдеров `level.cform` |
| `--no-pbr` | отключить PBR-lite (bump/спекул THM) |
| `--shadows` | включить CSM-тени (по умолчанию выкл.) |
| `--shadow-res N` | разрешение карты на каскад, 256..4096 (2048) |
| `--shadow-cascades N` | число каскадов, 1..4 (2) |
| `--shadow-distance M` | дальность теней, 1..5000 м (120) |
| `--shadow-pcf N` | радиус PCF: 0 = 1×1, 1 = 3×3, 2 = 5×5 (1) |
| `--tonemap none\|reinhard\|aces\|xray` | кривая тонмапа (по умолчанию none) |
| `--exposure F` | экспозиция до тонмапа, 0..=100 (1.0) |
| `--hdr` / `--no-hdr` | HDR-конвейер (по умолчанию on) / legacy LDR |
| `--deferred` / `--no-deferred` | deferred-lite G-буфер (по умолчанию forward) |
| `--sky` / `--no-sky` | пасс неба (по умолчанию on) |
| `--weather <name>` | файл `gamedata/configs/weathers/<name>.ltx` |
| `--weather-hour HH` | час секции погоды 0..=23 (12) |
| `--weather-fx low\|high` | погодные эффекты v2 (`r_weather_fx`): `low` (по умолчанию) — выключено (0 стоимости), `high` — молнии (`thunderbolt.ltx` + `bolt_period`/`bolt_duration`), флейры (`flares.ltx`); `--no-lightning`/`--no-flares` отключают по отдельности |
| `--weather-cycle S` | часовой цикл погоды: пересэмплировать 24 секции `_00.._23` файла погоды раз в S секунд игровых суток (0 = заморожено на `--weather-hour`); `WeatherDay` + линейная интерполяция |
| `--weather-visual` / `--no-weather-visual` | мастер погодных визуалов v2 (`r_weather_visual`, по умолчанию off = нейтрально, кадр бит-в-бит прежний): высотный туман, мокрые поверхности, 2-й слой дождя, порывы |
| `--weather-fog` / `--no-weather-fog`, `--weather-fog-density F` (0..1, 0 = авто из `fog_density/fog_distance`), `--weather-fog-falloff F` (0..10), `--weather-fog-base M`, `--weather-fog-top M` | аналитический высотный туман (`r_weather_fog*`), заменяет прежний экспоненциальный туман при включении |
| `--weather-wet F` (-1 = авто из `rain_density`, 0..1 явно), `--weather-rain-layers N` (1\|2), `--weather-gust F` (0..1), `--weather-gust-period S` (0.5..60) | мокрые поверхности/2-й слой дождя/порывы (`r_weather_wet`, `r_weather_rain_layers`, `r_weather_gust*`) |
| `--weather-dynamic [seed]`, `--no-weather-dynamic`, `--weather-dynamic off` | динамическая смена погоды (`r_weather_dynamic`, по умолчанию off): выдержка 240 с / бленд 10 с между классами clear\|pasmurno\|rain\|groza по графу `weather_dynamic_graphs.ltx`, детерминированный SplitMix64 от seed (по умолчанию 1) |
| `--weather-dynamic-seed N` (0..2147483647), `--weather-dynamic-hold S` (1..3600), `--weather-dynamic-blend S` (0.5..120) | параметры dynamic-погоды (`r_weather_dynamic_seed/_hold/_blend`); состояние машины хранится в `r_weather_dynamic_state` и сейве `Weather/Time` |
| `--clouds <mode>` | система облаков: `auto` (по погоде, по умолчанию), `off` (нет облаков, нулевая цена), `legacy` (прежний 2-слойный `sky_oblaka`), `cirrus\|altocumulus\|cumulus\|mixed\|stratus\|nimbus\|storm` (фиксированный профиль), `rts` (редкие высокие перистые без теней), `cinematic` (максимум слоёв/октав, медленнее) |
| `--no-clouds` / `--clouds` | синоним `--clouds off` / включить облака (голый `--clouds` без значения — прежний тумблер) |
| `--cloud-density F`, `--cloud-opacity F` | множители покрытия и непрозрачности облаков (1.0) |
| `--cloud-shadow F` | сила теней от облаков 0..=1 (0 — теней нет, по умолчанию 1) |
| `--cloud-speed F`, `--cloud-scale F` | множитель скорости дрейфа/эволюции (1.0) и масштаба формы (1.0) |
| `--clouds-quality low\|high` | качество облаков: `low` — 1 октава и ≤ 2 слоёв, `high` — 2 октавы и до 3 слоёв (по умолчанию `high`) |
| `--water` / `--no-water` | шейдер воды для `effects\water` (по умолчанию on) |
| `--water <xray\|high>` (`--water-quality`, `--water-mode`) | режим воды: `xray` (по умолчанию, порт Wave 20B) / `high` (GWE water v2); голый `--water` = включить в текущем режиме; `low` = `xray` |
| `--camera X,Y,Z,YAW,PITCH` | свободная камера для всех видов (метры / градусы, yaw 0 = +Z; после орбиты/игрока, `--play`/`--sim` не ломает); стартовая поза для `--free-cam` |
| `--free-cam` | камера-инспектор: WASD (по направлению взгляда), A/D (стрейф), Space/Ctrl (вверх/вниз), Shift ×4, мышь (yaw/pitch, clamp ±89°), колесо — скорость 0.5..100 м/с (8 по умолчанию), Esc — отпустить/захватить курсор; орбита и `--camera`-оверрайд отключаются, время рендера идёт; с `--play` несовместим (ошибка разбора аргументов), с `--sim`/UI работает; без ввода поза не меняется (детерминированные скриншоты) |
| захват курсора по фокусу | при возврате фокуса окна (`Focused(true)`) в `--play`/`--free-cam` курсор захватывается заново, если не открыта консоль/диалог/модальное окно; открытие консоли (`~`/F10/Shift+`~`) отпускает курсор, закрытие — восстанавливает; Esc в игре снимает захват (клик/Enter возвращают) |
| `--rain` / `--no-rain` | штрихи дождя по `rain_density` (по умолчанию on) |
| `--rpreset <name>` | `minimum\|low\|default\|high\|extreme\|gw_competitive` |
| `--rspec <file>` | явный файл пресета |
| `--report-shaders` | отчёт покрытия шейдеров уровня без GPU и выход |
| `--shader-dir <dir>` | дополнительный каталог WGSL-шейдеров (ищется первым; по умолчанию `<root>/gamedata/shaders/gwe/`) |
| `--shader-cache on\|off`, `--shader-cache-clear` | кэш компиляции шейдеров в `<root>/appdata/shaders_cache/gwe/` (SPIR-V + Vulkan pipeline cache, по умолчанию on); `clear` очищает кэш при старте |
| `--sync-shaders` / `--no-sync-shaders` | копировать недостающие канонические `.wgsl` в `<root>/gamedata/shaders/gwe/` (по умолчанию вкл., существующие файлы не перезаписываются) |
| `--sync-shaders-force` / `--force-sync-shaders` | разработка: перезаписать отличающиеся `.wgsl` в `<root>/gamedata/shaders/gwe/` каноническими файлами (без флага существующие копии не трогаются) |
| `--dump-bindings`, `--bind A=B`, `--reset-bindings` | привязки ввода (`appdata/controls.ltx`) |
| `--ui`, `--ui-lang`, `--ui-lua`, `--ui-screen`, `--ui-hud`, `--hud-inventory`, `--dialog`, `--dialog-profile` | UI-оверлеи |
| `--no-audio`, `--audio-volume F`, `--items-selftest` | звук/предметы |
| `--log-level <level>` | фильтр лога (env `RUST_LOG` приоритетнее) |
| `--cvar name=value` | установить любой cvar (повторяемый; приоритет CLI > `appdata/gwe_settings.ltx` > дефолт) — см. [console.md](console.md) |
| `--console` | открыть встроенную консоль при старте (`` ` ``/`F10` — открыть/закрыть, `Esc` — закрыть) |
| `--exec "<cmd; cmd>"` / `--exec <file>` | выполнить команды консоли после инициализации (окно и `--headless`) |
| `--showfps <0\|1\|2\|3\|off\|compact\|detailed\|full>` | оверлей статистики (`r_showfps`), `F3` переключает режимы |

**Все флаги-настройки выше сводятся к cvar'ам** (`set_from_cli`, приоритет CLI
> архив `appdata/gwe_settings.ltx` > дефолт): те же значения можно менять в
рантайме из консоли (`set r_exposure 1.5`), `--cvar` или `gwe.cvars.*` из Lua.
Полная таблица cvar'ов, маппинг флагов, команды консоли и ограничения
(что требует рестарта) — [console.md](console.md).

### 7.1. Оверлей статистики (ФПС) и консоль в UI-пассе

Оверлей (`r_showfps`: `0 off | 1 compact | 2 detailed | 3 full`, `F3`,
`--showfps`, команда `stats <mode>`) — виджет `gwe-ui::build_stats_overlay` в
левом верхнем углу, тексты переформатируются не чаще 4 Гц:

- **Compact** — `FPS | frame ms (p99, max) | GPU ms (%) | draws`;
- **Detailed** — плюс строки `CPU` (encode/submit/other), `proc RAM`
  (rss/priv/peak), `proc CPU % / N thr`, `VRAM` (alloc/blocks/budget,
  tex/geom), `sim` (tick ms, Hz, agents, sim/real за 1 с), `scene`
  (vis X/Y, batches, draws, tris, details, views), `hitches` 16.7/33 мс;
- **Full** — Detailed + таблица GPU-пассов последнего снятого кадра с
  метками (`Renderer::last_gpu_passes`, только при `--profile metrics|all`)
  и спарклайн frame ms.

Источники чисел: `FrameReport` (кадр/CPU/GPU/draw calls/виды),
`Renderer::tracked_memory_mb` (tex/geom MB), `Device::allocator_report`
(wgpu 31 `generate_allocator_report`: alloc/blocks; **бюджет памяти `None`**),
`SimRuntime` (тик/агенты/`sim/real`), `CullContext::last_frame_stats`,
`DetailsSystem::frame_instances`, `SimNpcView::rendered_last`, ОС-счётчики
процесса (`GetProcessMemoryInfo`/`GetProcessTimes`/Toolhelp на Windows,
`/proc/self` на Linux; CPU % — доля одного ядра, может быть >100 %; опрос не
чаще 4 Гц). В конце прогона при включённом оверлее сводка `stats` печатается
в лог.

Консоль и оверлей рисуются в том же UI-пассе (`overlays_ui::OverlayPanels`),
что HUD/диалог/`--ui-lua` (общий `TextShaper`), и добавляют draw-вызовы только
когда видны. Проверено (1280×720, `factory`, `--fixed-time 0`):
`--showfps off` — 0 отличающихся пикселей от прогона без флага; `--console` —
панель в нижних 40 % экрана (358 400 пикселей, вне панели 0); `--showfps
detailed` — 11 544 пикселя в левом верхнем углу, `full` — 19 968;
`--cvar r_exposure=1.5` — меняет 100 % пикселей кадра; `r_shadows=1` поверх
`--deferred` — 139 713 пикселей. FPS `--play --frames 240 --no-vsync`:
351–370 без оверлея и 369–390 с `detailed` (в пределах разброса, регресса
нет).

## 8. Метрики и регрессионные прогоны

### 8.1 `frame-metrics` (`crates/gwe-tools/src/bin/frame_metrics.rs`)

Утилита на Rust (крейт `png` из общего `Cargo.lock`, внешних бинарей не требует):

```
frame-metrics [--json] [--out <file>] --quiet <a.png> [b.png]
```

Один файл: размеры, по каналам R/G/B/A и luma — min/max/mean/median; перцентили luma
p5/p50/p95; гистограмма по 16 бинам (шаг 16 LSB); доля «клиппинга» luma >250 и <5; доля
уникальных цветов не считается (для неё есть статистика `--screenshot` самого `gwe`: `mean`,
`non_clear`, `unique_colors`).
Пара файлов: средняя абсолютная разница (по R/G/B и по luma), max, MSE, PSNR, доли пикселей с
разницей >2/>4/>8/>16 LSB (по максимальному каналу), доля отличающихся пикселей.
Соглашения: luma = Rec.709 по 8-битным sRGB-значениям (`0.2126R+0.7152G+0.0722B`),
перцентили — nearest-rank `ceil(p*n)-1`, PSNR = `10*lg(255²/MSE)` (у идентичных — `inf`/`null`).

### 8.2 Сценарий-раннер `tools/w20_baseline.py`

```
python tools/w20_baseline.py --suite baseline \
    --exe <target>/release/gwe.exe --root D:\Games\GlobalWarRust \
    --out-dir <каталог>
```

* `--suite baseline` — эталонный набор (120 кадров, 1280×720, `--headless --fixed-time 1.0
  --no-vsync`): `factory` день `--play` с `--weather weather_default_clear` (без теней и с
  `--shadows`), `--deferred`, `--no-sky`, `--no-water`, `--no-clouds`, `--weather
  weather_default_rain` (и `--no-rain`), `weather_default_groza`, `weather_default`,
  `--rpreset high/default/low/extreme` (с и без погоды), `labx8` (forward/`--deferred`/
  `--rpreset high`). Сохраняет PNG, `--metrics-out` JSON, логи, `baseline.json` (полные
  числа + `frame-metrics` по каждому PNG + попарные diff по A/B-парам) и сводку
  `summary.md`.
* `--suite final` — финальный набор производительности (240 кадров, `--no-vsync
  --profile metrics`, оконный режим): forward/deferred для `factory --play`, `--shadows`,
  rain, groza, `labx8 --shadows`, `--rpreset high/default/low/extreme`, sim 1000 (forward/
  deferred), sim 10000 с `--view-far 900`, headless sim 1000/10000 (контроль tick/grounded).
* Полезные ключи: `--only name1,name2`, `--frames`, `--width/--height`, `--metrics-bin`,
  `--timeout`.

Скриншоты эталонного набора складываются в `out-dir`; при `--headless` кадр почти
детерминирован (остаточный шум анимации NPC ~0.02 LSB mean abs diff). Для регрессий «до/после»
сравнение одного и того же сценария делать через `frame-metrics`.

## 9. Финальные замеры волны 20 (20C)

Release-сборка, 1280×720, 240 кадров, `--no-vsync --profile metrics --no-audio`, оконный
режим. Пассы — avg мс по `gpu pass` (в таблице — только `Primary`; пассы `ScopeLens` и
`RearView` есть в `baseline.json`); ΣGPU — сумма avg всех пассов всех видов (Primary +
ScopeLens + RearView + Present).

| Сценарий | Пассы Primary (avg мс) | ΣGPU, мс | CPU кадра, мс | Draw calls | FPS | G-buffer, МБ |
|---|---|---|---|---|---|---|
| factory `--play` forward | Scene 0.1850, Composite 0.0091 | 0.3817 | 1.068 | 1707.5 | 429.0 | — |
| factory `--play` deferred | GBuffer 0.1939, Lighting 0.0166, Sky 0.0048, Transparent 0.0055, Composite 0.0084 | 0.4585 | 1.076 | 1710.0 | 426.7 | 24.76 |
| factory `--play --shadows` forward | Shadow 0.2759, Scene 0.2439, Composite 0.0091 | 0.9972 | 1.368 | 3926.0 | 328.1 | — |
| factory `--play --shadows` deferred | Shadow 0.2765, GBuffer 0.1773, Lighting 0.0372, Sky 0.0055, Transparent 0.0056, Composite 0.0087 | 0.9665 | 1.267 | 3928.5 | 345.2 | 24.76 |
| factory `--play --shadows` rain (forward) | Shadow 0.2807, Scene 0.2565, Composite 0.0090 | 1.0163 | 1.383 | 3928.5 | 316.3 | — |
| factory `--play --shadows` rain (deferred) | Shadow 0.2771, GBuffer 0.1793, Lighting 0.0370, Sky 0.0071, Transparent 0.0170, Composite 0.0090 | 0.9907 | 1.629 | 3931.0 | 292.4 | 24.76 |
| factory `--play --shadows` groza (forward) | Shadow 0.2772, Scene 0.2627, Composite 0.0100 | 1.0348 | 1.381 | 3928.5 | 321.3 | — |
| factory `--play --shadows` groza (deferred) | Shadow 0.2907, GBuffer 0.1829, Lighting 0.0370, Sky 0.0064, Transparent 0.0186, Composite 0.0096 | 1.0190 | 1.413 | 3931.0 | 318.2 | 24.76 |
| labx8 `--play --shadows` forward | Shadow 0.1101, Scene 0.0702, Composite 0.0084 | 0.3450 | 0.685 | 919.7 | 757.5 | — |
| labx8 `--play --shadows` deferred | Shadow 0.1070, GBuffer 0.0497, Lighting 0.0267, Sky 0.0100, Transparent 0.0038, Composite 0.0093 | 0.3701 | 0.762 | 922.2 | 714.3 | 24.76 |
| factory `--play --rpreset high` (forward) | Scene 0.1931, Composite 0.0094 | 0.3916 | 1.000 | 1707.5 | 456.1 | — |
| factory `--play --rpreset default` | Scene 0.1937, Composite 0.0094 | 0.3988 | 1.031 | 1707.5 | 447.7 | — |
| factory `--play --rpreset low` | Scene 0.1920, Composite 0.0093 | 0.3931 | 0.989 | 1707.5 | 461.1 | — |
| factory `--play --rpreset extreme` | Shadow 0.3685, Scene 0.3369, Composite 0.0094 | 1.2385 | 1.214 | 4238.5 | 361.1 | — |
| sim 1000 `--play --combat` forward | Scene 0.2467, Composite 0.0101 | 0.4955 | 1.050 | 1870.5 | 359.2 | — |
| sim 1000 `--play --combat` deferred | GBuffer 0.2503, Lighting 0.0169, Sky 0.0054, Transparent 0.0093, Composite 0.0087 | 0.5780 | 1.000 | 1873.0 | 368.9 | 24.76 |
| sim 10000 `--view-far 900` forward | Scene 0.3922, Composite 0.0094 | 0.8952 | 1.582 | 2403.8 | 177.5 | — |

(Полная таблица по всем видам, включая ScopeLens/RearView, — в `baseline.json` раннера и в
отчёте волны 20C; там же пассы Shadow/Scene/GBuffer/Lighting/Sky/Transparent по каждому
виду.)

Контроль регрессий симуляции (headless, 240 кадров):

| Сценарий | Tick avg / p95, мс | Grounded |
|---|---|---|
| sim 1000 (headless) | 1.151 / 1.618 | 99.8% |
| sim 10000 (headless) | 5.387 / 6.226 | 99.9% |

Память G-буферов: **24.76 МБ** на 1280×720 (все три вида; Primary 21.09 МБ); forward
дополнительной памяти не требует. Deferred на текущей сцене даёт примерно паритет по GPU
(ΣGPU 0.46 vs 0.38 мс на `factory --play` без теней; 0.97 vs 1.00 мс с тенями; на `labx8`
0.37 vs 0.35 мс) — выигрыш проявится на сценах с большим overdraw/тяжёлым фрагментным
шейдингом; на текущих сценах основной вклад — вершины/тени.

Скриншоты набора (1280×720, статистика из вывода `gwe` `--screenshot`):

| Файл | Сценарий | mean RGB | non_clear | unique_colors |
|---|---|---|---|---|
| `w20c_clear.png` | factory `--play --weather weather_default_clear` (fixed-time) | (82.9, 79.5, 76.7) | 99.9% | 54401 |
| `w20c_clear_shadows.png` | factory `--play --shadows --weather weather_default_clear` | (75.7, 72.7, 70.8) | 99.9% | 53316 |
| `w20c_forward.png` | factory `--play --shadows` | (74.1, 73.8, 74.6) | 99.9% | 41488 |
| `w20c_deferred.png` | factory `--play --shadows --deferred` | (74.1, 73.7, 74.5) | 99.9% | 39217 |
| `w20c_rain.png` | factory `--play --shadows --weather weather_default_rain` | (69.1, 65.2, 61.1) | 99.9% | 44545 |
| `w20c_groza.png` | factory `--play --shadows --weather weather_default_groza` | (69.3, 65.5, 61.4) | 99.9% | 45345 |
| `w20c_labx8.png` | labx8 `--play --shadows` | (145.8, 132.9, 109.1) | 99.8% | 62076 |
| `w20c_labx8_deferred.png` | labx8 `--play --shadows --deferred` | (145.8, 132.9, 109.1) | 99.8% | 58673 |
| `w20c_rpreset_high.png` | factory clear + `--rpreset high` (X-Ray кривая) | (61.1, 59.0, 57.9) | 99.9% | 44434 |
| `w20c_rpreset_high_reinhard.png` | то же с `--tonemap reinhard` (до 20C) | (53.5, 51.9, 51.1) | 99.9% | 26294 |
| `w20c_rpreset_low.png` | factory clear + `--rpreset low` | (37.7, 36.7, 37.2) | 99.9% | 20215 |

Попарные diff (frame-metrics): deferred vs forward — mean 0.12–0.25 LSB, PSNR 48.7–55.5 dB,
>4 LSB ≤ 0.25%; `--no-water` vs clear — 0.04 LSB mean / 0.5% >2 LSB; `--no-clouds` vs clear —
0.85 LSB / 10.6% >2 LSB; `--no-rain` vs rain — 1.38 LSB / 25.2% >2 LSB; `--no-sky` vs clear —
8.77 LSB / 12.0% >2 LSB; `--rpreset high` (X-Ray) vs clear — 23.60 LSB mean / 98.7% >2 LSB.

Проверка неизменности дефолта после правок 20C (`--play --shadows --weather
weather_default_clear`, `--headless --fixed-time 1.0`, 120 кадров): mean RGB до/после
совпадает до 0.1 (`(75.7, 72.7, 70.8)`), mean abs diff 0.025 LSB (остаточный шум анимации
NPC), PSNR 53.2 dB.

## 10. Ограничения

* Нет эталонных кадров X-Ray (RenderDoc-дампы `captures/` и `screenshots/` пусты) — сверка
  только численная, по формулам и конфигам; сравнение с реальным кадром GW требует отдельного
  прогона с RenderDoc.
* `--rpreset` применяет 6 ключей из 87; остальные (SSAO, bloom, DOF, MSAA, wet, LOD/анизо,
  параметры тонмапа и т.д.) зарезервированы.
* Из r3 не перенесены SSAO, volumetric, min/max-SM, GI, динамические мокрые поверхности,
  MSAA, bloom/luminance, DOF/distortion/gasmask/nightvision, TSM, 3D-флюид, мягкая вода и
  distort-копия, пена, `.seq`-анимации, частицы, снег; молнии/флейры и часовой цикл сделаны в
  режиме `--weather-fx high` (§6.5), переходы `environment.ltx` — нет.
  Мягкая вода (глубина/кромка/пена) есть только в собственной воде `--water high`
  (§6.3), в `xray`-порту её по-прежнему нет.
* Deferred-lite не быстрее forward на текущих тестовых сценах (см. §9) — выигрыш ожидается
  на сценах с большим числом перекрытий (overdraw) и тяжёлым фрагментным шейдингом.

## 11. Уровневая геометрия: инстансы деревьев, заглушки материалов, detail террейна (волна 22)

Исправлены три дефекта визуала уровней по диагностике `factory` (разделы 2/6/7 отчёта).

### 11.1. Инстансы деревьев (`MT_TREE_ST` / `MT_TREE_PM`)

* `gwe-assets-xray/src/ogf.rs`: `OGF_TREEDEF2` (104 байта: `Fmatrix xform` 16×f32 + `c_scale[5]` +
  `c_bias[5]`) разбирается в `OgfFile::treedef: Option<OgfTreeDef>`, `OGF_SWICONTAINER` (id элемента
  `fsL_SWIS` в `level.geom`) — в `OgfFile::swicontainer: Option<u32>`; длины `treedef2_len` /
  `swicontainer_len` сохранены. `OgfTreeDef::{transform_point, transform_dir, transform_normal}`:
  строка 3 матрицы — перенос (`Fmatrix`, row-vector), нормаль — inverse-transpose верхнего 3×3
  (сингулярная матрица — фолбэк на `transform_dir`).
* `gwe-assets-xray/src/level.rs`: `LevelVisual::tree_swi_window(geom)` (SWI-элемент по `swicontainer`,
  ближайшее окно `sw[0]`) и `active_index_range_in(geom)` — как `active_index_range`, но `MT_TREE_PM`
  режется по ближайшему окну (X-Ray `FTreeVisual_PM::Render`: `vBase`, `SW.num_verts`,
  `iBase + SW.offset`, `SW.num_tris`).
* `gwe-app/src/level.rs` + `gwe-app/src/level_tree.rs`: деревья больше не проходят дедупликацию по
  `(vb_id, ib_id)` (раньше отбрасывалось 2934 из 3112 инстансов); каждый инстанс получает собственную
  world-space копию своего вершинного среза (позиции — `transform_point`, нормали — `transform_normal`,
  UV/lightmap-UV без изменений), индексы перебазируются на копию. `MT_TREE_PM` копирует
  `sw[0].num_verts` вершин окна и эмитит только индексы окна. Запись `VisualDrawRef` есть у каждого
  визуала-дерева, инвариант `mapped_indices == indices.len()` сохранён. Строка отчёта загрузки:
  `tree instances: 3112 baked in world space (2126243 vertices transformed with OGF_TREEDEF2,
  0 without usable transform, 0 bbox mismatches vs OGF_HEADER, max per-axis diff 0.001 m)`.
* `gwe-app/src/cull.rs`: убран костыль `±1e9` для 178 «локальных» деревьев и счётчик
  `local_space_visuals` (теперь всегда 0). Движок отбирает деревья по объёму видимости и дальности, как остальную геометрию.
  bbox трансформированных вершин совпадает с мировым `OGF_HEADER` (X-Ray `vis.box`).

Числа на `factory` (было → стало):

| Метрика | До | После |
|---|---|---|
| отрисовано инстансов деревьев | 178 (в локальных координатах у (0,0,0)) | **3112** (2044 `TREE_ST` + 1068 `TREE_PM`) |
| `TREE_PM`: пропущено индексов других LOD-окон | 0 (рисовался весь контейнер) | 17 266 491 (окно `sw[0]`) |
| вершин в мире (`world mesh`) | 2 890 811 | 5 017 054 (+2 126 243, +73.6 %) |
| индексов | 6 998 976 | 11 449 950 (+4 450 974, +63.6 %) |
| треугольников | 2 332 992 | 3 816 650 (+63.6 %) |
| VB GPU (с `level.spawn`-статикой) | 115 643 960 Б | 200 693 680 Б (+81.1 МиБ) |
| IB GPU | 27 997 632 Б | 45 801 528 Б (+17.0 МиБ) |
| геометрия GPU всего | 137.0 МиБ | 235.2 МиБ (+98.1 МиБ, +71.6 %) |
| текстуры | 860 (361.8 МБ) | 861 (362.1 МБ, +detail 512²) |
| батчи / материалы рендера | 946 / 946 | 1013 / 967 (+67; +64 светлмапнутых stub, +1 прозрачный) |
| загрузка уровня (CPU) | 1632.5 мс | 1761.9 мс (+7.9 %) |
| 240 кадров `--play --npcs 0 --no-vsync` | 668.9 FPS, CPU 1.007 мс, 1692.5 DC | 518.8 FPS (−22.4 %), CPU 1.367 мс, 1765.5 DC (+4.3 %) |

Цена — бэкинг вершин (без правок `gwe-render`); GPU-инстансинг по матрице из `TREEDEF2` (один draw на
диапазон) убрал бы +2.13 млн вершин, но требует per-instance буфера/группы биндинга в рендере
(отчёт §2.5). Дедуп точных дублей треугольников для деревьев отключён (у каждого инстанса свои
вершинные id; раньше 934 671 «дубль» был именно общими диапазонами деревьев).

* **UV и нормали `mu_model`-буферов (SHORT4, VB 0..3).** Эти буферы (все 3112 tree-инстанса, включая
  пропсы/грузовики вроде `veh\veh_molokovoz`, `veh_gaz66`, `veh_zil`) декларацией
  `OGF_GContainer_Vertices.hpp:92-100` имеют `TEXCOORD0 SHORT4`, а X-Ray-шейдеры `deffer_tree_*.vs` читают их
  как `int4 tc` и масштабируют `tc * consts`, `consts = 1/(32768/16) = 1/2048` (`FTreeVisual_quant`);
  нормали — `unpack_bx4` (`4v − 2`). Раньше GWE декодировало их как обычный `SHORT2` (`* 32/32768`, плюс
  добавка `du/dv` из alpha TANGENT/BINORMAL) и нормаль `2v−1` → UV в 2 раза крупнее, атлас грузовиков/деревьев
  сэмплился не в свою область («другие текстуры» на колёсах/бампере). Исправлено: при `uv.type_ == 7`
  (`SHORT4`) UV = `short * 16/32768` без `du/dv`, нормаль = `4v − 2`; тест
  `mu_model_short4_uv_and_bx4_normals_decode_like_xray_tree_shader`. Остальные 8926 визуалов (SHORT2/float,
  VB 4..45) не затронуты. Скриншот: `w23_truck_after.png` (камера `170.5,3.5,-137.5,-135,-8`).

### 11.2. Материалы с отсутствующей базовой текстурой

* `level.rs`: ключи, чья базовая текстура не найдена (68 ключей / 33 базовых имени на `factory`:
  `mtl\mtl_colored_alum`, `wind\wind_j05a`, `ston\ston_white_wall_a`, …), больше не схлопываются в
  пустой identity: сохраняется `MaterialSpec` (светлмапа + hemi, `lightmap_base_uv`, blend, water), а
  вместо базы подставляется общая заглушка — отдельный identity `...|stub|lm=…|bl=…`
  (`stub_identity_suffix`). Alpha-blend/alpha-test/additive и светлмапа у таких поверхностей сохранены.
* В `log::warn!` и отчёт загрузки выводится ограниченный список имён (до 12 имён + `(+N more)`), а не
  только счётчик.
* Заглушка: если в корне есть `textures/ed/ed_not_existing_texture.dds` (X-Ray
  `CRender::texture_load`), берётся она, иначе прежняя 8×8 серая (`stub_texture`). В тестовом корне
  файла нет — используется серая (в отчёте `shared stub (8x8 grey; ...)`).
* Результат на `factory`: 68 stub-батчей (64 со светлмапой, 1 alpha-blend), всего 1013 батчей
  (946 → 1013, +67); лимит u16-батчей (`65535`) не затронут.

### 11.3. Detail-текстура террейна

* Причина «мыла»: база `terrain\terrain_la_metal-works` — 2048² на ~600 м (0.293 м/тексель), а `.thm`
  у неё нет (`levels/factory/terrain/` содержит только базу и `_lm`), поэтому `detail_name` /
  `detail_scale` не подключались.
* Теперь для террейновых батчей (`levels\*`, `lightmap_base_uv`) при отсутствии THM-detail
  подставляется нейтральная тайлящаяся карта `textures/detail/detail_asfalt_det1` (512² DXT5; среднее
  ровно 0.5 — множитель `2 * detail` в шейдере нейтрален по яркости; фолбэк-кандидаты
  `detail_earth_det1`, `detail_dirt_det1`, `detail_beton_det1`) с `detail_scale = 16`.
  `detail_scale` — UV-множитель (`tcdbump = uv * detail_scale` в X-Ray); 16 тайлов на базовый UV
  уровня дают 13.6 тексель/м (≈ 0.073 м/тексель, в 4 раза плотнее базы). Для сравнения, THM GW:
  `8` у обычных материалов, `64..170` у `textures/terrain/*.thm`.
* Шейдерный путь (`gwe-render/src/shaders.rs`) не менялся: `albedo *= 2 * (d * mix + 0.5 * dtl)` с
  затуханием к нейтрали к 50 м — подходит без правок рендера.
* Проверка (`--camera 265.9,16.5,278,45,-10.7`, террейн в упор): средняя яркость не изменилась
  (94.8/92.0/87.4 до и после), уникальных цветов 48 178 → 75 057 (+56 %), max 166 → 201; detail,
  выключенный в тестовой сборке, даёт картинку «до» (mean abs diff 0.36 LSB, 5.8 % пикселей).
* `level.details` (`CDetailManager` — объекты травы/кустов) по-прежнему не читается — отдельная
  задача (отчёт §6.3 п.2).

### 11.4. Метрики скриншотов before/after (`frame-metrics`)

| Пара (before → after) | mean abs diff, LSB | PSNR, дБ | >2 LSB | >8 LSB | изменившихся пикселей |
|---|---|---|---|---|---|
| деревья (`--camera 120,12,62,137.4,-8.4`) | 32.57 | 14.27 | 64.9 % | 55.0 % | 69.4 % |
| террейн в упор (`--camera 265.9,16.5,278,45,-10.7`) | 3.28 | 29.90 | 28.6 % | 17.2 % | 33.5 % |
| заглушки + террейн (`--camera 185.8,18.9,5,30,-15`) | 52.32 | 11.96 | 78.8 % | 76.6 % | 79.7 % |

Скриншоты: `w22_level_trees_{before,after}.png`, `w22_level_terrain_{before,after}.png`,
`w22_level_nearstub_{before,after}.png` (scratch волны).

## 12. Шейдеры: внешние файлы WGSL, препроцессор, кэш компиляции (план 42)

Для Direct3D 12 GWE передаёт wgpu исходный WGSL после препроцессора.
Кэш готового SPIR-V для Vulkan содержит `PointSize`, который не поддерживает
генератор HLSL. Выбор пути зависит от фактического адаптера, включая режим `auto`.

* **Где лежат.** Канонические шейдеры находятся в `gwe/shaders/gwe/*.wgsl` (`world`, `world_gbuffer`,
  `scene`, `scene_gbuffer`, `skinned*`, `shadow*` (`shadow`, `shadow_alpha`, `shadow_common`, `shadow_block`,
  `shadow_skinned*`, `shadow_alpha_skinned*`), `lighting`, `sky`, `sky_sampling`, `water_xray`, `water_high`, `water_depth_copy`,
  `rain`, `rain_cover`, `cutaway`, `lightning`, `bullet_fx`, `ui`, `quad`, `tonemap_quad`, `tonemap_finish`, `finish_identity`, `env`, `clouds_common`,
  `cloud_sky`, `cloud_sky_functions`, `cloud_shadow`, `water_sky`, `details`). Движок читает их из ресурсов игры: `<root>/gamedata/shaders/gwe/*.wgsl`
  (у нас `D:\Games\GlobalWarRust\gamedata\shaders\gwe\`). Порядок поиска: `--shader-dir` →
  `<root>/gamedata/shaders/gwe/` → `<exe_dir>/shaders/gwe/` → `gwe/shaders/gwe` репозитория (тесты/разработка)
  → ошибка с именем файла. При старте недостающие канонические файлы копируются в
  `<root>/gamedata/shaders/gwe/` (существующие не перезаписываются; `--sync-shaders`/`--no-sync-shaders`).
  HLSL X-Ray (`gamedata/shaders/r3|gl|shared`) движок не читает.
* **Препроцессор** (`gwe-render/src/shader_files.rs`, 548 строк): `#include "env.wgsl"` (рекурсивно, лимит
  глубины 16, цикл — ошибка с файлом/строкой), `#if hdr` / `#if !hdr` / `#else` / `#endif` с вложенностью,
  подстановка `{{var}}` (`group`, `cloud_binding`, …); ошибки с `файл:строка`. Публичные Rust-функции
  (`world_wgsl()`, `water_high_wgsl(hdr)`, `cloud_sky_wgsl(n)` …) остались тонкими обёртками над загрузчиком:
  `shaders.rs` 2317 → 668 строк, `water.rs` 670 → 341, `clouds_wgsl.rs` 810 → 686.
* **Кэш компиляции** (`gwe-render/src/shader_cache.rs`, 331 строка; каталог `<root>/appdata/shaders_cache/gwe/`,
  ключ = FNV-1a64 от версий naga/wgpu, имени файла, `hdr`, vars, adapter/driver и препроцессированного текста):
  * **SPIR-V**: при промахе naga parse+validate → `naga::back::spv` → `<stem>-<hash>.spv` + `.json`; при
    совпадении — `ShaderSource::SpirV` / `create_shader_module_passthrough` (wgpu `Features::PASSTHROUGH_SHADERS`,
    Vulkan, naga не участвует);
  * **Vulkan `PipelineCache`** (`Features::PIPELINE_CACHE`): `pipeline_cache.bin` (≈560 КБ) читается при
    создании устройства (`create_pipeline_cache` с прежним блобом), передаётся во все пайплайны, сохраняется
    при `Drop(Renderer)` и раз в 30 с;
  * битый/устаревший элемент удаляется и пересобирается; в лог — строка `renderer: shaders … hits/misses`.
* **Замер** (GPU-тест `renderer::tests::shader_cache_cold_populates_and_warm_run_hits`, профиль test): холодный
  `Renderer::new` **362.0 мс** (13 misses, 163 348 Б SPIR-V), тёплый **19.2 мс** (13 hits, 0 misses) — ~19×.
  `pipeline_cache.bin` после `Drop` — 560 014 Б, читается следующим запуском.
* **Флаги:** `--shader-dir <dir>`, `--shader-cache on|off` (on), `--shader-cache-clear`,
  `--sync-shaders`/`--no-sync-shaders` (on).
* **RHI (аддитивно):** `gwe_rhi::ShaderSource::SpirV { words, entry_points }`,
  `Device::set_pipeline_cache(&[u8]) -> bool`, `Device::pipeline_cache_data() -> Option<Vec<u8>>`;
  `gwe-render` — зависимость `naga 31.0.1` (`wgsl-in`, `spv-out`), `gwe-rhi-wgpu` — фича `spirv` и запрос
  `PASSTHROUGH_SHADERS`/`PIPELINE_CACHE` при наличии.
* **Тесты:** `gwe-render/tests/shader_files_tests.rs` (8: поиск, include, if/else, цикл, синк, ошибки),
  `shader_cache_tests.rs` (5: SPIR-V для всех 26 вариантов шейдеров, ключи, битый кэш), GPU-тест холодный/тёплый;
  `gwe-render` lib 106, `gwe-rhi` 3, `gwe-rhi-wgpu` 3.

## 13. Примятие травы (trample)

Простая визуальная физика примятия травы (`level.details`) при контакте с игроком, декоративными NPC и
агентами симуляции: **на каждый инстанс травы считается CPU-изгиб** (`bend: vec2<f32>` в потоке
инстансов), без GPU-цикла по массиву трамплеров и без uniform-массива.

* **Модуль и поле следов** (`crates/gwe-app/src/trample.rs`): `TrampleField` — до
  `MAX_FOOTPRINTS = 96` круглых следов `Footprint { x, z, radius, strength }` (переиспользуемый `Vec`,
  аллокаций в кадре нет).
  * `begin(time)`: `dt = clamp(time - last_time, 0, 0.1)`; прочность каждого следа убывает на
    `dt / RECOVERY_SECS` (`RECOVERY_SECS = 2.5` с — свежий след полностью исчезает за ~2.5 с);
    обнулившиеся следы удаляются.
  * `add(feet, cam, radius)`: нечисловые значения и `radius <= 0` игнорируются; след дальше
    `TRAMPLE_CULL_DIST = 45` м по XZ от камеры (больше максимального радиуса деталей 60 м) не
    добавляется. Если существующий след ближе `STEP_MERGE = 0.18` м к точке стопы — он
    обновляется (переносится в точку стопы, `strength = 1`, новый радиус); иначе добавляется новый
    след. При переполнении (96) вытесняется самый слабый след (при равенстве — самый старый).
    Идущая сущность оставляет за собой затухающий шлейф следов, который восстанавливается.
  * `bend_at(x, z)`: сумма по следам в радиусе: `infl = strength * (1 - d/radius)^2`, направление —
    нормализованное `(инстанс - след)` в XZ (при `d < 1e-3` берётся `(1, 0)`), накопление
    `dir * infl`, длина результата ограничена `1.0` (`1.0` = полное примятие). Пустое поле сразу
    возвращает `[0, 0]`.
* **Радиусы:** игрок — `TRAMPLE_RADIUS_PLAYER = 0.55` м, декоративные NPC и агенты симуляции —
  `TRAMPLE_RADIUS_ACTOR = 0.45` м.
* **Источники трамплеров** (`crates/gwe-app/src/main.rs`, оба цикла — оконный и headless): перед
  `DetailsSystem::update` вызываются `begin_tramplers(t)`, затем `add_trampler` для игрока (позиция
  `player.controller.player.position`) и `add_actor_trampler` для каждого агента `sim.agent_count()` /
  `agent_position(i)` (когда активен `sim_view`) либо для каждого декоративного NPC
  (`NpcSystem::actor_positions()`). Камера для отсечения по расстоянию — первая вью рендерера.
  Если детали выключены (`--details off` / нет `level.details`), всё это — no-op.
* **Применение к инстансам** (`crates/gwe-app/src/details.rs`): `DetailsGather::gather(..., &trample)`
  при загрузке видимых инстансов в бакеты моделей пишет
  `DetailInstanceGpu::bend = trample.bend_at(inst.pos_x, inst.pos_z)` (по одному `bend_at` на видимый
  инстанс, без выделений памяти; без трамплеров все `bend == [0, 0]` и геометрия идентична прежней).
  Инстанс в `gwe-render` (`details_render.rs`) вырос до **40 Б**: `pos(3f) scale yaw hemi sun wave
  bend(2f)`, stride `DETAIL_INSTANCE_STRIDE = 40`, `DETAIL_INSTANCE_FLOATS = 10`, атрибут вершины
  `@location(8)` `Float32x2` со смещением 32 (шаг `Instance`); первые 32 байта не изменились.
  В `stats_line` добавлено число живых следов (`| N footprints`).
* **Шейдер** (`shaders/gwe/details.wgsl`, `InstIn.@location(8) bend: vec2<f32>`): после поворота и
  масштаба, **до** ветрового колыхания, если `length(bend) > 1e-4` и `local.y > 0`:
  `dir = normalize(bend)`, `amt = clamp(length(bend), 0, 1)`, `ang = amt * 1.15` рад (≈66° при полном
  примятии), `h = max(local.y, 0)`;
  `local = (local.x + dir.x·h·sin(ang), h·cos(ang), local.z + dir.y·h·sin(ang))`. Основание остаётся
  в `inst.pos`, стебель наклоняется от следа, высота уменьшается на `cos`. Ветровое колыхание
  считается по уже изогнутому `local` (меньшая `h` — меньше амплитуда), нормаль — тоже по изогнутому
  `local`. Копия канонического файла синхронизирована с `D:\Games\GlobalWarRust\gamedata\shaders\gwe\details.wgsl`
  (побайтно, остальные шейдеры не трогались).
* **Стоимость (замер на `factory/level.details`, test-профиль, 1920×1080):** всего 471 827 инстансов,
  плотная ячейка 189, камера над ней — 3 936 видимых инстансов на вью. `gather` без следов —
  **0.023 мс**, с 96 живыми следами (максимум) — **0.370 мс** (+0.346 мс на вью; примято 112 из 3 936
  инстансов). В обычной игре следов единицы (игрок + NPC/агенты): рост стоимости — доли сотых мс.
  Без следов (`TrampleField` пуст) `bend_at` выходит сразу и стоимость равна прежней.
* **Отсечение под водой** (`crates/gwe-app/src/details.rs`, `water_field.rs`): инстансы травы, чьё
  основание (`[pos_x, pos_y, pos_z]`, `y = slot.y_base()`) лежит ниже поверхности воды
  (`WaterField::is_below_surface` с запасом `WATER_DETAIL_MARGIN = 0.02` м), отбрасываются в
  `DetailsGather::gather` до загрузки в бакеты — стебли больше не пробивают поверхность воды тёмными
  линиями. Поле воды строится из батчей `effects\water` уровня (горизонтальные треугольники,
  альфа-блендинг, сетка 1 м) и передаётся в `DetailsSystem::load(..., &assets.water)`; пустое поле
  отключает отсечение (ранний выход, ни одной выборки). Замер на `factory`: 6 816 из 471 827 баз
  (1.44 %) под водой; камера у пруда — 1 442 видимых инстанса без отсечения / 1 051 с ним (−391),
  камера на суше — 3 936 / 3 936 (0).

* **Ограничения:** примятие — чисто визуальный изгиб (без физики и без влияния на коллизии);
  работает только для инстансов `level.details` (трава/мелкая растительность) и только для
  одномешевых detail-моделей; `y` стопы не учитывается (следы чисто в XZ, рельеф не семплится);
  шлейф остаётся только если шаг сущности за кадр больше `STEP_MERGE = 0.18` м (при ходьбе быстрее
  ~11 м/с или при телепортах).

## 14. Cutaway-окклюзия (план 39)

Скрытие геометрии, закрывающей выбранную сущность от камеры (крыши/потолки над NPC, игроком или агентом симуляции): приложение кастует лучи от цели по миру физики, рендерер вырезает фрагменты мира в сферах вокруг точек попадания. По умолчанию выключено (`cutaway = 0`).

**Слои:**
* **Рендер-ядро** (`crates/gwe-render/src/cutaway.rs`, `shaders/gwe/cutaway.wgsl`): `CutawaySettings { enabled, mode, alpha, radius, casts, recast_ms, max_targets, max_points, max_height }` (дефолт: выкл, `Dither`, `alpha 0.75`, `radius 1.5` м, `Both`, `recast_ms 50`, `max_targets 8`, `max_points 32`, `max_height 60` м); `CutPoint { center, radius, wall }`; `CutawayUniform` (544 Б: `params`, `height`, `points[32]`) на `@group(1) @binding(8)` (`world_texture_layout`) — общий для всех мировых материалов, без переключения bind group на draw. `Renderer::set_cutaway_settings` / `set_cutaway_points` копируют значения в переиспользуемые буферы и загружают на GPU только при изменении. `cutaway.wgsl` включается в `world.wgsl` (forward Scene) и `world_gbuffer.wgsl` (deferred-lite G-буфер): в начале `fs_main` вызывается `cutaway_discard(world_pos, frag_xy, normal)`; при `params.x < 0.5` (0 точек) ранний `return false` — кадр бит-в-бит как без cutaway. `fade = max_i (1 − smoothstep(0.65 r, r, d))`; режим `hide` — `discard` при `fade > 0`; `dither` — экранная сетка Байера 4×4 (`threshold < fade * alpha`). Тени (depth-only shadow pass) `cutaway.wgsl` не включают — не вырезаются.
* **Приложение** (`crates/gwe-app/src/cutaway_app.rs`): `CutawayApp::frame(...)` вызывается каждый кадр окна и headless сразу после установки камер (до куллинга и деталей):
  * читает cvar'ы `cutaway*` (`options_from_cvars`; не через `RuntimeCvars` — смена значения применяется со следующего кадра);
  * мир физики: при `--sim` — общий мир `WorldSim` (`sim.sim.physics`), иначе собственный мир игрока (`PlayerSystem::physics_world`, `--play`); без мира целей/сфер нет;
  * цели: `--cutaway-entity` (повторяемый список; `player`, `npc:<i>` — индекс в `NpcSystem::actor_positions()`, `agent:<i>` / `sim:<i>` — индекс агента `WorldSim`, голый `<i>` — агент при `--sim`, иначе NPC; дубликаты отбрасываются, порядок сохраняется) и `cutaway_all_npcs = 1` — добавляет живых NPC/агентов, ближайших к камере, в оставшиеся слоты; всего ≤ `cutaway_max_targets` (≤ 8); позиция агента симуляции переводится из центра капсулы в ступни (`− CAPSULE_CENTER`);
  * перекаст: первый кадр после включения, затем по таймеру `cutaway_recast_ms` (0 — каждый кадр), при сдвиге любой цели > `TARGET_MOVE_EPS = 0.25` м или смене настроек (`RecastKey`: enabled, all_npcs, radius, casts, max_height, max_targets, max_points). При `cutaway = 0` лучи не кастуются, рендереру один раз отправляются выключенные настройки и пустой список;
  * лучи (`PhysicsWorld::cast_ray_world` по геометрии уровня) из точки на `TARGET_ORIGIN_HEIGHT = 1.0` м выше ступней цели: `up` — вертикально вверх на `cutaway_max_height`; `camera` — к позиции Primary-камеры на длину `dist − CAMERA_RAY_MARGIN (0.1)` м; `both` (по умолчанию) — оба; для закрытой линии взгляда добавляются обратный луч и до одного запроса между крайними поверхностями, совпадающие ближе `POINT_DUPLICATE_EPS = 0.05` м схлопываются, точек не больше `cutaway_max_points` (≤ 32);
  * загрузка в рендерер только при изменении (`upload`), буферы переиспользуются — аллокаций в кадре нет;
  * счётчики (`CutawayStats`): перекасты, лучи, точки, длительность последнего перекаста (мкс); строка `cutaway: on — ...` в лог при включении и сводка `cutaway: N recast(s), M cast(s), P point(s), last recast X us` в конце прогона (при `recasts > 0`).
* **CVar'ы / CLI / консоль:** см. [console.md](console.md) §2 «Cutaway-окклюзия», §3 и §5: `cutaway`, `cutaway_mode`, `cutaway_alpha`, `cutaway_radius`, `cutaway_rays`, `cutaway_recast_ms`, `cutaway_max_height`, `cutaway_max_targets`, `cutaway_max_points`, `cutaway_all_npcs`; флаги `--cutaway`, `--no-cutaway`, `--cutaway-*`, `--cutaway-entity`; консоль `cutaway [on|off|mode|alpha|radius|rays|recast|max-height|max-targets|max-points|all-npcs] [value]`.
* **Шейдеры в корне игры:** `cutaway.wgsl`, `world.wgsl`, `world_gbuffer.wgsl` — канонические копии из `shaders/gwe/` синхронизированы в `D:\Games\GlobalWarRust\gamedata\shaders\gwe\` вручную (SHA-256 совпадают).
* **Тесты:** `gwe-render` — `cutaway::tests` (11 CPU/naga + 3 GPU 1280×720: `hide`/`dither`, 0 точек = 0 отличий пикселей), lib 160 + `shader_files_tests` 8 + `shader_cache_tests` 5; `gwe-app` — `cutaway_app::tests` (7), `cvars_app::tests::cutaway_flags_map_to_cvars`, `console_host` (`cutaway`: статус/тумблеры/режим), `main::tests::cutaway_flags_parse_and_entities_dedupe`; `cargo test -p gwe-app --bin gwe` — 274 passed (3 ignored).
* **Замер на реальном уровне `factory` (1280×720, 2026-12-25, debug-бинарь `gwe-app`, RTX 5070/Vulkan):**
  * реальная сцена: `--level factory --sim --sim-agents 200 --fixed-time 0 --camera 222.49,4.91,95.72,0,-20.5` (камера внутри здания у потолка), `--cutaway 1 --cutaway-all-npcs --cutaway-rays up`: 8 целей → 2 точки выреза (лучи вверх), 8 лучей, **34.4 мкс** за перекаст; при `--cutaway-rays both` — 5–8 точек, 16 лучей, 49–83 мкс;
  * пиксельная разница before/after (скриншоты окна `--screenshot`): **7.140 %** отличающихся пикселей (`>2` — 6.893 %, `>8` — 5.568 %, `>16` — 4.125 %), mean abs 1.556 LSB, max 145, PSNR 29.96 dB; в режиме `hide` (headless, 3 кадра): 10.722 % отличающихся, `>16` — 7.827 %, mean abs 2.932, max 151, PSNR 26.83 dB — вырез локализован в области сфер (потолок вокруг цели);
  * `cutaway = 0` бит-в-бит: два headless-прогона (`--fixed-time 0`, 3 кадра) дают одинаковый SHA-256 скриншота (`2535C410…`), а `--cutaway 1` без целей совпадает с `--cutaway 0` (`02BA7A64…`, 0 отличий);
  * FPS (600 кадров, тот же сценарий, без профилировщика): off 687–704 FPS / on 710–751 FPS, frame CPU off 0.575–0.581 мс / on 0.570–0.579 мс — падения нет (в пределах шума), draw calls 559.5 без изменений;
  * GPU-пассы (`--profile metrics`, 180 кадров, 2 пары замеров): Primary/Scene **0.1842–0.1858 → 0.2149–0.2150 мс** (+0.029…+0.031 мс), Composite 0.0088→0.0092, ScopeLens 0.0213→0.0250, RearView 0.0427→0.0448, Present 0.0189→0.0188 мс;
  * шейдеры в корне игры: `cutaway.wgsl` (`CBC4B4DC…2C14`), `world.wgsl` (`270C43B3…2125`), `world_gbuffer.wgsl` (`B58BF11D…20BA`) — SHA-256 копий в `D:\Games\GlobalWarRust\gamedata\shaders\gwe\` совпадают с каноническими `gwe/shaders/gwe/`.
* **Ограничения:** выбор целей — только `--cutaway-entity` / `cutaway_all_npcs` (прицельного выбора и Lua-привязок `gwe.cutaway` пока нет); при |normal.y| < 0,6 у коллайдера вырез вдвое уже по X/Z и действует только на крутые поверхности с таким же условием для нормали фрагмента. Остальные вырезы сферические. Стёкла и листва отдельно не фильтруются; `discard` не влияет на физику/коллизии и на тени; без мира физики (`--sim` отсутствует и у игрока нет собственного мира) сфер не бывает.

## 15. Трассеры, вспышки и попадания (рендер-ядро)

Визуальный слой выстрелов (трассеры, вспышки у дула, попадания) — отдельный модуль
`crates/gwe-render/src/bullet_fx.rs` + тонкие правки `renderer.rs` (буферы/пайплайн/вызовы
draw) и канонический шейдер `shaders/gwe/bullet_fx.wgsl`. Подключения в приложение
(Shot/Bullet Manager, сетевые события, звук, CLI/cvar'ы, Lua/консоль) в этой фазе **нет** —
модуль только принимает команды через API рендерера. **Дефолт — пустые пулы при
`enabled = true`**: ничего не собирается, draw call не записывается, кадр бит-в-бит
совпадает с кадром без системы.

**Пул и API (`bullet_fx.rs`, `Renderer`).**

* `Renderer::set_bullet_fx_settings(BulletFxSettings)` / `bullet_fx_settings()` — настройки
  (санитизируются: `enabled`, `tracer_width_scale`, `tracer_lifetime_scale`,
  `flash_size_scale`, `impact_size_scale` в `0.1..=4.0` (non-finite → `1.0`), `max_tracers`
  `0..=128`, `max_flashes` `0..=64`, `max_impacts` `0..=128`; `0` отключает пул). Дефолт:
  `enabled = true`, масштабы `1.0`, лимиты равны жёстким кэпам.
* `Renderer::push_tracer(Tracer) -> bool`, `push_muzzle_flash(MuzzleFlash) -> bool`,
  `push_bullet_impact(ImpactFx) -> bool`. `Tracer { start, end, speed, width, color, life,
  trail, max_range, age, seed }` (`Tracer::new(start, end)`: скорость 350 м/с, ширина 0.05 м,
  жизнь 0.08 с, цвет `[1.0, 0.78, 0.42]`, `age = 0`); `MuzzleFlash { pos, direction, size,
  life, color, age, seed }` (`new(pos, direction)`: 0.35 м, 0.06 с, `[1.0, 0.84, 0.56]`);
  `ImpactFx { pos, normal, size, life, color, age, kind, seed }`, `kind: ImpactKind::{Dust,
  Sparks}` (`new(pos, normal, color)`: 0.3 м, 0.25 с, пыль). Санитизация при `push`:
  non-finite позиция/нормаль/жизнь или `life <= 0` или вырожденный отрезок (`start == end`) —
  отказ (`false`); `speed` (`1..=5000` м/с, non-finite/`<=0` → 350), `width`
  (`0.004..=0.5` м, non-finite → 0.05), `size` (0.02..=3 м, non-finite → дефолт) и `life`
  (трассер `0.02..=3` с, вспышка `0.01..=1` с, попадание `0.02..=2` с) зажимаются и
  умножаются на масштабы настроек; цвет — поканальный `clamp(0..4)`, non-finite канал →
  дефолтный; `trail`/`max_range` зажимаются длиной отрезка (`trail = 0` — рисовать весь
  пройденный путь от `start`, `max_range <= 0` — весь отрезок); `normal = 0`/non-finite →
  `+Y`, `direction = 0`/non-finite → без смещения. `seed` присваивается пулом (монотонный
  счётчик + SplitMix64; `clear` сбрасывает счётчик в 0) — одинаковую последовательность
  вызовов можно воспроизвести бит-в-бит. При переполнении пула **вытесняется самый старый**
  элемент (детерминированно, без роста ёмкости); уменьшение `max_*` в настройках сразу
  отбрасывает старые элементы.
* `Renderer::advance_bullet_fx(dt)` — увеличивает `age` всех элементов на `dt` (сек) и удаляет
  завершённые (`age >= life`); non-finite/`<= 0` `dt` игнорируется. Вызывается приложением
  раз в кадр до `frame()`; сам `frame()` возрасты не двигает (кадр воспроизводим).
  `Renderer::clear_bullet_fx()` — очистка пулов и сброс seed-счётчика.
  `Renderer::bullet_fx_counts() -> (tracers, flashes, impacts)`,
  `Renderer::bullet_fx_quads() -> u32` (максимум квадов по видам за последний кадр).
* Ёмкости жёсткие и преаллоцируются в `BulletFx::new()` (`Vec::with_capacity`): трассеры
  `TRACER_MAX = 128`, вспышки `FLASH_MAX = 64`, попадания `IMPACT_MAX = 128`; всего не более
  `BULLET_FX_MAX_QUADS = 320` квадов на вид. Аллокаций в кадре после прогрева нет
  (staging-векторы `Vec<f32>`/`Vec<u8>` переиспользуются, ёмкость пулов не меняется).
* CPU-эталон (`pub` для тестов и будущего менеджера): `tracer_head(start, end, speed, age)`
  (голова = `start + dir * min(speed * age, len)`), `tracer_tail(start, end, speed, age,
  trail)` (хвост = `max(travel - trail, 0)` от `start`, `trail <= 0` → `start`), затухания
  `tracer_alpha(age, life) = (1 - age/life)^2` (1 → 0.25 на середине → 0), `flash_alpha =
  (1 - u)^3` (быстрое затухание, 0.125 на середине), `impact_alpha = (1 - u)^2`;
  `tracer_end(start, end, max_range)`; `build_bullet_fx_vertices(out, tracers, flashes,
  impacts, enabled, cam_pos) -> u32`.

**Геометрия, формат вершины и шейдер.**

* Вершина — 44 Б (`BULLET_FX_VERTEX_FLOATS = 11`, `BULLET_FX_VERTEX_STRIDE = 44`):
  `pos.xyz` (world), `uv.xy` (лента трассера: `x` поперёк `-1..1`, `y` `0` хвост .. `1`
  голова; билборды: обе оси `-1..1`), `color.rgba` (`rgb` — оттенок, `a` — затухание),
  `misc.xy` (`x` = тип `0` трассер / `1` вспышка / `2` попадание, `y` = вариант попадания
  `0` пыль / `1` искры). Один квад на элемент (`4` вершины, индексы `0,1,2, 2,1,3` из общего
  квад-индексного буфера `rain_ib`).
* Трассер — камера-фейсинг лента от хвоста к голове: `side = normalize(cross(dir, to_cam)) *
  width/2` (при взгляде вдоль отрезка — фолбэк на перпендикуляр к world-up / `+Z`, квад не
  вырождается). Вспышка — камера-фейсинг билборд-«звезда», центр сдвинут на `size * 0.25`
  вдоль ствола (`direction`), поворот вокруг оси взгляда — из `seed`. Попадание — билборд,
  центр приподнят на `size * 0.12` вдоль нормали поверхности, цвет — оттенок поверхности
  (пыль — мягкое круглое пятно, искры — яркое ядро + радиальные лучи). Трассер с `age = 0`
  имеет нулевую длину и пропускается (становится виден после первого `advance_bullet_fx`).
* Шейдер `bullet_fx.wgsl` (канонический `shaders/gwe/bullet_fx.wgsl`, копия в
  `D:\Games\GlobalWarRust\gamedata\shaders\gwe\bullet_fx.wgsl`, SHA-256
  `C230EA3AAB8DF5BD0444A001AE9E013F7073AEF592CCA63BF286E64AF0E7D1BE` — совпадают; в §17
  добавлен kind `3` — точка ЛЦУ, ветки kind'ов `0/1/2` не изменились):
  группа 0 binding 0 — `BulletFxUniform { view_proj: mat4x4<f32>, params: vec4<f32> }`
  (80 Б, переиспользуется `fx_layout` и 80-байтные per-view uniform-буферы), режим
  `Additive` (`One/One`, как `lightning.wgsl`). FS: лента — горячее ядро поперёк ширины
  (`pow(1-|uv.x|, 2)`) + мягкое свечение, ярче к голове; вспышка — радиальное свечение +
  4-лучевая звезда; попадание — пыль (`pow(1-r, 1.6)`) либо искры (4 луча `cos(4*atan2)` +
  ядро). Выход premultiplied `rgb * a, a` (аддитивно). Шейдер добавлен в реестр
  `shaders.rs::bullet_fx_wgsl`, валидируется naga (`shaders::tests::
  bullet_fx_shader_draws_tracers_flashes_and_impacts`) и компилируется в SPIR-V
  (`shader_cache_tests::every_canonical_shader_compiles_to_spirv`), загружается без
  игрового корня (`shader_files_tests::canonical_shaders_load_without_a_game_root`).

**Проходы, глубина, blending, многовидовость.**

* Конвейер `bullet-fx-pipeline`: `BlendMode::Additive`, `depth_compare = Less`,
  `depth_write = false`, `CullMode::None` — рисуется **после** сцены/неба/дождя/погодных
  эффектов и тестируется по глубине сцены (перекрывается геометрией), глубина не пишется.
* Forward (`record_scene`): вызов `record_bullet_fx` после `record_weather_fx`, в том же
  Scene-пассе (HDR-цель вида `Rgba16Float` либо legacy `Rgba8Unorm`). Deferred-lite
  (`record_transparent`): тот же вызов в Transparent-пассе после `record_weather_fx` —
  эффекты рисуются поверх освещённой HDR-цели с depth-тестом по глубине G-буфера.
* На каждый вид — свой вершинный буфер (`BULLET_FX_MAX_QUADS = 320` квадов × 4 × 44 Б =
  56 320 Б; 3 вида — 169 920 Б), свой 80-байтный uniform (`view_proj` камеры этого вида,
  `aspect` из `view.render_size`) и bind group; вершины строятся на CPU под камеру вида
  (Primary, ScopeLens, RearView), GPU отсекает по фрустуму вида. Один индексный draw call на
  вид за кадр (`draw_indexed(0..quads*6)`) **только** при `quads > 0`; пустые пулы/выключенные
  настройки — `0` квадов, `0` draw calls, `count_view_draw_calls` не растёт.
* **Дефолт бит-в-бит:** пустые пулы (и `clear_bullet_fx`) не пишут буферы и не меняют кадр
  (тест `bullet_fx_defaults_and_empty_pools_keep_the_frame_identical`: 0 отличий по пикселям,
  число draw calls совпадает).

**Тесты и числа (`cargo test -p gwe-render`: 195 lib + 5 cache + 8 files, всё зелёное;
+17 новых тестов: 10 CPU в `bullet_fx::tests` + 1 shader-тест + 6 GPU в `renderer::tests`).**

* CPU (`bullet_fx::tests`): дефолт/санитизация настроек, голова/хвост/`max_range`/`trail`,
  затухания в 0/середине/конце, отказ non-finite/вырожденных/просроченных, кэпы и вытеснение
  старейших, `advance`/истечение/`clear` (сброс seed), детерминизм вершин (одинаковые входы →
  идентичные `Vec<f32>`), формат вершин и типы (`misc.x = 0/1/2`, `misc.y = 0/1`), ёмкости
  пулов и staging не растут за 50 циклов прогрева/пересборки, указатель буфера пула стабилен.
* GPU (тест-сцена 128×72, HDR и legacy; читается сцена-цель `view_targets[0]`, у HDR
  декодируется из `Rgba16Float` в RGBA8, чтобы не ловить наложения вставок вторичных видов):
  * трассер `x = 2.8, y = 2.6, z ∈ [-0.7, 0.7]`, ширина 0.14 м, `speed 200`, `age 0.02`:
    **44 px** изменились, bbox `(53,18)..(74,19)` при проекции отрезка
    `(74.7,19.1)..(53.3,19.1)`, mean **0.195 LSB**; draw calls на чётном кадре
    **48 → 51 (+3**, по одному на вид: Primary/ScopeLens/RearView); после `advance` за
    `life` — **0 отличий** от базового кадра, draw calls возвращаются к 48;
  * окклюзия глубиной: тот же трассер (ширина 0.3 м, ярче) **за центральной колонной**
    (отрезок `(-3, 1.2, -0.6)..(-3, 1.2, 0.6)` целиком за геометрией) — **0 px** отличий,
    mean **0.0000 LSB**, кадр совпадает с базовым; контрольный такой же трассер **перед**
    геометрией — **66 px** отличий;
  * вспышка у дула `(3.0, 2.6, 0)`, размер 0.8 м, жизнь 0.06 с: **116 px**, bbox
    `(58,13)..(69,24)`, mean **0.608 LSB**; после истечения — 0 отличий;
  * попадание-пыль (`size 0.6`, жизнь 0.15 с): **57 px**, mean **0.200 LSB**; искры:
    **47 px**, mean **0.163 LSB**, изображения пыли и искр различаются; после истечения —
    бит-в-бит база;
  * forward ↔ deferred (трассер + вспышка + попадание одновременно): изменилось по **131 px**
    в обоих режимах, разница кадров mean **0.136 LSB**, `>2` **0.00 %**, `>4` **0.00 %**,
    `>8` **0.00 %** — эффекты совпадают;
  * legacy LDR (`hdr = false`): эффекты в углу, свободном от вставок вторичных видов
    (пиксель (14,14) на 2.2 м от камеры): **150 px**, bbox `(7,9)..(22,20)`, mean
    **0.587 LSB**, после истечения — 0 отличий;
  * многовидовост: вспышка на оси каждой камеры в 1.2 м меняет свой таргет каждого вида —
    Primary **210 px**, ScopeLens **22 826 px**, RearView **907 px**; `view_quads = [1,1,1]`.
* **Стоимость:** GPU-пасс не профилировался отдельно (в тестах нет GPU-таймеров) — оценочно
  одна индексная аддитивная отрисовка ≤ 320 квадов (≈ 640 треугольников) на вид; CPU-сборка
  — линейный проход по ≤ 320 живым элементам, без аллокаций; память — 56 320 Б VB + 80 Б
  uniform на вид (3 вида ≈ 169 КБ).

**Ограничения и что осталось (вне рендер-ядра):**

* Нет Shot/Bullet Manager и приложения: кто и когда вызывает `push_tracer` /
  `push_muzzle_flash` / `push_bullet_impact` / `advance_bullet_fx`, ещё не подключено (нет
  CLI/cvar'ов, консольных команд, Lua-API, сетевых событий выстрела/попадания, звука).
* Текстуры и декали: вспышка/пыль/искры процедурные в шейдере — нет спрайт-атласа вспышки,
  decal-попаданий на поверхностях (следы пуль), гильз, дыма от ствола, отдачи/тряски камеры.
* Нет CPU-отсечения по фрустуму: вершины строятся для каждого вида, у которого есть элемент
  (GPU отсекает сам); нет LOD/дальнего затухания трассеров.
* Трассер — один прямой отрезок на элемент (без сегментной ломаной/баллистики); при `age = 0`
  квад нулевой длины и не рисуется; вспышка и попадание — один билборд без анимации
  вращения/масштаба во времени (меняется только альфа).
* В 128×72 тестовой сцене композит HDR/Legacy накрывает центр кадра вставками вторичных
  видов, поэтому GPU-тесты читают сцену-цель (HDR) либо размещают эффект в свободном углу
  (legacy); на реальном размере окна вставки малы и эффект виден в центре.
* Проверка только на встроенной тест-сцене `gwe-render`; на реальном уровне/в `gwe-app`
  не запускалось (нет точек вызова).

## 16. HUD-слои сканированной сетки: вьюмодель оружия, тело игрока и offhand (план 48, волны 2A / 2C-2)

Три независимых HUD-слота в `Renderer` рисуются **существующим** skinned-пайплайном
(`skin_pipeline` / `shaders/gwe/skinned.wgsl` в forward Scene-пассе,
`skin_pipeline` / `skinned_gbuffer.wgsl` в deferred-lite G-буфере). Новых шейдеров,
второй карты теней, второго shadow-прохода и второй модели освещения нет.
Код — `crates/gwe-render/src/hud_skinned.rs` (≤ 800 строк), правки `renderer.rs` — только
проводка (поле `hud_skinned`, обновление uniform'а, вызовы draw, счётчики DC/треугольников).

**Слоты.** `pub enum HudLayer { Weapon, Body, Offhand }` (реэкспорт из `gwe-render`):
`Weapon` (слот `0`) — вьюмодель оружия/рук, `Body` (слот `1`) — тело/ноги игрока,
`Offhand` (слот `2`, additive с волны 2C-2) — левая рука / второй предмет / детектор.
Слоты полностью независимы: у каждого своя mesh-текстура (albedo), vertex/index-буферы,
bind groups и **один** инстанс (transform + палитра костей, формат как у `SkinnedInstance`).
Индексы, имена и поведение `Weapon`/`Body` не изменились; кадр, который не использует
`Offhand`, бит-в-бит совпадает с двухслойным кадром (пустой слот = 0 draw call, 0 записей
uniform'ов). `HudLayer::index()` (`0`/`1`/`2`), `HudLayer::name()`
(`"weapon"`/`"body"`/`"offhand"`), `HudLayer::from_index(usize)` (`3` → `None`),
`HudLayer::ALL`, `HUD_LAYER_COUNT = 3`.

**Публичный API `Renderer` (стабильные сигнатуры):**

* `set_hud_skinned_mesh(&mut self, layer: HudLayer, mesh: &SkinnedMesh, texture: &WorldTexture) -> Result<HudSkinnedStats, RhiError>` —
  загружает меш и albedo-текстуру слота и сбрасывает инстанс (до `set_hud_skinned_instance`
  слот ничего не рисует). Валидация как у `set_skinned_mesh`: `SkinnedMesh::validate()`
  (пустой меш, индексы не кратны 3 / вне диапазона, `bone_count` 0 или > `SKIN_MAX_BONES`,
  non-finite позиции/нормали/uv/веса, ссылка на несуществующую кость) и `WorldTexture::is_valid()`
  (нулевые размеры, `mips`, неверная длина данных). Ошибка — `RhiError::Backend`, прежнее
  состояние слота не меняется, паники нет.
* `set_hud_skinned_instance(&mut self, layer: HudLayer, instance: &SkinnedInstance<'_>) -> Result<(), RhiError>` —
  transform (model), tint и палитра костей (короче `bone_count` — добивается identity, длиннее —
  обрезается, как в `set_skinned_instances`). Вызывать раз в кадр до `frame()`.
  Ошибки: слот без меша, палитра длиннее `SKIN_MAX_BONES`, non-finite значения в model/tint/палитре;
  отклонённое обновление оставляет прежний инстанс.
* `clear_hud_skinned_instance(&mut self, layer: HudLayer)` — перестать рисовать слой, оставив
  меш/текстуру загруженными (следующий `set_hud_skinned_instance` рисует без перезагрузки меша).
* `clear_hud_skinned(&mut self, layer: HudLayer)` — выбросить слот целиком (меш, текстура,
  буферы, bind groups); слот снова пустой.
* `hud_skinned_stats(&self, layer: HudLayer) -> Option<HudSkinnedStats>` — `None` для пустого слота;
  поля `HudSkinnedStats`: `vertices, indices, triangles, bones, instances` (`0`/`1`),
  `texture_width, texture_height, casts_shadow`.
* `set_hud_skinned_cast_shadow(&mut self, layer: HudLayer, cast: bool) -> Result<(), RhiError>` /
  `hud_skinned_casts_shadow(&self, layer: HudLayer) -> bool` — опциональный кастинг теней
  (по умолчанию `false`, receiver-only); ошибка при пустом слоте.

Константы модуля (реэкспортированы): `HUD_SCENE_UNIFORM_BYTES = 144` (`SceneUniform` из
`skinned.wgsl`: `view_proj` + `model` + `cam_pos`), `HUD_INSTANCE_UNIFORM_BYTES = 80`
(`InstanceUniform`: `model` + `tint`).

**Что переиспользуется (никаких дублей):**

* группа 0 — общий `scene_layout`: uniform вида (144 Б, один на слот — слот рисуется только
  в Primary), albedo-текстура слота, общий `world_sampler` и **общий** `env_buffer`
  (`EnvironmentUniform`, 2912 Б с таблицей атмосферы и укрытиями)
* группа 1 — общий `skin_layout`: uniform инстанса (80 Б) + storage-буфер палитры
  (`bones * 64` Б, read-only);
* группа 2 — общий CSM `sample_bind_groups[view]` (тот же `shadow_sample_layout`, что и у
  обычных skinned-объектов; при выключенных тенях там dummy-карты, поэтому группа всегда валидна);
* пайплайн — `skin_pipeline` (forward) и `pipes.skin` (deferred G-буфер), depth-тест `Less`
  и depth-write как у обычной геометрии; материал — `Replace`, без блендинга;
* `upload_world_texture` — тот же путь загрузки текстуры (RGBA8 / BCn с mip-цепочкой).

**Порядок отрисовки.** Только вид `Primary` (`view_index == 0`): в forward Scene-пассе —
после обычных skinned-объектов (`skinned` per-instance и batch) и **до** прозрачных
материалов мира (`record_world_pass(pe, view_index, true)`); в deferred — в пассе `GBuffer`
после обычных skinned-объектов (дальше G-буфер освещается общим Lighting-пассом).
Оружие/руки и тело — world-space у камеры, отдельный depth-диапазон/слой не используется:
обычный depth-тест сцены (геометрия перед HUD-объектом его перекрывает).

**Тени.** По умолчанию оба слота — **receiver-only**: в shadow-пасс они не попадают
(0 draw call, 0 записей uniform'ов). Флаг `set_hud_skinned_cast_shadow(layer, true)` добавляет
слот в **существующий** shadow-пасс: рисуется `shadow_skin_pipeline` (per-instance skinned
пайплайн, depth-only), группа 0 — `shadow_gpu.skin_pass_bgs[0][cascade]` (light `view_proj`
+ identity), группа 1 — bind group инстанса слота. Только каскады Primary-вида; новых карт
теней и проходов нет. Предназначено для `Body`; `Weapon` (вьюмодель) обычно остаётся
receiver-only.

**Нулевая цена.** Пустой слот (`None`) и слот без инстанса: 0 draw call, 0 записей uniform'ов
(`write_primary_scene_uniform` пропускает слоты без инстанса), кадр бит-в-бит совпадает с
кадром без фичи; `count_view_draw_calls` не меняется. Активный слот добавляет ровно **+1 draw
call** в Primary (в deferred — тоже +1, в G-буфер), при включённом кастинге — ещё +1 на каждый
каскад Primary (2 треугольника на каскад). Треугольники кастеров учитываются в
`view_shadow_triangles`, геометрия слотов — в `tracked_memory_mb`.

**Порядок вызовов в приложении:** `set_hud_skinned_mesh(layer, mesh, texture)` (один раз на
смену оружия/костюма) → каждый кадр `set_hud_skinned_instance(layer, &SkinnedInstance { model,
tint, skin })` до `frame()` → при выключении вьюмодели `clear_hud_skinned_instance(layer)`
(или `clear_hud_skinned(layer)` при выгрузке).

**Тесты (`cargo test --offline -p gwe-render`, GPU/CPU, 0 failed):**

* `hud_skinned::tests` (4 CPU): слоты/имена/индексы (`HUD_LAYER_COUNT = 3`, `ALL = [Weapon, Body, Offhand]`,
  `from_index(3) == None`), пустые слоты бесплатны, `HudSkinnedStats::default`,
  размеры uniform'ов совпадают со структурами `skinned.wgsl`;
* `renderer::tests::hud_skinned_empty_slots_keep_the_frame_and_draw_calls_unchanged` — пустые слоты,
  отклонённые меши/текстуры/инстансы, меш без инстанса: кадр и счётчик draw call бит-в-бит;
* `hud_skinned_layer_draws_in_the_primary_view_only_and_respects_depth` — слой рисуется
  (**1154 px** изменено, **+1 draw call**), в `ScopeLens`/`RearView` кадры не меняются;
  слой за центральной колонной полностью отсечён depth-тестом (кадр бит-в-бит, draw call остаётся);
  `clear_hud_skinned_instance` / `clear_hud_skinned` возвращают прежний кадр и DC;
* `hud_skinned_offhand_slot_is_additive_in_the_primary_view` (волна 2C-2) — пустой `Offhand`:
  ошибки инстанса/флага тени, кадр и DC бит-в-бит; меш без инстанса — тоже; активный слот —
  **+1 draw call** только в Primary (в `ScopeLens`/`RearView` кадры не меняются), depth-тест
  отсекает слой за колонной (draw call остаётся); `Weapon` + `Offhand` одновременно —
  **+2 draw call**, независимые пиксели; очистка возвращает базовый кадр и DC;
* `hud_skinned_offhand_layer_receives_csm_and_environment` (волна 2C-2) — `Offhand` по умолчанию
  receiver-only, с `set_hud_skinned_cast_shadow(true)` — **+2 shadow draw call** (2 каскада
  Primary) и **+4 треугольника**, тень видна; ground-квад `Offhand` в тени `Body`: с включёнными
  тенями пиксели темнее (0 светлее) — CSM доходит до слоя; красный ambient меняет пиксели,
  R−G растёт — читается общий env-uniform; очистка возвращает базовый кадр, DC и статистику теней;
* `hud_skinned_layer_receives_csm_and_environment` — то же для `Body`/`Weapon`: `Body` по
  умолчанию receiver-only, с `set_hud_skinned_cast_shadow(true)` — **+2 shadow draw call** и
  **+4 треугольника**, тень видна (**1267 px** затемнено, 0 светлее); ground-квад `Weapon`
  (**50 px**) в тени: с включёнными тенями **50/50 px** темнее (0 светлее) — CSM доходит до слоя;
  красный ambient меняет все **50 px**, R−G **0.00 → 184.00** — читается общий env-uniform;
  очистка возвращает базовый кадр, DC и статистику теней;
* `hud_skinned_layer_draws_in_deferred_like_forward` — в deferred-lite слой рисуется
  (**1154 px**, +1 draw call), очистка возвращает кадр.

Итого `gwe-render`: lib **239 passed** (включая `hud_skinned` 4 + 5 GPU-тестов HUD-слоёв),
`shader_cache_tests` **5 passed**, `shader_files_tests` **8 passed**, 0 failed.

**Ограничения:** отдельного depth-диапазона/слоя для вьюмодели нет (world-space у камеры,
обычный depth-тест — геометрия вплотную к камере может пересекать вьюмодель); один инстанс на
слот (offhand/левая рука — отдельный третий слот `HudLayer::Offhand`, по-прежнему один инстанс
на слот, без перезарядки/инвентарной логики — задел H2); материал слота только непрозрачный
(`Replace`, без alpha-test/блендинга; bind group под cutout-shadow пайплайны создаётся, но не
используется); тени слота считаются только в каскадах Primary-вида; у всех трёх слотов одна
проекция вида (per-layer `hud_fov` эмулируется смещением рига в `gwe-app`, см. `docs/player.md` §15).

## 17. Свечение точки ЛЦУ (рендер-ядро, план 48 §4.1)

Ядро свечения точки ЛЦУ: **один аддитивный emissive-билборд** в точке мирового хита, без
динамического света, без второй карты теней и без второго пасса освещения. Код —
`crates/gwe-render/src/laser_dot.rs` (чистая CPU-математика + вершины), тонкая проводка в
`renderer.rs` (буферы/uniform/prepare/draw/счётчики) и новый **kind `3`** в каноническом
шейдере `shaders/gwe/bullet_fx.wgsl` (переиспользуется существующий additive-путь `bullet_fx`:
тот же пайплайн `bullet-fx-pipeline`, тот же формат вершины 44 Б, тот же общий квад-индексный
буфер). Подключения в `gwe-app` (луч физики, cvar'ы, конфиг ЛЦУ) в этой фазе нет — только API
рендерера.

**Публичный API (`gwe-render`, реэкспорт из `lib.rs`).**

* `LaserDot { position: [f32; 3], color: [f32; 3], intensity: f32, radius_m: f32, min_px: f32,
  max_px: f32 }` (`LaserDot::new(position)`: красный `[1.0, 0.12, 0.08]`, `intensity = 6`,
  `radius_m = 0.05`, `min_px = 3`, `max_px = 96`; `Default` — `new([0, 0, 0])`).
  `LaserDot::sanitized() -> Option<LaserDot>`: non-finite `position` или `intensity <= 0` →
  `None` (точка не рисуется); non-finite канал цвета / скаляр → дефолт; `color` поканально
  `0..=4`, `intensity` `0..=16`, `radius_m` `0.001..=5`, `min_px` `0.5..=256`, `max_px`
  `1..=512` и не меньше `min_px` (поднимается до `min_px`); паник нет.
* `Renderer::set_laser_dot(&mut self, Option<LaserDot>)` — установить/сбросить точку на кадр
  (санитизация на входе; `None` = выкл, дефолт). Настройка живёт до изменения/сброса; вызывать
  раз в кадр до `frame()`.
* `Renderer::clear_laser_dot(&mut self)` — сброс (`set_laser_dot(None)`), следующий кадр
  бит-в-бит как до фичи.
* `Renderer::laser_dot(&self) -> Option<LaserDot>` — активная (санитизированная) точка.
* `Renderer::laser_dot_quads(&self) -> u32` — квадов точки за последний подготовленный кадр
  (`0` или `1`; `0` = draw call не записан).
* CPU-эталон (`pub`): `laser_dot_half_size(radius_m, distance, fov_y_rad, viewport_h_px,
  min_px, max_px) -> f32`, `build_laser_dot_vertices(out, dot, cam_pos, fov_y_rad,
  viewport_h_px) -> u32`; константы `LASER_DOT_*` (`KIND = 3.0`, `QUADS = 1`,
  `VERTICES = 4`, `VERTEX_FLOATS = 11`, `VERTEX_BYTES = 176`, дефолты и границы).

**Профиль и цвет (шейдер, kind `3`).** Фрагмент `bullet_fx.wgsl` для `misc.x >= 2.5`
(`misc.x` — kind `3`, `misc.y` не используется, `color.rgb` — оттенок, `color.a` —
интенсивность, `uv ∈ [-1, 1]²`):

```
r    = length(uv)                                  // 0 центр .. 1 край квада
core = pow(clamp(1 - r * 2.6, 0, 1), 3)            // компактное ядро (r < ~0.385)
halo = pow(clamp(1 - r, 0, 1), 2.4) * 0.35         // мягкий ореол до края квада
a    = clamp(core + halo, 0, 1) * color.a          // color.a = intensity (до 16)
rgb  = mix(color.rgb, vec3(1), core * 0.65)        // горячее ядро уходит в белое
out  = vec4(rgb * a, a)                            // premultiplied, BlendMode::Additive
```

Аддитивный blend `One/One` поверх HDR-цели: ядро с интенсивностью > 1 тонмапится в яркое
белое ядро, ореол окрашен цветом настройки. Затухания по дистанции нет (интенсивность задаёт
вызывающий); существующие kind'ы `0` (трассер) / `1` (вспышка) / `2` (попадание) идут в свои
ветки без изменений.

**Размер билборда (кламп по пикселям).** `radius_m` — мировой радиус ореола (полуразмер
квада, полная ширина `2 * radius_m`). Экранный диаметр клампится по `min_px` / `max_px` с
учётом высоты цели вида и вертикального FOV камеры:

```
px_per_m = viewport_h_px / (2 * distance * tan(fov_y / 2))
px       = 2 * radius_m * px_per_m
half_m   = 0.5 * clamp(px, min_px, max_px) / px_per_m
```

`distance` — расстояние от камеры до `position`; при `distance <= 1e-4` (точка в камере),
невалидном FOV/вьюпорте или нулевом размере квад не строится (`0` квадов). Так точка не
пропадает вдали (`min_px`) и не раздувается вплотную (`max_px`). Квад — камера-фейсинг
билборд (`billboard_axes`, world `+Y` как up-hint, фолбэки при взгляде строго вверх/вниз) в
точке `position` (мировой хит).

**Пайплайн, батч и порядок.** Отдельный маленький persistent-слой на **том же** пайплайне
`bullet-fx-pipeline` (`bullet_fx.wgsl`, `BlendMode::Additive`, `depth_compare = Less`,
`depth_write = false`, `CullMode::None`): один вершинный буфер на 1 квад (4 вершины, 176 Б),
один `BulletFxUniform` (80 Б, общий `fx_layout`, `view_proj` камеры Primary) и bind group;
индексный буфер — общий квад-буфер `bullet_fx_gpu.ib`. `prepare_laser_dot()` в `frame()`
(после `prepare_bullet_fx`) строит/загружает квад и uniform только при активной точке;
`record_laser_dot()` вызывается в конце forward Scene-пасса и deferred-lite Transparent-пасса
(после `record_bullet_fx`, т.е. после прозрачных/погодных эффектов и до UI) — один
`draw_indexed(0..6)` (2 треугольника).

**Только Primary.** `record_laser_dot` и `prepare_laser_dot` работают только с видом
`Primary` (`view_index == 0`): `ScopeLens` и `RearView` точку не строят и не рисуют (их цели
бит-в-бит не меняются). `count_view_draw_calls` увеличивается на 1 только для `view_index ==
0`; `FrameReport::draw_calls` включает этот вызов.

**Нулевая цена.** При `None` / `clear_laser_dot()` / отклонённой точке (`intensity <= 0`,
non-finite `position`): `laser_dot_gpu.quads = 0`, 0 записей вершин и uniform, 0 новых draw
call, кадр бит-в-бит совпадает с кадром без фичи (буферы 176 + 80 Б выделены один раз в
`Renderer::new` и учтены в `tracked_memory_mb` как геометрия). Активная точка: **+1 draw call**
в Primary (в forward и в deferred — одинаково), пиксели меняются только в области пятна.

**Тесты и GPU-числа (`cargo test --offline -p gwe-render`: lib 212 + cache 5 + files 8 = 225
passed, 0 failed; новых 9: 4 CPU в `laser_dot::tests` + 5 GPU в `renderer::tests`; расширен
shader-контракт `bullet_fx_shader_draws_tracers_flashes_and_impacts`).** Тест-сцена 128×72,
HDR, читается сцена-цель `view_targets[0]`:

* CPU (`laser_dot::tests`): дефолты/санитизация (NaN/Inf/отрицательные, `max_px < min_px`,
  `intensity = 0` → off), формула `laser_dot_half_size` (мир в диапазоне, клампы `min_px` /
  `max_px`, вырожденные входы → 0), вершины (1 квад, 4 вершины, kind `3`, `color.a =
  intensity`, uv `-1..1`, центр = хит, плоскость смотрит в камеру, детерминизм, off/камера в
  точке/нулевой вьюпорт → 0), `min_px 4 → 20` увеличивает квад;
* `laser_dot_off_is_zero_cost_and_frame_identical`: дефолт `None`, `set_laser_dot(None)`,
  NaN-позиция и `intensity = 0` — **0 отличий** кадра и **0** новых draw call; set → clear
  возвращает базовый кадр бит-в-бит и `0` квадов;
* `laser_dot_draws_radial_glow_in_primary_only_and_clears`: точка `(2.8, 2.6, 0)`,
  `radius_m 1.0`, `intensity 6`: **691 px** изменилось, bbox `(49,3)..(78,33)` при проекции
  центра `(64.0, 19.1)`, mean **2.298 LSB**; радиальный профиль — ядро **504.25 LSB/px**
  против ореола **53.54 LSB/px** (в 9.4× ярче); draw calls **48 → 49 (+1)**, `count_view_
  draw_calls(1)`/`(2)` без изменений; цели `ScopeLens`/`RearView` **байт-в-байт** те же;
  `clear_laser_dot` возвращает базовый кадр и 48 DC;
* `laser_dot_is_occluded_by_scene_depth`: точка за центральной колонной `(-3, 1.2, 0)` —
  **0 px**, mean **0.0000 LSB**, кадр совпадает с базовым (квад при этом строится, `quads =
  1`); контрольная точка перед геометрией `(2.8, 2.6, 0)` — **175 px** изменено;
* `laser_dot_color_intensity_and_pixel_clamp_change_the_glow`: красная точка R+**37083**
  G+**5561**, зелёная R+**5486** G+**36947**; интенсивность 0.5 → **17072**, 2.0 → **60684**
  (суммарная энергия); `min_px 8` при `radius_m 0.001` — **52 px** (не пропадает),
  `max_px 12` при `radius_m 5` — **99 px** (не раздувается); очистка → базовый кадр;
* `laser_dot_forward_and_deferred_draw_the_same`: forward **679 px**, deferred **678 px**,
  паритет mean **0.135 LSB**, >2/>4/>8 LSB — **0.00 %**.

**Ограничения.**

* Луча (тонкой additive-ленты от эмиттера до хита) **нет** — `LaserBeam` отложен: ядро
  рисует только точку; лента может быть добавлена позже тем же `bullet_fx`-путём (kind `4`
  или трассер-лента) без нового пайплайна.
* Физический луч (первый хит из камеры через кость `dot`, исключение игрока, дальность ЛЦУ)
  и вычисление `LaserDot.position`/цвета/радиуса/яркости из конфига и cvar'ов — задача
  `gwe-app`; рендер-ядро получает готовый мировой хит. Нет хита — `set_laser_dot(None)`.
* Смещение от z-fight не делается автоматически: вызывающий сдвигает `position` на
  0.003–0.01 м к камере (или по нормали поверхности), иначе центр пятна на самой поверхности
  может проигрывать depth-тест (`Less`) и подрезаться.
* Затухания по дистанции/углу нет (яркость = `intensity`); тонмап HDR даёт белое ядро
  только в HDR-режиме, в legacy LDR цвет аддитивно клампится к 1.
* Один квад на кадр (одна точка ЛЦУ); одновременно несколько точек/источников — отдельная
  задача. Новых шейдеров, карт теней и пассов освещения нет.
