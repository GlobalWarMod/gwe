# D25 — разведка: шейдеры GW, deferred-пайплайн xray-16, deferred-lite для GWE

> **Статус на 28.12.2026 — Реализовано** · [Сводка](README.md#status) · `becdfb2`
>
> Разведка r3 и материалов завершена. Deferred-lite и парные измерения вошли в волну 20.
>
> **Границы реализации**
>
> Полный перенос шейдеров и частиц и прямое сравнение с захватом X-Ray в RenderDoc выходят за рамки исследования.
>
> Проверено по [`render/shader_names.rs:355`](../crates/gwe-render/src/shader_names.rs#L355), [`37-wave20.md`](37-wave20.md).

Разведка только чтением (PowerShell-подсчёты). Ничего не изменено.

## 0. Инвентарь и базовые факты

| Что | Факт |
|---|---|
| `GlobalWar\gamedata\shaders\r3` | 479 файлов: 258 `.ps`, 96 `.vs`, 85 `.s`, 28 `.h`, 4 `.gs`, 2 `.cs`, 2 `.ds`, 1 `.hs`, 3 без расширения. 12 из них — в подпапках `r3\dx11\` (tess.ds/tess.h/tess.hs/tess_shadow.ds), `r3\objects\r3` (пусто), `r3\shared\` (5 `.h`). Плоско: 467 = 445 не-заголовков + 22 `.h`. |
| `shaders\gl` | 494 файла: 219 `.ps`, 88 `.vs`, 81 `.s`, 106 `.h`. Та же сетка (deffer 97, accum 75, combine 10, ssao 8, particles 13, post 21, sky 5, water 10 …). |
| `shaders\shared` | 5 `.h`: `cloudconfig.h`, `common.h`, `waterconfig.h`, `watermove.h`, `wmark.h` (дубли в `r3\shared`). |
| `C:\Games\stalker\GW\captures` | 0 файлов (включая скрытые) — эталонов RenderDoc нет. |
| `C:\Games\stalker\GW\screenshots` | 0 файлов — скриншотов-эталонов нет. |
| Конфиги | `configs\rspec_{minimum,low,gw_competitive,default,high,extreme}.ltx`, `shaders_new_default.ltx`, `shaders_new_high.ltx`, `shaders_vanilla.ltx`. |
| Чтение rspec | `axr_main.script:14-19` — `rspec_default` = «Auto», движок выбирает `rspec_<hw>.ltx` по классу железа (`HwPolicy.cpp` — порогов rspec там нет, выбор вне C++). |

Особенность форка xray-16: **файлов `blender_compile_*.cpp` нет**. Компилятор блендеров — `xray-16\src\Layers\xrRender\blenders\*` (86 файлов) + `uber_deffer.cpp/.h` + `Blender_Recorder.cpp/.h` (`CBlender_Compile`), `Blender_Recorder_R2.cpp`, `xrRenderDX11\Blender_Recorder_R3.cpp`, `xrRenderGL\Blender_Recorder_GL.cpp`.
Проходы: `xrRender_R2\{r2_R_render.cpp, r2_R_calculate.cpp, r2_R_lights.cpp, r2_rendertarget.cpp, r3_rendertarget_*.cpp, render_phase_sun.cpp}`; DX11: `xrRenderPC_R4\{r4_rendertarget.h, r4_rendertarget_accum_direct.cpp, r4_rendertarget_phase_combine.cpp}`; GL-дубль: `xrRenderPC_GL\{gl_rendertarget*.cpp}`. `r2_loader.cpp` — загрузчик уровня, не шейдеров.

## 1. Классификация шейдеров GW (r3)

Считано по 445 не-заголовкам (445 + 22 `.h` = 467).

| Семейство | Файлов (ps/vs/s/проч) | Примеры имён | Назначение | Ключевые текстуры / параметры |
|---|---|---|---|---|
| **deffer** (запись G-буфера) | 97 (63 ps / 34 vs) | `deffer_base_flat`, `deffer_base_bump`, `deffer_base_lmh_bump-hq`, `deffer_base_aref_steep_d-hq`, `deffer_base_atoc_lmh_aref_bump_db-hq`, `deffer_model_bump`, `deffer_tree_s_flat`, `deffer_detail_w_flat` (vs), `deffer_impl_flat`, `deffer_particle` | единственный opaque-проход: пишет G-буфер | выход `f_deffer` (`deffer_base_flat.ps:36-44`): rt_Position(eye xyz+mtl/hemi), rt_Normal(xyz+hemi), rt_Color(diffuse rgb+gloss). Входы: `s_base`(tbase), `s_bump`/`s_bumpX`, `s_detail`, `s_detailBump(X)`, `s_hemi`(lmh), `L_material`, `def_gloss`, `def_virtualh`; `USE_R2_STATIC_SUN`, `USE_TDETAIL`, `USE_TDETAIL_BUMP`, `TESS_*`, `USE_LM_HEMI` |
| **accum** (освещение) | 76 (57 ps / 5 vs / 14 s) | `accum_sun{,_near,_far,_mask}` (+`_nomsaa/_msaa`,`_minmax`), `accum_omni_{normal,unshadowed,translucent}`, `accum_spot_{normal,fullsize,unshadowed}`, `accum_indirect` (GI), `accum_volumetric`, `accum_volumetric_sun`(+`msaa0..7`), `accum_emissive(l)`, `accum_mask`, `accum_base`, `accum_volume.vs` | аддитивно (One/One) копит свет в rt_Accumulator | `s_position`, `s_normal`, `s_smap` (тени), `s_lmap`, `s_material` (3D LUT 128×256×4, `r2_types.h:94-96`), `Ldynamic_color/pos/dir`, `L_ambient`, `L_material`, `env_color`, `fog_params/fog_color`; объём — `accum_volume.vs` |
| **combine** | 10 (8 ps / 1 vs / 1 s) | `combine_1`(+`_msaa`,`_nomsaa`), `combine_2_aa`, `combine_2_aa_d`, `combine_2_naa`, `combine_2_naa_d`, `combine_volumetric` | сумма: `color = D*(L+hdiffuse)+spec`, fog, skyblend, `tonemap(low,high)` в 2 MRT (`combine_1.ps:57-68,180-215`) | `s_position`, `s_normal`, `s_diffuse`/`s_accumulator`, `s_half_depth`(SSAO), `s_material`, `env_s0/env_s1` (`hmodel.h:12-15`), `s_lmap`, `s_bloom`, `s_image`, `s_tonemap`, `s_lens_dirt`, `s_noise_1`, `s_lut_atlas` (`common_samplers.h:96-105`) |
| **ssao** | 12 (10 ps / 2 cs) | `ssao.ps` (инклюд в `combine_1.ps:27-33`), `ssao_calc{,_nomsaa,_msaa}`, `ssao_hbao.ps`, `ssao_hdao.ps/.cs`, `ssao_hdao_new.ps`, `ssao_blur.ps`, `depth_downs.ps`, `mark_msaa_edges.ps`, `gather.ps` | SSAO в half-res, AO в combine (`hdiffuse *= occ`) | `s_position`, `s_normal`, `s_half_depth`, `s_occ`(SM5); `ssao_noise_tile_factor`, `ssao_kernel_size`, `m_v2w`, `resolution`, jitter (`TEX_jitter=64`, 5 шт.) |
| **rain / wet gloss** | 10 (10 ps) | `rain_apply_gloss{,_msaa,_nomsaa}`, `rain_apply_normal*`, `rain_patch_normal(_new)(_msaa/_nomsaa)`, `rain_layer` | динамические мокрые поверхности (`r3_dynamic_wet_surfaces`): правка нормали/gloss G-буфера по дождевой карте | `s_position`, `rt_smap_rain` (`ps_r3_dyn_wet_surf_sm_res`), `s_tonemap` |
| **water / fluid / lplanes** | 46 (30 ps / 12 vs / 3 gs) + `fluid3d_stub.s`, `base_lplanes_fft.ps` | `water(.ps/.vs)`, `waterd(.ps/.vs)`, `water_soft`, `waterd_soft`, `base_lplanes`, `fluid_advect*`, `fluid_divergence`, `fluid_jacobi`, `fluid_project`, `fluid_confinement`, `fluid_vorticity`, `fluid_obst_*`, `fluid_raycast*`, `fluid_array*.gs`, `fluid_grid*.vs`, `fluid_edge_detect`, `fluid_gaussian`, `fluid_draw_texture` | вода (env-cube + 2 слоя nmap + преломление по depth) и сеточный 3D-флюид (`fluid_common*.h`) | вода: `s_base`, `s_nmap`, `s_env0/s_env1`, `s_distort`, `s_leaves`, `s_position` (мягкая вода), `water_intensity` (`water.ps:22-29,44-58,97-106`); анимация — `shared\waterconfig.h` (`W_POSITION_SHIFT_HEIGHT/SPEED`, `W_DISTORT_BASE_TILE_0/1`, `W_DISTORT_AMP_0/1`, `W_DISTORT_POWER`); `waterd.ps` — `s_distort` |
| **sky / lmap** | 7 (3 ps / 3 vs / 1 s) | `sky2(.ps/.vs)`, `clouds(.ps/.s/.vs)`, `lmape(.ps/.vs)` | небо (куб sky0/sky1 + `s_tonemap.Load(0,0).x`), облака, forward-lmap (`lmapE`/`vert`) | `TextureCube s_sky0/s_sky1` (`sky2.ps:16-26`), `s_clouds0/s_clouds1`, `shared\cloudconfig.h` |
| **particle** | 16 (12 ps / 2 vs / 2 s) | `particle(.ps/.vs)`, `particle_blend`, `particle_alphaonly`, `particle_hard`, `particle_hard_TGZ`, `particleTGZ`, `particle_distort(_hard/_TGZ)`, `particle_s-add`, `particle_s-aadd`, `particle_s-blend`, `particle-clip.vs`, `particles_xadd.s`, `particles_xdistort.s` | билборды blend/add/aadd/мульти (`DESTCOLOR`), мягкие частицы | `s_base`, `s_position` (soft particles), `s_tonemap`; бленды — `Blender_Particle_deferred.cpp:79-140` |
| **models / hud / nv** | 67 (38 s / 18 ps / 11 vs) | `model_scope_lense`, `model_scope_glass`, `model_distort*`, `model_env_lq`, `model_def_lq`, `hud3d`, `hud_font`, `hud_font2`, `hud_movie`, `hud_p3d`, `hud_crosshair`, `hud_overlay_resolve`, `hud_bodycam_*` (7 s), `nightvision_gen_1..3`, `pnv.h`, `wpn_icon_resolve`, `preview_scene_resolve`, `models_*` (s: laserbeam, laserray, selflight, xanomaly, xmonolith, xdistort*, xwindows, pautina, foodbag, collimator, lense_scope, scope_nv_1..3, lfo_light_dot_weapons, lightplanes) | HUD 3D, оружие/прицел, NV, distort-модели, иконки/превью | `s_vp2` = `rt_secondVP` (`$user$viewport2`, `r2_types.h:76`) для линзы; `s_position` (distort), `s_image`, `s_base` |
| **postprocess** | 25 (22 ps / 3 s) | `bloom_build`, `bloom_filter`, `bloom_filter_f`, `bloom_luminance_1..3`, `postprocess`, `post_processing`, `postprocess_cm`, `pp_blur`, `depth_of_field`, `dof.h`, `depth_upscale`, `gasmask_*`, `distort`, `img_corrections.h`, `mblur.h`, `yuv2rgb`, `copy`, `copy_p`(+_msaa/_nomsaa), `font2` | bloom, tonemap/адаптация, DOF, грязь/маска/виньетка, газ-маска, вывод | `s_image`, `s_bloom`, `s_tonemap`, `s_blur_2/4/8`, `s_position` (DOF), `s_lens_dirt`, `s_noise_1`, `s_lut_atlas` |
| **effects** (.s-скрипты) | 21 (18 s / 3 vs) | `effects_bullet_tracer.s`, `effects_command.s`, `effects_flare.s`, `effects_gw_glow.s`, `effects_lightning.s`, `effects_lightplanes.s`, `effects_rain.s`, `effects_sun.s`, `effects_wallmark{,blend,mult,set}.s`, `effects_water{,ryaska,studen}.s`, `wmark.vs`, `friendly_indicator.s`, `selflight.s` | декларации материалов/приоритетов (engine `.s`), реального кода нет | алиасы на `particle*`, `lmape`, `sky2`, `water*` |
| **shadow** | 11 (3 ps / 8 vs) | `shadow_direct_base(_aref)(.ps/.vs)`, `shadow_direct_model(_aref).vs`, `shadow_direct_tree(_s)(_aref).vs`, `shadow.h`, `create_minmax_sm.ps` | depth-only карты теней, `dumb.ps` как пустой PS; `create_minmax_sm` — min/max-иерархия глубины near-каскада | `s_base` (aref), vertex-only; ветер/скиннинг в VS |
| **stub / misc** | 21 + 2 (`lod`) | `stub_default(.ps/.s/.vs)`, `stub_default_ma`, `stub_notransform{,_,_2uv,_aa_aa,_build,_filter,_postpr,_t,_m2,_m4,_ma}.vs`, `dumb`, `simple`, `simple_color`, `vert`, `null`, `lod(.ps/.vs)`, `editor.vs`, `portal`, `test.gs` | полноэкранные VS пост-проходов, заглушки, `lod`-текстуры | — |
| **gw_custom** | 21 (12 ps / 2 vs / 6 s) + 3 `.h` | `gw_bodycam_{back,card,lamp,medical,ring,stamina,vitals}.ps` + `hud_bodycam_*.s`, `gw_pause_background(.ps/.s)`, `gw_pause_blur(.ps/_h.s/_v.s)`, `gw_load_dossier_blur(.ps/.s)`, `gw_preview_ghost(.ps/.s)`, `gw_instancing.h`, `gw_bodycam.h` | фичи GW: бодикам, пауза/блюр, превью, инстансинг | — |
| **other** | 2 (`lod.ps`, `lod.vs`) | — | — | — |

Сборка имени варианта deffer (`uber_deffer.cpp:8-107`): `"deffer_" + vspec + ("_lmh" если 3-я текстура lmap) + ("_aref") + ("_flat"|"_bump"|"_steep") + ("_d"|"_db" если деталь/детальный bump и hq) + ("-hq" если bump && hq)`; `vspec/pspec` = `base` (уровень), `model` (объекты/транспорт), `tree`/`tree_s`, `detail_w/detail_s`, `impl` (BmmD); `atoc` — alpha-to-coverage. DX11 + `r4_enable_tessellation` + bump + hq → tess-вариант `DX11\tess(...)` (`uber_deffer.cpp:110-171`); shadow — `shadow_direct_base` или tess (`uber_deffer.cpp:362-363`, `uber_shadow`). hq/lq — два элемента шейдера (`SE_R2_NORMAL_HQ=0`, `SE_R2_NORMAL_LQ=1`, `r2_types.h:105-107`), выбираемые LOD/SSA-отбором `ShaderElement`; HQ включает `-hq`/`_d`/`_db`/`_steep`/tess (`blender_deffer_flat.cpp:55-58`, `blender_deffer_aref.cpp:78-81`).

## 2. Deferred-пайплайн xray-16 (r3)

### 2.1 Render targets и форматы (`r2_rendertarget.cpp:259-380`; имена `r2_types.h:6-76`)

| RT | Имя (`$user$\*`) | Формат | Комментарий |
|---|---|---|---|
| `rt_Base[i]` / `rt_Base_Depth` | `$user$base_N` / `$user$base_depth` | `HW.Caps.fTarget` / `fDepth` | бэкбуфер (2 шт.) |
| `rt_MSAADepth` | `$user$msaadepth` | D24S8 × SampleCount | при msaa; иначе алиас `rt_Base_Depth` (`:269-272`) |
| `rt_Position` | `$user$position` | `D3DFMT_A16B16G16R16F` | eye-space xyz + mtl/hemi (`:274`) |
| `rt_Normal` | `$user$normal` | `A16B16G16R16F` | xyz + hemi (`:276`); не создаётся при `gbuffer_opt` |
| `rt_Color` (`rt_albedo`) | `$user$albedo` | `A8R8G8B8` или `A16B16G16R16F` | rgb = diffuse, a = gloss (`:279-310`) |
| `rt_Accumulator` | `$user$accum` | `A16B16G16R16F` | rgb = diffuse light, a = specular; `rt_Accumulator_temp` — для GPU без fp16-blend (`:288-309`) |
| `rt_Generic_0/1` (+`_r` msaa) | `$user$generic0/1` | `A8R8G8B8` | LDR MRT combine (low/high), post (`:313-327`) |
| `rt_secondVP` | `$user$viewport2` | `A8R8G8B8` | второй вьюпорт/прицел (`:315`) |
| `rt_smap_depth` | `$user$smap_depth` | `D24X8`, массив из `R__NUM_SUN_CASCADES`=3 срезов | солнце, каскады; `rt_smap_depth_minmax` R32F smap/4 (`:342-380`) |
| `rt_smap_rain` | `$user$smap_rain` | `D24X8`, `ps_r3_dyn_wet_surf_sm_res` | карта дождя (`:374`) |
| `rt_ssao_temp`, `rt_half_depth` | `$user$ssao_temp`, `$user$half_depth` | — | SSAO half-res (`r2_types.h:35-36`) |
| `rt_Bloom_1/2`, `rt_LUM_64/8`, `rt_LUM_pool` | `$user$bloom1/2`, `$user$lum_*` | 32/64bit, dim/4; 16×16 (`LUMINANCE_size`) | bloom/luminance (`r2_types.h:38-46,100-101`) |

### 2.2 Порядок проходов (`r2_R_render.cpp` Render())

1. **Тени солнца**: `phase_smap_direct` по каскадам (`render_phase_sun.cpp:330,336-358` — opaque + translucent/TSH), каскадов 3 с размерами, **жёстко 20/40/160** (`render_phase_sun.cpp:14-22`); для near-каскада при `use_minmax_sm_this_frame()` — генерация min/max-SM (`render_phase_sun.cpp:417-421`, `r3_rendertarget_create_minmaxSM.cpp`).
2. **Тени источников**: `phase_smap_spot_clear`/`phase_smap_spot` (`r2_rendertarget_phase_smap_S.cpp:5,39`), пул страниц атласа (`r2_R_lights.cpp:383-406`), бюджет `r2_light_shadow_budget`/`r2_light_shadow_dist` (`:293-346`).
3. **G-буфер (deffer)**: `phase_scene_prepare` → `phase_scene_begin` → `render_graph(static)` + `render_lods` + `Details` (`r2_R_render.cpp:676-763`), HUD в G-буфер (`:808-815`), `phase_scene_end` (`:845`); фазы — `r3_rendertarget_phase_scene.cpp:6/61/100`. Приоритет 0 = deffer, приоритет 1 = forward (`Shader.cpp:86`, `Blender_Recorder.cpp:141-157`).
4. **OccQ-видимость источников**: `phase_occq` (`r2_R_render.cpp:866`, `r3_rendertarget_phase_occq.cpp:5`), инкрементальный `svis`.
5. **Skybox**: `Environment().RenderSky()` в combine (`r4_rendertarget_phase_combine.cpp:98`); старый вызов в Part1 отключён (`r2_R_render.cpp:945 if (false)`).
6. **Wallmarks**: `phase_wallmarks` + `Wallmarks->Render()` рисуются в G-буфер как normal geometry (`r2_R_render.cpp:992-1000`, `r4_rendertarget_phase_combine.cpp:628-633`).
7. **Солнце**: `render_sun` (`r2_R_render.cpp:1077-1132`) → `accum_direct_cascade(SE_SUN_NEAR/MIDDLE/FAR)` (`render_phase_sun.cpp:424-441`, `r4_rendertarget_accum_direct.cpp:357`) + `accum_direct_blend` (`:783`).
8. **Эмиссив**: `phase_accumulator` + `render_emissive` (`r2_R_render.cpp:1170-1196`, `r2_rendertarget_phase_accumulator.cpp:5`).
9. **Источники**: `render_lights` (`r2_R_lights.cpp:235`) — `accum_spot` (`r3_rendertarget_accum_spot.cpp:8`), `accum_point` (`r3_rendertarget_accum_point.cpp:5`), `render_indirect` (GI, `r2_R_lights.cpp:908`, `r2_rendertarget_accum_reflected.cpp:5`), `accum_volumetric` (`r3_rendertarget_accum_spot.cpp:320`). Блендеры: `blender_light_spot.cpp:28-137`, `blender_light_point.cpp:27-99`, `blender_light_reflected.cpp:17-23`, `blender_light_mask.cpp:18-38` (`accum_mask`/`accum_sun_mask`/`copy_p`), `blender_light_direct.cpp:29-140` (`accum_sun_near/far`).
10. **Combine** (`phase_combine`, `r4_rendertarget_phase_combine.cpp:15`): SSAO `phase_hdao()`/`phase_downsamp()`/`phase_ssao()` (`:47-70`); очистка `rt_Generic_0_r/1_r`, MRT (`:76-81`); `combine_1`(`_msaa`) (`:220-262`) — `gbuffer_load_data` + SSAO-инклюд + `hmodel` + fog + `tonemap` в low/high; **forward** (приоритет 1: прозрачные, скиннинг, частицы) в LDR `rt_Generic_0_r` (`:266-273`, `render_forward` `r2_R_render.cpp:1493-1528`: `render_graph(1)`, `render_sorted`, `RenderLast` = дождь/молнии); `phase_combine_volumetric` (`:287`); **bloom** (`:303-305`, `r2_rendertarget_phase_bloom.cpp:75`, `blender_bloom_build.cpp:18-186`) + luminance (`r2_rendertarget_phase_luminance.cpp:25`); **distortion** (`:312-334`, в `rt_Generic_1_r`); **AA/tonemap** `combine_2_aa/naa(_d)` через `s_combine->E[1..4]` (`:442-455`, `blender_combine.cpp:18-132`); **`phase_pp`** (`:498`, `r2_rendertarget_phase_PP.cpp:191`, `phase_depth_upscale` `:137`).
11. **Второй вьюпорт (прицел)**: `RenderSecondViewport()` (`r2_R_render.cpp:1397-1491`) — тот же `Render()` со своими RT-твинами (`SVPTargetsEnsure`, `ResizeSecondVPRT`), рендер-скейл `r__second_vp_render_scale`, выход в `rt_secondVP` (`s_vp2` в шейдерах).

Объём работы на кадр: 3 shadow-каскада (opaque+translucent каждый) + shadow-страницы источников + 1 G-buffer (всё opaque/aref/скиннинг/HUD/wallmarks, 3–4 MRT-цели за проход) + emissive + солнце (3 cascade accum + blend) + 1–2 квада/объём на источник + SSAO (half-res + blur) + combine_1 (1 MRT) + forward (1–N) + volumetric + bloom (~6 проходов 256×256) + luminance (3) + distort + combine_2 (1) + postprocess. MSAA: `r3_msaa` в GW = `st_opt_off` во всех rspec → `*_nomsaa`/базовые варианты; при 2x/4x/8x — `*_msaa` + `mark_msaa_edges` + `combine_1_msaa`.

### 2.3 Что реально влияет на выбор вариантов (CVar и их источники)

| Ключ | Где читается | Что переключает |
|---|---|---|
| `r2_sun` | `xrRender_console.cpp:984` (`R2FLAG_SUN`) | освещение солнцем (в GW `off` везде, кроме `rspec_extreme`!) |
| `r2_sun_lumscale`, `_amb`, `_hemi` | `xrRender_console.cpp:994-996`, `Light_DB.cpp:273` | множители солнца/амбиента/hemi; `shaders_new_*` = 2.5 / 1.0 / 1.1 |
| `r2_sun_near/far/near_border` | `gl_rendertarget_accum_direct.cpp:142,262-267` (DX11-аналог в `r4_rendertarget_accum_direct.cpp`) | границы near-каскада/дальность солнца |
| `r2_sun_depth_{near,far}_{bias,scale}`, `r2_sun_focus`, `r2_sun_tsm*` | `xrRender_console.cpp:985-1000`, `render_phase_sun.cpp` | биасы каскадов, TSM |
| `r2_sun_quality` | `xrRender_console.cpp:1095` (token 0..4) | качество каскадов/PCF солнца |
| `r2_sun_shafts` | `:1082` (0..3) | `accum_volumetric_sun*` (лучи) |
| `r2_volumetric_lights` | `:1076` (`R2FLAG_VOLUMETRIC_LIGHTS`) | `accum_volumetric` (`r2_R_lights.cpp:558-560`) |
| `r2_ssao`, `r2_ssao_mode`, `r2_ssao_*` | `:1083-1090`, `:73-81` (`disabled/default/hdao/hbao`; 0..4) | SSAO и алгоритм в `combine_1.ps` |
| `r2_gi`, `r2_gi_*` | `:1002-1008` | GI `accum_indirect` |
| `r2_gloss_factor` | `:966` (0..10, дефолт 4.0) | масштаб gloss (`u_diffuse2s`, `r2_types.h:134-138`) |
| `r2_steep_parallax`, `r2_detail_bump`, `r2_exp_donttest_shad` | `:1093-1094`, `:999` | варианты deffer (`_steep`, `_d`/`_db`, `_hq`) |
| `r2_soft_water`, `r2_soft_particles` | `:1096-1097` | `water_soft.ps`/`waterd_soft.ps`; мягкие частицы (`s_position`) |
| `r2_tf_mipbias` | `:908` (`ps_r__tf_Mipbias`, −3..+3) | mip-bias всех сэмплеров |
| `r3_msaa`, `r3_msaa_alphatest`, `r3_gbuffer_opt` | `:1106-1113` | `*_msaa`, `atoc`/`_atoc`, `GBUFFER_OPTIMIZATION` |
| `r3_dynamic_wet_surfaces` (+`_near/_far/_sm_res`) | `:1117-1120` | `rain_apply_gloss/normal`, `rain_layer`, `rt_smap_rain` |
| `r3_volumetric_smoke`, `r4_enable_tessellation` | `:1122`, `:1091` | дым; tess-варианты deffer |
| `r__geometry_lod`, `r__tf_aniso`, `r__render_scale`, `r__supersample`, `r__detail_density/radius`, `r__actor_shadow`, `r__wallmark_ttl`, `rs_vis_distance`, `texture_lod`, `r__phase_mt` | `xrRender_console.cpp` (`r__actor_shadow` → `RFLAG_ACTOR_SHADOW`) | LOD/SSA (HQ/LQ), анизотропия, масштаб рендера, детали, тени актёра, параллельность |
| `r2_tonemap*`, `r2_ls_bloom_*`, `r2_dof*`, `r2_slight_fade`, `r2_ls_squality` | `:1048-1075,1009-1024` | tonemap/bloom/DOF/качество |
| `r1_dlights_clip`, `r1_glows_per_frame`, `r1_detail_textures`, `ph_iterations`, `snd_*`, `ai_use_torch_dynamic_lights` | движок/игра | не шейдерные |

## 3. Минимальный deferred-lite для GWE

### 3.1 Что есть сейчас (факты)

- Сцена: HDR `Rgba16Float` (`renderer.rs:782-786`, `RendererConfig::hdr` дефолт `true`), глубина `Depth32Float` (`scene.rs:8`), LDR `Rgba8Unorm` (`scene.rs:6`); Composite (тонмап) и UI — отдельные пассы только у Primary (`renderer.rs:4302-4346`); фреймграф на вид (`framegraph.rs:72-330`), пул транзиентов (`framegraph.rs:242-301`).
- Пассы вида: N×Shadow (depth-only) → Scene → [Primary: Composite → UI] (`renderer.rs:4260-4345`), payload `ViewPass` (`renderer.rs:153-163`).
- Scene: тестовые объекты → `world_pipeline` (opaque+aref, Replace) → скиннинг (per-instance + batch) → `world_blend_pipeline`/`world_additive_pipeline` → процедурное небо (`record_scene`, `renderer.rs:4865-4932`).
- World FS (`shaders.rs:328-434`): base + alpha-test discard (`blend_code` 0/1/2/3, `world.rs:296-303`), detail (`*2*detail` с затуханием), bump-нормаль через `dpdx/dpdy`-TBN (`shaders.rs:353-391`), lmap (`lmap#N_1`) + hemi (`lmap#N_2`: `hm.g` sun mask, `hm.a` occl → `shaders.rs:402-415`), Blinn-Phong спекул (gloss = `params2.z`), fog `1-exp(-density*depth)`, `finish_color` (HDR = линейный выход, тонмап в Composite).
- CSM: `ShadowSettings{cascades 2, resolution 2048, max_distance 120, split_lambda 0.8, depth_bias 0.0015, normal_bias 0.04, pcf_radius 1}` (`shadow.rs:38-76`), `MAX_SHADOW_CASCADES=4`; PCF вручную (`shaders.rs:88-147`); кастеры — только opaque+aref (`renderer.rs:4978-4983`), глубина сцены сейчас `PassStore::Discard` (`renderer.rs:4296`).
- Небо — аналитический градиент + диск солнца (`shaders.rs:915-982`, `sky.rs:1-120`); погода парсится частично (`Weather::parse`, `sky.rs:123-260`: `fog_color`, `sky_color`, `sun_color`). Кубических sky-текстур, воды, частиц, bloom/DOF/SSAO нет.
- Виды: `Primary` (swapchain), `ScopeLens` 320×320 High каждый кадр, `RearView` 320×180 Low, `frame_interval 2` (`view.rs:135-189`).
- Материалы: `MaterialBatch{texture, lmap, hemi, detail, detail_scale, blend, bump_strength, bump_encoding, gloss, spec_weight}` (`world.rs:357-410`); класс бленда по имени шейдера — `blend_mode_of_shader` (`gwe-app\src\level.rs:576-586`).
- Замеры: `ViewPass`/`GpuPassStat`/`FrameReport` (`renderer.rs:153-238`); CLI `--frames/--screenshot/--metrics-out/--headless/--npcs` (`gwe-app\src\main.rs:237-346`).

### 3.2 Дизайн deferred-lite

**Цели (на вид w×h; Primary 1920×1080 = 2.07 MPx):**

| Цель | Формат | Содержимое | Размер 1080p |
|---|---|---|---|
| `G0` | `Rgba8UnormSrgb` | albedo.rgb (после sRGB→linear сэмпла) + A: 4 бита gloss (лог. 1..128) + 4 бита режим (opaque/aref/selflit/…); при нехватке — отдельная `R8` под hemi/sunmask | 8.3 МБ (+2.1 МБ при R8) |
| `G1` | `Rgba16Float` | view-space нормаль после bump (xyz) + hemi/lmap-фактор (w) — аналог X-Ray `rt_Normal` | 16.6 МБ |
| `Depth` | `Depth32Float` (есть) | глубина; **Store** вместо Discard (`renderer.rs:4296`) | 8.3 МБ (есть) |
| `HDR` | `Rgba16Float` (есть) | выход lighting-прохода → transparent/sky → Composite | 16.6 МБ (есть) |

Итого добавка: **~25 МБ Primary@1080p + ~1.9 МБ на ScopeLens (0.41+0.82) и RearView (0.23+0.46)** ≈ 27 МБ; на 2560×1440 — ~44 МБ. Опционально `G2 Rgba16Float` (eye-space position, +16.6 МБ/1080p) — только если понадобится steep parallax/мягкая вода/дисторшн без чтения depth (X-Ray хранит position «жирным» A16B16G16R16F, `r2_types.h:12`, `r2_rendertarget.cpp:274`).

**Что пишется в G-буфер (замена world FS):** base+detail → albedo; bump-код (`shaders.rs:353-391`) → нормаль; alpha-test `discard` остаётся здесь; `lmap/hemi` (`hm.g`, `hm.a`) → `G1.w` и биты `G0.a` (или R8). Никаких shadow-PCF, спекулa, fog в G-буфере.

**Пассы вида:**
1. Shadow (как сейчас) — без изменений; поднять до 3 каскадов и сверить сплиты с GW/X-Ray (20/60/160 и 20/40/160).
2. **GBuffer**: `world_pipeline` (opaque+aref) + opaque-скиннинг (`skin_pipeline`/`skin_batch_pipeline` с FS записи G0/G1) + тестовые объекты; MRT `G0+G1+Depth`. Прозрачные НЕ здесь.
3. **Lighting** (1 полноэкранный три-квад, аналог accum): depth + inv view-proj → position; `G1` → нормаль; солнце (CSM, PCF), ambient/hemi, lmap-терм (`light = 2*(lm.rgb + amb*(0.6+0.4*occl) + sun*mask)` — уже есть в `shaders.rs:408-415`), спекул Blinn-Phong, fog; запись в `HDR` (Replace).
4. **Sky** — как сейчас (z=1, LessEqual, без записи глубины), но после lighting, `AttachmentLoad::Load` в `HDR`.
5. **Transparent** — `world_blend`/`world_additive` (вода, стёкла, wallmarks, glow) поверх `HDR` с depth-test по G-buffer depth (depth read-only) — им уже сейчас отдаётся `HDR`.
6. **Composite + UI (Primary)** — без изменений (`renderer.rs:4302-4346`).

**Выигрыш и цена.** Сейчас на каждый opaque-фрагмент (батчи идут по материалам, не front-to-back → overdraw) выполняется: base+detail+bump + `shadow_visibility` (3×3 PCF до 9 выборок depth) + lmap/hemi + спекул + fog. Deferred оставляет в G-буфере base+detail+bump (1×) и убирает PCF+свет из overdraw; lighting — 1 полноэкранный проход (9 depth-выборок на пиксель, 2.07 MPx). Прикидка 1080p средний GPU: lighting ~0.15–0.35 мс; выигрыш G-буфера ≈ (overdraw−1)×(PCF+свет) — окупается при overdraw opaque > ~1.5–2 (проверить счётчиком фрагментов). Трафик: запись G0+G1 = 12 Б/пиксель (25 МБ), чтение в lighting 16 Б/пиксель (33 МБ) → ~58 МБ/кадр ≈ 3.5 ГБ/с при 60 fps (пренебрежимо). 10k NPC (4.8 мс на 3 вида) — в основном вершинно-скиннинговый путь; deferred уберёт из их FS PCF+свет (ожидаемо 10–25 % FS-части), VB-стоимость останется → основной выигрыш на статике уровня. ScopeLens/RearView малы по пикселям (~8 % Primary), но G-буферы им тоже нужны (свой фрустум/набор геометрии).

**Риски:** alpha-test discard в G-буфере ломает early-z (листву 2.6 % записей можно оставить forward-ом); alpha-blend/additive остаются forward и требуют `Depth Store`; MRT 2 color + depth — ок для wgpu; нормаль писать в view-space (как X-Ray), у каждого вида свои G-буферы; MSAA GWE не использует (1 sample) — совместимо, при включении понадобятся per-sample цели; fog перенести в lighting иначе задвоится; `lmap/hemi` в 4 битах может не хватить — запасная `R8`. Из X-Ray **не тащить** в 20A: SSAO/HBAO/HDAO, volumetric shafts/smoke, minmax-SM, GI (`accum_indirect`), dynamic wet (`rain_apply_*`), MSAA/`mark_msaa_edges`, TSM, 3D-флюид, distort-пасс, bloom/DOF X-Ray.

## 4. Ключи rspec_*/shaders_new_*/shaders_vanilla и их значение для GWE

Все 6 rspec имеют одинаковый набор ключей; порядок столбцов: minimum, low, gw_competitive, default, high, extreme.

| Ключ | min | low | comp | default | high | extreme | Тип | Значимость для GWE |
|---|---|---|---|---|---|---|---|---|
| `r2_sun` | off | off | off | off | off | **on** | bool | солнце (`R2FLAG_SUN`); в GW выключено почти везде — для GWE брать `on` + lumscale |
| `r2_sun_lumscale/_amb/_hemi` | 1/0.5/0.6 во всех 6 | | | | | | float | `shaders_new_*`: **2.5 / 1.0 / 1.1**; vanilla 1/1/1 → баланс солнце/амбиент в lighting |
| `r2_ssao` | off | off | off | st_opt_low | st_opt_medium | st_opt_high | token 0..4 | SSAO (в 20A не делать) |
| `r2_ssao_mode` | disabled | disabled | disabled | default | (нет) | (нет) | token | алгоритм SSAO |
| `r2_sun_quality` | low | low | low | medium | medium | high | token 0..4 | PCF/каскады солнца → ориентир CSM GWE |
| `r2_sun_shafts` | off | off | off | low | medium | high | token 0..3 | объёмные лучи |
| `r2_volumetric_lights` | off | off | off | on | on | on | bool | волюметрика источников |
| `r3_dynamic_wet_surfaces` | off | on | off | on | on | on | bool | мокрые поверхности (20B+, не 20A) |
| `r3_volumetric_smoke` | off | off | off | off | on | on | bool | дым |
| `r4_enable_tessellation` | off | off | off | off | on | on | bool | tess-варианты deffer |
| `r2_steep_parallax` / `r2_detail_bump` | off/off | off/off | off/off | on/on | on/on | on/on | bool | варианты `_steep`/`_d`/`_db`/`-hq` |
| `r2_soft_particles` / `r2_soft_water` | off/off | off/off | off/off | on/on | on/on | on/on | bool | `particle`/`water_soft` |
| `r2_gi` | off | off | off | off | off | off | bool | GI не используется |
| `r2_tonemap` (+`_adaptation 0.2`, `_amount 1`, `_lowlum 0.4`, `_middlegray 1.1`) | on и те же числа во всех | | | | | | bool+float | ориентир тонмапа X-Ray для Composite |
| `r3_msaa` | off | off | off | off | off | off | token off/2x/4x/8x | MSAA везде off |
| `r2_ls_bloom_threshold` / `r2_ls_squality` / `r2_ls_bloom_fast` | 1/0.5/off | 1/0.70/off | 1/0.5/off | 1/0.8/off | 1/0.9/off | 1/1/off | float/bool | bloom X-Ray |
| `r2_dof_enable` (+`r2_dof*`) | off | off | off | on | on | on | bool/float | DOF |
| `r2_sun_near/far/near_border` | 30/180/0.75 | 30/180/0.75 | **20/120**/0.75 | 30/180/0.75 | 30/180/0.75 | 30/180/0.75 | float | дальности каскадов |
| `r2_sun_depth_{near,far}_{bias,scale}`, `r2_sun_tsm*` | во всех: near_bias 0.00007, far_bias −0.00002, scale 1, tsm on, tsm_bias −0.01, tsm_proj 0.3 | | | | | | float/bool | ориентир CSM GWE (`depth_bias 0.0015`, `normal_bias 0.04`) |
| `r__geometry_lod` / `r__tf_aniso` / `r__detail_density` / `r__detail_radius` / `r__wallmark_ttl` | 0.5/1/0.6/50/20 | 0.5/1/0.6/50/30 | 0.45/1/0.30/35/15 | 0.75/4/0.6/50/40 | 1.0/8/0.6/50/50 | 1.2/16/0.6/50/60 | float/int | LOD, анизотропия, детали |
| `r__render_scale` / `r__supersample` | 1 / 1 во всех | | | | | | float/int | масштаб рендера/SSAA |
| `rs_vis_distance` / `rs_skeleton_update` / `texture_lod` | 0.5/32/3 | 0.75/32/2 | 0.45/32/3 | 1/32/auto | 1/32/0 | 1/32/0 | float/int | видимость, частота скелета, LOD текстур |
| `r__actor_shadow` | off | (нет) | off | (нет) | (нет) | (нет) | mask | тень актёра |
| `r1_dlights_clip 20..50`, `r1_glows_per_frame 16`, `ph_iterations 18`, `r2_slight_fade 0.5`, `ai_use_torch_dynamic_lights`, `snd_targets 24/200`, `snd_cache_size auto` | varies | | | | | | — | не шейдерные |

`shaders_new_default.ltx` / `shaders_new_high.ltx` (ключи одинаковы; различны только отмеченные значения): `r4_new_shader_support on`; `ssfx_gloss_method 1`; `ssfx_gloss_minmax (0.6,0.9,0)`; `ssfx_wetsurfaces_1 (0.5,1.4,0.7,1.25)`; `ssfx_wetsurfaces_2 (0.8,1.5,0.2, 1.0 / 0.35)`; `ssfx_wetness_multiplier (1,0.3,0)`; `ssfx_rain_1 (2,0.1,0.6,2)`, `ssfx_rain_2 (0.7,0.1,1,0.5)`, `ssfx_rain_3 (0.5,1,0,0)`; `ssfx_grass_interactive (1,8,2000,1 / 1,15,5000,1)`; `ssfx_grass_shadows (0,0.35,30,0 / 3,1,50,0)`; `ssfx_int_grass_params_1 (1,1,1, 25 / 60)`; `ssfx_int_grass_params_2 (1,5,0.3,2)`; `ssfx_shadow_cascades (20,60,160 / 30,110,300)`; `ssfx_lightsetup_1 (0.35,0.5,0,0)`; `ssfx_florafixes_1 (0.3,0.21,0.3,0.21)`; `ssfx_florafixes_2 (2,1,0,0)`; `ssfx_blood_decals (0.6,0.6,0,0)`; `ssfx_hud_drops_1 (0,0,30,0.05)`, `ssfx_hud_drops_2 (0.225,1.25,0,2)`; `ssfx_wpn_dof_1 (0.15,0.4,0,1.1)`, `ssfx_wpn_dof_2 0.15`; `ssfx_is_underground 0`; `r2_sun_lumscale 2.5`, `r2_sun_lumscale_amb 1.0`, `r2_sun_lumscale_hemi 1.1`. Типы: `on/off`, int, float, кортежи `(...)` из 3–4 чисел.
`shaders_vanilla.ltx`: `r4_new_shader_support off`, `r2_sun_lumscale 1.0`, `_amb 1.0`, `_hemi 1.0`.

**Важно:** в исходниках `xray-16\src` нет ни одной строки `ssfx_*` и `r4_new_shader_support` (grep пуст) — в текущем движке они **не читаются**; `ssfx_shadow_cascades` есть только как скрипт `GlobalWar\gamedata\scripts\ssfx_shadow_cascades.script` (Anomaly SSFX, шлёт `get_console():execute("ssfx_shadow_cascades (...)")`, которого в движке нет). `r2_sun_lumscale*` читаются (`xrRender_console.cpp:994-996`, `Light_DB.cpp:273`). Для GWE реализовать самим: `r2_sun_lumscale*`, `ssfx_shadow_cascades` (3 каскада), `ssfx_gloss_minmax`, `ssfx_wetsurfaces_*`, `ssfx_rain_*`, `r__geometry_lod`/`r__tf_aniso`/`r__detail_*`.

## 5. Покрытие материалов

- Отдельной папки материалов (`gamedata\materials`, `level_materials.ltx`) **нет** ни в `C:\Games\stalker\GW\GlobalWar\gamedata`, ни в `D:\Games\GlobalWarRust\gamedata` (там: `ai, anims, configs, fonts, levels, meshes, scripts, shaders, sounds, spawns, textures`). Единственный `.ltx` с `shader =` в GW — `configs\fonts.ltx`. `levels\*\level.ltx` (36 файлов) — конфиг уровня, не материалы.
- Материалы задаются **в `levels\<lvl>\level`** (chunk `fsL_SHADERS`, парсер GWE: `gwe-assets-xray\src\level.rs:495-560`): строки `"<blender>/<texture>[,lmap#N_1,lmap#N_2]"`, напр. `def_shaders\def_vertex/mtl\wall_1,lmap#2_1,lmap#2_2`; `default/...` — дефолтный deffer. THM (bump/detail/gloss) — в `textures\` (`gwe-assets-xray\src\materials.rs:87-140`).

| Уровень | записей `shader/texture` | уникальных (shader+texture) | по классам GWE (эвристика по имени) |
|---|---|---|---|
| factory | 1017 | 1017 | opaque 960, blend 23, aref 17, additive/emissive 15 |
| labx8 | 154 | 154 | opaque 129, blend 4, aref 4, additive 11 |
| factory+labx8 | 1171 | 675 уникальных texture | opaque 1087 (92.8 %), blend 34 (2.9 %), aref 31 (2.6 %), additive 19 (1.6 %); с lmap — 934 (79.8 %) |
| все 37 уровней | 19482 | — | `default` 14188 (72.8 %), `def_vertex` 2812 (14.4 %), `def_objects_lod` 572 (2.9 %), `def_aref` 474 (2.4 %), `flora\leaf_wave` 376 (1.9 %), `flora\trunk_wave` 212 (1.1 %), `def_trans` 138 (0.7 %), `selflight` 110, `def_aref_v` 109, `def_trans_v` 108, `effects\glow` 100, `wallmarkblend` 93, `wallmarkmult` 92, `lightplanes` 54, `water` 16, `waterstuden` 9, `def_refl_trans` 6, `models\window` 4, `waterryaska` 4, `def_objects_lod_trans` 2, `flare`/`def_refl_alpha_heli`/`xwindows` по 1 — **25 уникальных имён** |

`blend_mode_of_shader` (`gwe-app\src\level.rs:576-586`) знает 12 имён; не покрыты `def_objects_lod_trans`, `def_refl_trans`, `def_refl_alpha_heli`, `models\window`, `waterstuden`, `waterryaska`, `flare` (уйдут в Opaque — для `def_*_trans` неверно, но это 6+2+1 записей из 19482).

Топ-20 имён текстур материалов (factory+labx8): `wall\wall_ceiling_01` 16, `mtl\mtl_bochka_01` 13, `briks\briks_br4` 10, `roof\roof_smola` 10, `floor\floor_tile_01` 10, `crete\crete_beton_dirt_01` 9, `wood\wood_stolb_iov` 9, `grnd\grnd_shlak_02` 9, `crete\crete_beton_pod_03` 8, `wood\wood_chipboard1_dirt` 8, `crete\crete_stena_ch_14` 8, `prop\prop_verevka` 8, `wood\wood_doski` 7, `mtl\mtl_railroad_items` 7, `crete\crete_walls_old_01` 7, `mtl\mtl_pod_01` 7, `wood\wood_plank6` 7, `wood\wood_plank8` 7, `mtl\mtl_rza_02` 7, `ston\ston_white_wall_a` 6. Всего 548 уникальных имён; по каталогам: `mtl` 242, `prop` 241, `crete` 144, `wood` 99, `wall` 88, `ston` 81, `veh` 37, `briks` 32, `door` 31, `floor` 31. (Оценка по ASCII-строкам файла уровня; может слегка отличаться от парсера GWE.)

Вывод: ~95 % геометрии — opaque deffer с lmap; deferred покрывает её, forward нужен для воды/стёкол/листвы/glow.

## 6. Рекомендации по 20B и 20C

### 6.1 20B — что делать в первую очередь (без эталонов RenderDoc)

Приоритет 1 — **небо/погода по ltx** (дёшево, даёт сразу проверяемый эффект). Ключи секций `[default_weather_NN]` (`weathers\weather_default.ltx`, по часу суток; аналогично `weather_default_clear/groza/pasmurno/rain`, `weather_marsh/rain/hospital/radar/prypyat/stancia/surge/yantar/indoor/arena.ltx`, `dynamic_weather_sections.ltx` 100 КБ, `environment.ltx` 21 КБ, `env_ambient.ltx`): `sky_texture`, `sky_rotation`, `sky_color`, `clouds_texture`, `clouds_color` (5 чисел), `far_plane`, `fog_distance`, `fog_color`, `fog_density`, `rain_density`, `rain_color`, `thunderbolt`, `bolt_period`, `bolt_duration`, `wind_velocity`, `wind_direction`, `ambient`, `lmap_color`, `hemi_color`, `sun_color`, `sun_dir` (2 числа), `env_ambient`. GWE уже парсит `fog_color/sky_color/sun_color` (`sky.rs:123-260`) — расширить до `sky_texture/sky_rotation/clouds_texture/clouds_color/sun_dir/wind_*` (как `sky2.ps:16-26`, `clouds.ps`), fallback — текущий градиент (`shaders.rs:915-982`).
Приоритет 2 — **вода**: `water.ps:22-106` (env-cube отражение, 2 слоя `s_nmap` с анимацией из `shared\waterconfig.h`, `water_intensity`, `s_base`, `s_leaves`), `waterd.ps` (`s_distort`), `water_soft.ps` (мягкость по depth). В GWE: плоскость воды в transparent-пассе, отражение процедурного неба по reflect-вектору, fresnel; SSR (`r3_water_refl` off..ultra, `xrRender_console.cpp:98-105`) и листья — позже. Вода рисуется после deferred-lighting (depth из G-буфера).
Приоритет 3 — **частицы**: `particle_blend`/`particle` (add)/`particle_s-aadd`/`particle_alphaonly`, `particle_hard`, мягкие (`s_position`), `particle-distort` позже; материалы — `.s`-алиасы `particles_xadd.s`/`particles_xdistort.s`; в `Blender_Particle_deferred.cpp:79-140` — набор blend-режимов. GWE сейчас частиц не имеет вовсе.
Приоритет 4 — дождь/молнии (`effects_rain.s`, `thunderbolt.ltx`), мокрые поверхности (`rain_apply_*`, `ssfx_wetsurfaces_*`) — только после deferred (правят G-буфер) либо как пост-эффект.

### 6.2 20C — эталоны без RenderDoc (`captures` и `screenshots` пусты)

1. **Внутридвижковые референсы GWE:** `gwe-app --level factory --frames N --screenshot out.png --metrics-out m.json` (`main.rs:237-346`), `ViewPass`/`GpuPassStat`/`FrameReport` (`renderer.rs:153-238`); результаты складывать в `captures\` (сейчас пусто) как регрессионные эталоны «до/после».
2. **Метрики изображения:** средняя/медианная luminance (linear и sRGB), перцентили P1/P5/P50/P95/P99, гистограмма (64 бина), RMS-контраст, доля клиппинга (≤5 и ≥250), тон/насыщенность по зонам (верх — небо, низ — земля, центр); сравнение версий — PSNR/SSIM на одном и том же кадре (`--frames` детерминирован в `--headless`); для мультивыдов — согласованность неба/освещения в перекрытии Primary vs ScopeLens/RearView.
3. **Числовые ориентиры из GW-конфигов:** `r2_sun_lumscale/_amb/_hemi` 2.5/1.0/1.1 (`shaders_new_*`); `r2_tonemap_middlegray 1.1`, `_lowlum 0.4`, `_adaptation 0.2`, `_amount 1`; `r2_ls_bloom_threshold 1`; `ssfx_shadow_cascades` 20/60/160 (default) и 30/110/300 (high) при X-Ray 20/40/160 (`render_phase_sun.cpp:14-22`) и текущих GWE `cascades=2, max_distance=120, split_lambda=0.8` (`shadow.rs:70-76`) → цель 3 каскада, near ~20 м; `ssfx_gloss_minmax (0.6,0.9)`, `ssfx_gloss_method 1`; `r__geometry_lod 0.45–1.2`, `r__tf_aniso 1–16`, `r__detail_density 0.3–0.6`.
4. **Формульные ориентиры X-Ray** для сверки кривой освещения: `combine_1.ps` — `color = D*(L + hdiffuse*occ) + spec` (спекул из 3D LUT `s_material` 128×256×4, `r2_types.h:94-96`; у GWE Blinn-Phong — осознанное упрощение); lmap-ветка `light = 2*(lm.rgb + amb*(0.6+0.4*hm.a) + sun*hm.g)` (уже перенесена в `shaders.rs:408-415`); tonemap X-Ray — `tonemap(low,high,color,tm_scale)` (у GWE Reinhard/ACES, `shaders.rs:885-913`).
5. Ограничение: сравнение с реальным кадром X-Ray возможно только отдельным запуском GW с RenderDoc (вне этой разведки). Пока все эталоны 20C — регрессионные (GWE vs GWE) и числовые цели из ltx.
