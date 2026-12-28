# 35. Разведка для волны 20B — погода и эффекты

> **Статус на 28.12.2026 — Реализовано** · [Сводка](README.md#status) · `becdfb2`
>
> Завершена разведка погодных LTX, неба, воды и форматов эффектов. Базовый вариант реализован в 20B.
>
> **Границы реализации**
>
> Полная поддержка `particles.xr`, `level.ps_static`, `env_ambient.particles` и брызг открыта.
>
> Проверено по [`render/sky.rs:194`](../crates/gwe-render/src/sky.rs#L194), [`app/weather_app.rs:232`](../crates/gwe-app/src/weather_app.rs#L232).

Разведка выполнена, отчёт:

## 1. Погода / небо

**Файлы**: `GlobalWar\gamedata\configs\weathers\` — **27 `.ltx`**. Погодные (со своими секциями-часами): `weather_default{,_clear,_groza,_pasmurno,_rain}`, `weather_default_clear`, `weather_marsh(_edited)`, `weather_rain`, `weather_arena`, `weather_map`, `weather_prypyat`, `weather_radar`, `weather_sarkofag`, `weather_stancia`, `weather_yantar`, `weather_hospital`, `weather_indoor`, `weather_generator`, `weather_surge`. Служебные: `environment.ltx` (таблица `dw_*` ↔ `dw_*`, 21 КБ), `dynamic_weather_sections.ltx` (100 КБ, ~250 переходов `dw_a_b_N`), `env_ambient.ltx`, `flares.ltx`, `thunderbolt.ltx`, `snd_channels.ltx`, `weather_dynamic_graphs.ltx`, `weather_effects.ltx` (2 строки).

**Структура**: файл = `[sect_<имя>]` с 24 строками `01:00:00 = <имя>_01` + 24 секции `[<имя>_00]..[<имя>_23]` (`weather_default.ltx:1-26`, `:28-626`). «Полных» файлов 8 (25 секций), коротких (1–4 часа) 6; `weather_generator.ltx` 1 таблица + 3 секции (`generator_19/21/191`).

**Ключи** (комментарии после `;` срезаны, 475 разных, из них ~250 `dw_*`):

| ключ | вхожд. | файлов | пример |
|---|---|---|---|
| sky_color, fog_color, sun_color | 245 | 19 | `1.0, 1.0, 1.0` / `0.478, 0.506, 0.545` / `0.50, 0.47, 0.415` |
| hemi_color | 244 | 18 | `0.76, 0.795, 0.845, 1` |
| fog_distance, far_plane | 244 | 18 | `350` (диапазон 150…9000, мода 350/125 раз) |
| fog_density | 244 | 18 | `0.9` |
| clouds_color | 244 | 18 | `0.675, 0.675, 0.620, 0.5, 1.7` (rgb, w, множитель) |
| sky_texture, clouds_texture | 244 | 18 | `sky\sky_19_cube`, всегда `sky\sky_oblaka` |
| sky_rotation | 244 | 18 | `0` (1 файл `180` = `weather_generator`) |
| sun_dir | 244 | 18 | `-47.0, 10` |
| ambient, lmap_color, rain_color, bolt_period/duration, rain_density, wind_* | 244 | 18 | `0.0725, 0.075, 0.0775`; `rain_density` 0…1 (91≠0 из 247); `wind_velocity` 0…20 (82≠0) |
| env_ambient | 241 | 17 | `ambient_env_day` |
| flares | 209 | 13 | `flares_sun_rise` |
| thunderbolt | 52 | 10 | `thunderbolt_collection_default` |
| water_intensity, sun_shafts_intensity | 72 | 3 | `0.1` / `0.0` |

Плюс в `env_ambient.ltx`: `particles = nature\fog_stormy` (10 вхожд.), `effects = ae0_effect_*` (9), `life_time`, `offset`, `wind_gust_factor`, звуки; в `thunderbolt.ltx`: `lightning_model`, `color_anim`, `gradient_*`, `altitude`, `tilt`, `delta_longitude`, `min_dist_factor`. Ключа `snow` нет ни в одном файле (0 совпадений).

**Что читает xray-16** (`xray-16\src\xrEngine\Environment_misc.cpp:336-429`): `sky_texture` (+ суффикс `#small` → env-карта для моделей), `clouds_texture`, `clouds_color` (5 чисел), `sky_color`, `sky_rotation` (в радианы), `clouds_rotation` (по умолчанию = sky_rotation), `far_plane`, `fog_color/fog_density/fog_distance`, `rain_density` (clamp 0..1), `rain_color`, `wind_velocity`, `wind_direction`, `hemi_color`, `sun_color`, `ambient`, `env_ambient`, thunderbolt, `sun_shafts_intensity`, `water_intensity`. `sun_dir` → `sun_dir.setHP(deg2rad(sunVec.y), deg2rad(sunVec.x))` (`:388-397`): **первое число = высота (отрицательная = ниже горизонта/рассвет), второе = азимут 291°**.

**Как рисуется небо** (`xray-16\src\Layers\xrRender\dxEnvironmentRender.cpp`): текстура неба — **TextureCube** (`sky2.ps` `TextureCube s_sky0/1`, `samp` rtlinear), геометрия — «полубокс» 12 вершин / 20 треугольников (`:15-53`), поворот `rotateY(sky_rotation)` (`:231-233`), цвет = `sky_color * tonemap` (`sky2.vs`), `*0.33` в ps. Облака — отдельный купол (`xrHemisphereVertices(2)`, `Environment.cpp:51-55`), масштаб `(10, 0.4, 10)`, два слоя 2D `s_clouds0/1` (`sky_oblaka`), тайлы/скорость — `r3\shared\cloudconfig.h`, `clouds.vs`.

**В GWE сейчас** (`gwe\crates\gwe-render\src\sky.rs`): процедурный градиент (zenith/horizon/ground + sun disc/glow), поля `SkySettings:26-44`; `Weather:123-143` читает только `sky_color, fog_color, fog_density, fog_distance, sun_color, ambient, wind_velocity, wind_direction`; секция берётся только `*_12` (`:203-211`); рисование — фуллскрин-треугольник на far plane (`renderer.rs:1634-1650`, `4922-4930`, вкл/выкл `--sky/--no-sky`, `main.rs:562-563`). **Нет**: текстуры неба/кубокарты, облаков, `sky_rotation`, `far_plane`, `sun_dir`, `hemi_color`, `clouds_color`, `rain_*`, `env_ambient`, флейров/молний, часа суток (только `_12`).

**Текстуры неба** `D:\Games\GlobalWarRust\gamedata\textures\sky`: 20 кубокарт `sky_*_cube.dds` — DDS **cubemap** (`caps2=0xFE00` = 6 фейсов), **512×512 DXT1, без мипов, 786 560 байт** (6×131 072+128); `*#small.dds` 32×32; `sky_oblaka.dds` — 2D 512×512 DXT5 (262 272). **11 из 27 имён из ltx отсутствуют**: `sky_1_cube, sky_11_cube, sky_21_cube, sky_yantar_cube, sky_black`, и все `sky_{3,8,17,18,19,20,21}_dx9_cube`. RHI: `TextureDesc` (`gwe\crates\gwe-rhi\src\lib.rs`) — только width/height/format/mip_levels, **кубокарт нет** (wgpu `TextureDimension::D2`, view `D2`, `gwe-rhi-wgpu\src\lib.rs:429,628`). `DdsFile` (`dds.rs:532,571`) парсит `caps2/array_size`, но загрузка — одна 2D-поверхность.

## 2. Вода

- В X-Ray вода — **материал уровня** в `fsL_SHADERS` файла `level`: `effects\water/water\water_water` → блендер `effects_water.s` (`shader:begin("water_soft")`, blend srcalpha/invsrcalpha, `zb(true,false)`, `distort(true)`, `fog(true)`), текстуры `water\water_dudv`(nmap), `water\water_normal`, `s_env0/s_env1 = $user$sky0/1` (**та же кубокарта неба**), `water\water_foam`; второй проход `waterd_soft` — distort-копия.
- **Проверено по `level`-файлам** (бинарь, таблица шейдеров): `factory` — 1 запись `effects\water/water\water_water` + **4 записи `def_shaders\def_aref/water\water_pool1`** (лужи, alpha-test, с lmap#7/8/11/13); `labx8` — 1 запись `effects\water/water\water_water`. Имён `water_soft`/`flui`/`fluid` в таблицах нет (там только имена блендеров). Скан всех 37 уровней `GlobalWar\gamedata\levels`: **16 из 37 имеют `effects\water/`** (по 1 записи: limansk, red_forest, l10u_bunker, yantar, deadcity, hospital, rostok, zaton, pripyat, generators, labx8, jupiter(_underground), k00_marsh, l03u_agr_underground, factory).
- Текстуры (`textures\water`): `water_water.dds` 512² DXT5 (349 680), `water_foam.dds` 512² DXT5, `water_normal.dds` 256² 349 652 байт (несжатый/масочный формат, не DXT) + **анимация `.seq`** (`water_normal.seq` 661 Б, 29 кадров `water_normal_0..28`), `water_dudv.dds` 256² DXT1 (+29 кадров), `water_pool1.dds` 128² DXT5 + 50 кадров.
- Шейдер `r3\water.ps`: `base` (альфа-канал = прозрачность), `n0+n1` из s_nmap (две прокрутки через `shared\watermove.h`), `Nw = M·(n0+n1-1)`, отражение из sky-кубокарты с «ремапом» `vreflect.y = y*2-1`, `fresnel=pow(saturate(dot(vreflect,v2point)),9)`, `amount=0.15+0.25*power`, `final = lerp(c_reflection, base.rgb, base.a) * c0*2`; soft-water по глубине (`exp(-4*depth)`, цвет `0.1*water_intensity`), пена по глубине. Параметры волн: `r3\shared\waterconfig.h` (SHIFT_HEIGHT 1/30, SPEED 25, TILE 1.0/1.1, AMP 0.15/0.55, POWER 1.0).
- **В GWE**: `effects\water` уже в `AlphaBlend` (`gwe\crates\gwe-app\src\level.rs:580`), прозрачный пасс с depth-read/no-write есть (`renderer.rs:1293,4783-4791`), но вода рисуется как обычная текстура (`MaterialSpec:528-542` = base, lightmap, hemi, lightmap_base_uv, blend) — без нормал-мапы, отражения, fresnel, глубины.
- **Минимум для 20B**: признак `Water` в `MaterialSpec` (по `effects\water`), пасс/ветка шейдера: `water_water` (альфа) + `water_normal` с прокруткой по времени, `env` = небо (процедурный градиент или кубокарта-атлас), fresnel-микс, `rain_density`-зависимая рябь; soft-depth и distort-копию — отложить.

## 3. Частицы / эффекты / дождь

- **Данных частиц на уровнях нет**: `level.particles`, `level.particles0`, `level.environment` — **0 из 37** (и в `D:\Games\GlobalWarRust\gamedata\levels` — там всего 3 уровня: factory, labx8, ещё один). Есть: `level.env_mod` 37/37 (12 байт = пусто у 29; модификаторы у 8: `l03u_agr_underground, l04u_labx18, l05_bar(270 Б), l08u_brainlab, l10u_bunker, l12u_control_monolith(184), l12u_sarcofag(184), l13u_warlab`), `level.fog_vol` 37/37 (у factory/labx8 — 6 байт, пусто), `level.ps_static` 28/37 (582 Б в factory, 135 Б в labx8) — **статические частичные системы** уровня (`xray-16\src\xrGame\Level_load.cpp:36-60`: чанки = имя эффекта + матрица).
- Библиотека частиц: `GlobalWar\gamedata\particles.xr` (3 360 737 Б; в `D:\Games\GlobalWarRust\gamedata` **отсутствует**). Формат — скомпилированная PS-библиотека (`xray-16\src\xrParticles\PSLibrary.cpp:28`), имена внутри есть (`nature\fog_stormy` — 23 вхождения), но парсера в GWE нет (слово `particle` встречается только в `ogf.rs`, `shader_names.rs`, `zones.rs`).
- Шейдеры семейств: `particle.vs/ps`, `particle_alphaonly.ps`, `particle_blend.ps`, `particle_distort(.hard).ps`, `particle_hard.ps`, `particle_s-{add,aadd,blend}.ps`, `particle-clip.vs`, `particles_xadd.s`, `particles_xdistort.s`, `deffer_particle.vs/ps`; дождь: `effects_rain.s` (stub_default, blend srcalpha, aref), `rain_layer.ps`, `rain_apply_gloss.ps`, `rain_apply_normal.ps`, `rain_patch_normal(_new).ps`. `GweShaderFamily::{Particle,Rain}` уже есть в `shader_names.rs:43-46`.
- **Эффекты на уровнях** (имена в `fsL_SHADERS`): `factory` — `effects\glow`×3 (`glow_orange, glow_orange_bright, glow_white`), `effects\lightplanes`×2 (`glow_yellow, lights_ray1`), `effects\water`; `labx8` — `effects\glow`×3 (`glow_04, glow_red2, glow_white`), `effects\lightplanes`×4 (`glow_galogen, glow_yellow, lights_ray1, prop_web`), `effects\wallmarkblend`×2 (`decal_musor_pol1/2`), `effects\wallmarkmult`×2 (`decal_graz2/3`), `effects\water`. Имён `rain`/`particles`/`sky` в таблицах нет. (`glow`/`lightplanes` GWE уже рисует additive-пассом.)
- **Дождь в X-Ray** — не частичная система: CPU-симуляция **до 2500 квадов** вокруг камеры (`Rain.cpp:208-236`: `max_desired_items=2500`, `source_radius=12.5`, `source_offset=40`, `drop_length=5`, `drop_width=0.30` в `dxRainRender.cpp:25-26`), количество `floor(0.5*(1+rain_density)*2500)`, шейдер `SH_Rain = "effects\rain"` + текстура `fx\fx_rain` (`dxRainRender.cpp:45`; `fx\fx_rain.dds` 64×64 DXT5, 5 616 Б), плюс брызги из `dm\rain.dm`; при `rain_density < EPS` не рисуется.
- **Реалистично в 20B**: дождь CPU-квадами (в world-space, как в X-Ray): интенсивность = `rain_density`, цвет `rain_color`, наклон/снос от `wind_velocity`/`wind_direction`. RHI это позволяет: `BufferDesc{size, usage, mapped_at_creation}` + `write_buffer` + `draw/ draw_indexed`, есть `VertexStepMode::Instance`, но point sprites нет (не нужны). Бюджет: 2500 квадов × 4 вершин = 10 000 вершин/кадр (~250 КБ). Снега в данных нет → вне скоупа. Костры/аномалии, `env_ambient.particles` (`fog_stormy`), `ps_static` — вне 20B.

## 4. Ограничения, риски, программа 20B

Уже есть: процедурное небо + `--weather` (`main.rs:564-576`, путь `weather_path:767-778`, применение `apply_sky_options:784-828`), туман (`Environment{fog_color, fog_density}`), HDR/тонмап, прозрачный (AlphaBlend) и additive пассы, `--screenshot`, `--frames`, `--dump-bindings`, `--report-shaders` (`main.rs:371,356,390,458`).

Риски: RHI только 2D-текстуры (кубокарта = атлас 3×2 + ручной выбор фейса в шейдере, либо расширение RHI до `D3/Cube`); в DDS-парсере кубокарта не разворачивается (`caps2` читается, загрузка — 1 поверхность); 11 из 27 имён `sky_texture` битые → нужен фолбэк на градиент; `water_normal`/`water_dudv` — `.seq` анимации (29 кадров, нужно решить: 1 кадр + 2 прокрутки UV или чтение `.seq`); парсера `particles.xr` / `ps_static` / `env_mod` нет; `far_plane` в GWE нигде не участвует (нет дальней плоскости отсечения).

Предлагаемая программа 20B (в порядке отдачи/рисков):
1. **Небо из погоды**: грузить `sky_texture` из выбранной секции (DDS cubemap → атлас 3×2, 512 DXT1 → 1536×1024 DXT1), поднять `sky_rotation`, `far_plane`, `sun_dir` в `Weather`; в sky-шейдере — выбор фейса по направлению луча, `cube * sky_color`, опция «градиент как фолбэк» для отсутствующих текстур (11 имён). Проверка: юнит-тесты парсинга (`sky_rotation/-180`, `far_plane`, `sun_dir`), скриншоты `--weather weather_default_clear` / `weather_default_rain` / `weather_default` — различие пикселей неба >10 %, средний цвет горизонта ≈ `fog_color`; `--no-sky` пиксель-в-пиксель без изменений.
2. **Облака**: купол (`xrHemisphereVertices(2)`-подобный) или слой в sky-шейдере по сфере, 2 слоя `sky_oblaka` (512 DXT5), тайлы/скролл как в `clouds.vs` + `cloudconfig.h`, цвет из `clouds_color` (rgb, w, множитель). Проверка: при `clouds_color.w≈0` (`weather_default_clear_07/08`) облака не видны; при `1.0` (`rain_16`, `groza_12`) — плотный слой; сравнение скриншотов.
3. **Вода** (16/37 уровней): пометить `effects\water` как `Water`, отдельный пасс (blend, depth read, no write) или ветка world-шейдера: base.a + `water_normal` (прокрутка UV по времени, `watermove.h`), отражение неба (тот же атлас/градиент), fresnel `pow(dot,9)`, `amount=0.15+0.25*power`. Проверка: `--screenshot` factory/labx8 — вода отражает кубокарту, при смене погоды цвет воды меняется; флаг отключения воды для A/B; профиль кадра без регресса (1 материал на уровень).
4. **Дождь**: слой `effects\rain` — CPU-квады до 2500 (`fx\fx_rain` 64 DXT5), интенсивность из `rain_density`, цвет `rain_color`, снос ветром. Проверка: `weather_default_rain` (0.85) и `weather_default_groza` (1.0) → видимые штрихи, `weather_default_clear` (0.0) → 0 вершин, скриншот идентичен прежнему.

Отложить: soft-water по глубине и distort-проход (`waterd_soft`), молнии/гром (`thunderbolt.ltx`, 10 файлов), линзовые флейры (`flares.ltx`), `env_ambient.particles`, `level.env_mod`/`fog_vol`, `level.ps_static`, полный парсер `particles.xr`, снег (данных нет), кубокарта-envmap для моделей (`#small`), интерполяция по часам суток и `weather_generator`/маршруты `environment.ltx`.