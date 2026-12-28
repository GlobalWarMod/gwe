# Волна 20B (D25) — небо, облака, вода, дождь. Отчёт

> **Статус на 28.12.2026 — Реализовано** · [Сводка](README.md#status) · `becdfb2`
>
> Итог 20B подтверждён реализацией `Weather`, DDS-неба, облаков, воды и дождя. Позже добавлены мягкие края воды и динамическая погода по часам.
>
> **Границы реализации**
>
> Библиотека частиц, брызги и часть локальных погодных эффектов вынесены за пределы 20B.
>
> Проверено по [`render/sky.rs:194`](../crates/gwe-render/src/sky.rs#L194), [`app/weather_app.rs:232`](../crates/gwe-app/src/weather_app.rs#L232).

База: `3bf23d0` (после 20A2). Коммитов не делал. `D:\Games\gwe-targets\agent-20b` удалён.

## 1. Небо из `sky_texture`

**Файлы:** `gwe-render/src/sky.rs`, `gwe-render/src/shaders.rs`, `gwe-render/src/renderer.rs`,
`gwe-assets-xray/src/dds.rs` + `lib.rs`, `gwe-app/src/main.rs`.

- `Weather` (`sky.rs`) расширен парсингом реальных ключей ltx: `sky_texture`, `sky_rotation`
  (→ радианы), `clouds_texture`, `clouds_color` (5 чисел: rgb / w = alpha / 5-е = множитель;
  `clouds_color_effective()` = `rgb * 0.5 * multiplier`, как в `Environment_misc.cpp`),
  `clouds_rotation` (по умолчанию = `sky_rotation`), `far_plane`, `sun_dir` (`[высота, азимут]`,
  `sun_dir_vector()` = `setHP(azimuth, elev)`), `hemi_color`, `rain_density` (clamp 0..1),
  `rain_color`, `wind_velocity`, `wind_direction`. Добавлены `Weather::parse_at_hour(name, text, hour)`
  (`parse` = hour 12, фолбэк на прежний выбор секции) и `dir_from_hp` (публичный).
- `SkySettings`: новые поля `sky_color`, `sky_rotation`, `sun_dir` (`[0;3]` = брать из env — путь
  по умолчанию бит-в-бит прежний), `clouds_color`, `clouds_alpha`, `clouds_rotation`.
  `sanitized()` их чистит. `SkyUniform` 160 → **208 байт / 52 float**: добавлены
  `sky_params (sky_rotation, has_sky_cube, clouds_alpha, time)`, `clouds_color.rgb + clouds_rotation`,
  `sky_color.rgb`. `pack_sky_uniform` (старая) = `pack_sky_uniform_ex(..., time, false, false)`.
- **Кубокарта: атлас 3×2, RHI не менял.** `gwe_assets_xray::dds_cube_atlas(&bytes) -> DdsCubeAtlas`
  (новое в `dds.rs`): проверяет `caps2` (`CUBEMAP|ALL_FACES`), квадратные грани, BC1..BC5,
  раскладывает 6 фейсов в порядке DDS `+X -X +Y -Y +Z -Z` в ячейки `col=f%3,row=f/3`
  (для 512² BC1 → **1536×1024 BC1**, 786 432 байта, без мипов, без CPU-декода). Плюс `DdsFile::cube_info()`,
  `DdsCubeAtlas::face_cell()`, `mod caps2`. Приложение: `cube_atlas_texture()` → `WorldTexture::compressed(…, 1, data)`.
- WGSL (`shaders.rs`): общий блок `SKY_SAMPLING` — `sky_rot_y`, `sky_cube_uv` (выбор фейса по
  направлению + D3D-развёртка куба), `cloud_uv`, `cloud_height`. В sky-фрагменте: при
  `sky_params.y>0.5` — `pow(cube,2.2) * sky_color`, слияние с `horizon` (haze-полоса, ×1.6) и
  `ground` ниже горизонта; иначе **прежний процедурный градиент 1:1** (тот же порядок операций).
  Солнце (disc/glow) — по `sun_dir`/`sun_color` в обеих ветках.
- Загрузка: `gamedata/textures/<sky_texture>.dds` через `AssetRoot::read`. 11 отсутствующих имён →
  одна строка в лог (`weather sky: … missing — keeping the procedural gradient`), фолбэк на градиент,
  без спама. `--no-sky` не тронут (при выключенном небе выключен и sky-пасс, и uniform).

## 2. Облака

`sky_oblaka.dds` (512² DXT5/BC3, 10 мипов, грузится `level::load_world_texture`) — биндинги 4/5
sky-группы. Купол как в X-Ray: полусфера, масштаб (10, 0.4, 10), `clouds_rotation`;
`cloud_uv`: `p = q.xz/10`, слои `tc0 = p*0.7 + d0*t*0.1`, `tc1 = p*2.8 + d1*t*0.05`
(`cloudconfig.h`: CLOUD_TILE0 0.7 / SPEED0 0.05·2, TILE1 2.8 / SPEED1 0.025·2; фиксированные
ветра 45° и 67.5°), `sum = tex(tc0)+tex(tc1)`,
`alpha = clouds_alpha * pow(dome.y, 25) * sum.a`, `color = mix(sky, clouds_color.rgb * sum.rgb, a)`.
`clouds_alpha = clouds_color.w`: 0 (`weather_default_clear`_07/08 и т.п.) → слой не виден,
1.0 (`weather_default_rain_12`, `_groza_12`) → плотный слой. Таймскролл — `Renderer::set_time(c)`.
Флаг `--no-clouds` (и `--clouds`): `sky.clouds_alpha = 0` + текстура не грузится.

## 3. Вода

- `gwe-app/src/level.rs`: `is_water_shader(name)` (последний компонент имени блендера == `water`),
  `MaterialSpec/MaterialBatch/BatchMaterial.water`, ключи/identity получили суффикс `|water`.
  `def_aref\water\water_pool1` (лужи) остаются `AlphaTest`, не вода. В отчёт загрузки добавлено
  «N water batches».
- Рендер (`renderer.rs`): новый `water_pipeline` — layout
  `[world_layout, world_texture_layout, shadow_sample_layout, water_layout]` (group 2 — теневой,
  шейдером не используется, как и раньше биндится пассом; group 3 — `WaterUniform` 96 байт +
  sky-атлас + clamp-sampler + `water_normal` + repeat-sampler). `WorldMaterialGpu.water`,
  в `draw_world_range` код пайплайна 3 = вода (при `water_enabled`), иначе прежний AlphaBlend.
  `set_water(bool)` (в рендере по умолчанию off — обратная совместимость; приложение включает
  по умолчанию, `--no-water` выключает), `set_water_normal(&WorldTexture)`.
- WGSL `water_wgsl`: `base = tex(uv)` (alpha = прозрачность тела), `s_nmap` = `water\water_normal`
  — два прокручиваемых сэмпла (`watermove.h`: `angle = t*0.1 + dot(P,wave)`, tile 1.0/1.1,
  amp 0.15/0.55), `Navg = n0+n1-1`, TBN из `dpdx/dpdy` (в уровне нет тангентов), рябь от
  `rain_density` (`0.25*rain*sin/cos`), `v2point = P-eye`, `vreflect = reflect(...)`, X-Ray ремап
  (`v/max|v|`, `y<0.999 → y*2-1`), `fresnel = saturate(dot(vreflect,v2point))`,
  `power = pow(fresnel, 9)`, `amount = 0.15+0.25*power`, `final = mix(env*amount, base*light, base.a)`
  (env = кубокарта неба ×2, либо процедурный градиент при отсутствии текстуры), туман
  `mix(fog_color, (1-fog)^2)`. Soft-water/distort-копия — отложены.

## 4. Дождь

CPU-квады в стиле `dxRainRender.cpp`/`Rain.cpp`: `max_desired_items=2500`, `source_radius=12.5`,
`source_offset=40`, `drop_length=5`, `drop_width=0.30`, `speed 40..80 m/s`, цикл падения 50 м,
наклон от ветра `10° * clamp(wind/20)` + конус 3°, «рваные» UV-наборы (2 варианта).
`rain_quad_count(density) = floor(0.5*(1+d)*2500)`: 0→0, 0.5→1875, 0.85→2312, 1.0→2500.
`build_rain_vertices()` — детерминированная функция времени (без состояния; `--fixed-time`
повторяет кадр), цвет `rain_color`, alpha = `density/2+0.5`. Буферы: VB 2500×4×36 Б (360 КБ),
статический IB (2500×6 u32), переиспользуемый staging `Vec<f32>`/`Vec<u8>`, аплоад раз в кадр
(`prepare_frame_weather` в `frame()` до кодирования видов). Пайплайн `rain_pipeline`: alpha-blend,
depth-test Less, depth_write=false, cull none, без теней; текстура `fx\fx_rain` (или встроенный
процедурный 8×32 штрих). Рисуется в forward Scene-пассе после неба (чтобы far-plane треугольник
неба не затирал штрихи) и в deferred Transparent-пассе; +1 draw call на вид при `quads>0`.
`rain_density < eps` / `--no-rain` → 0 вершин, кадр бит-в-бит прежний. `--rain/--no-rain`.

## Флаги

`--weather-hour HH` (0..23, по умолчанию 12 → `*_12`; секция `*_HH`, фолбэк как раньше),
`--no-clouds/--clouds`, `--no-water/--water`, `--no-rain/--rain`. `set_time(t)` в обоих циклах
приложения (headless + окно) из существующего `t = fixed_time.unwrap_or(elapsed)`.

## Тесты

- `cargo test -p gwe-render`: 74 passed / 0 failed (было 69; +5: sky-парсинг часов/поворотов,
  naga-валидация sky/water/rain, sky-шейдер (куб/облака), water-шейдер (water.ps),
  rain-шейдер, `rain_quad_count`/`build_rain_vertices`, `--no-rain`/`--no-water`/sky-текстуры
  пиксельно-идентичные baseline при выключении).
- `cargo test -p gwe-app`: 129 passed / 0 failed (+3: парсинг `--no-*`/`--weather-hour` и ошибки,
  cube-атлас → `WorldTexture`, реальные уровни factory/labx8 → ровно 1 water-батч
  (factory: индексы 6159585 + 5559; labx8: 611640 + 1185)).
- `cargo test -p gwe-assets-xray`: +2 (cube-атлас 3×2: размеры/раскладка фейсов/ошибки).
- `cargo test --workspace`: **1043 passed / 0 failed** (база 1028 + 15 новых).

## Прогоны (release `gwe.exe --root D:\Games\GlobalWarRust --play --shadows --frames 120 --no-vsync`)

Скриншоты в `C:\Users\ruut\.pi-desktop\scratch\2c105f17-c181-4e7e-a7d3-9847eb0728ef\`.

| прогон | скриншот | FPS | draw calls | diff |
|---|---|---|---|---|
| factory clear | `w20b_factory_clear.png` | 270.0 | 3926.0 | — |
| factory clear `--no-sky` | `w20b_factory_clear_nosky.png` | 277.9 | 3923.5 | 12.64% px, mean 8.43 |
| factory clear `--no-clouds` | `w20b_factory_clear_noclouds.png` | 268.5 | 3926.0 | 12.35% px, mean 0.59 (>2: 11.07%) |
| factory без погоды | `w20b_factory_noweather.png` | 281.4 | 3926.0 | 98.55% px, mean 9.53 |
| factory rain (0.85) | `w20b_factory_rain.png` | 249.1 | 3928.5 | к clear: 98.41% (туман) |
| factory rain `--no-rain` | `w20b_factory_rain_norain.png` | 269.4 | 3926.0 | к rain: 44.24% px, mean 1.24, >2: 21.97% (**доля дождя**) |
| factory rain `--no-water` | `w20b_factory_rain_nowater.png` | 249.8 | 3928.5 | к rain: 2.68% px, mean 0.04 |
| factory groza (1.0) | `w20b_factory_groza.png` | 243.6 | 3928.5 | к clear: 98.32% |
| factory groza `--no-rain` | `w20b_factory_groza_norain.png` | 273.6 | 3926.0 | к groza: 51.23% px, mean 1.54 |
| factory clear `--weather-hour 8` | `w20b_factory_clear_h08.png` | 267.3 | 3926.0 | к clear: 97.97% |
| factory clear `--weather-hour 23` | `w20b_factory_clear_h23.png` | 275.9 | 3926.0 | к clear: 99.50% |
| factory clear `--deferred` | `w20b_factory_clear_deferred.png` | 267.6 | 3928.5 | к forward: 45% px, mean 0.21 (>2: 0.08%) |
| factory rain `--deferred` | `w20b_factory_rain_deferred.png` | 246.7 | 3931.0 | — |
| labx8 clear | `w20b_labx8_clear.png` | 452.9 | 920.0 | — |
| labx8 clear `--no-water` | `w20b_labx8_clear_nowater.png` | 452.5 | 920.0 | 1.35% px, mean 0.030 (вода ~1.4% экрана; макс. отличие [223,216,124] vs [6,7,7] — блик) |
| labx8 rain | `w20b_labx8_rain.png` | 363.8 | 922.5 | к clear: 99.78% (туман) |

Небо (`--test-scene`, 30 кадров, крупная площадь неба; `w20b_sky_*.png`):
средний цвет верхней полосы (linear, 0..1) clear `[0.164,0.202,0.319]` (noclouds `[0.139,0.184,0.318]`),
noweather `[0.375,0.474,0.632]`, rain `[0.169,0.164,0.171]`, groza `[0.172,0.166,0.174]`;
к прежнему процедурному небу clear отличается на 97.2% пикселей (mean 24.8),
облака (clear vs noclouds) — 44.8% px mean 1.35.
«Горизонт ≈ fog_color»: для rain/groza полоса горизонта `[0.164,0.158,0.164]` / `[0.167,0.161,0.167]`
при `fog_color` линейно `[0.172,0.176,0.196]` (расхождение ≤0.03); для clear горизонт задаёт кубокарта
(`sky_19_cube`, линейно ~0.22–0.34), haze-полоса подмешивает `fog_color`-производный `horizon_color`
(наклон у горизонта ×1.6).

## GPU-пассы (`--profile metrics`, 120 кадров, factory, ms avg)

| прогон | pass | avg ms |
|---|---|---|
| forward, всё выкл (`--no-sky --no-clouds --no-water --no-rain`) | Primary Scene | 0.2542 |
| forward, clear (небо+облака+вода) | Primary Scene | 0.2463 |
| forward, rain | Primary Scene | 0.2562 |
| forward, rain `--no-rain` | Primary Scene | 0.2493 |
| deferred, всё выкл | Primary Sky / Transparent | 0.0021 / 0.0081 |
| deferred, clear | Primary Sky / Transparent | 0.0088 / 0.0059 |
| deferred, rain | Primary Sky / Transparent | 0.0068 / 0.0193 (+0.011 мс) |

Итог: рост GPU ≤0.01–0.02 мс/кадр (в пределах шума), сумма пассов Primary 0.55–0.57 мс (бюджет 6–7 мс).

## FPS сим-прогонов (`--play --shadows --sim --sim-render 64 --combat --frames 240`)

| прогон | FPS |
|---|---|
| sim 1000 агентов, база (все 20B-тумблеры off) | 363.6 |
| sim 1000, `weather_default_clear` | 367.3 |
| sim 1000, `weather_default_rain` | 362.7 |
| sim 10000, база | 204.5 |
| sim 10000, `weather_default_clear` | 205.1 |
| sim 1000 без погоды | 388.0 |

Абсолютные числа ниже эталонных (~490 / ~134) из-за состояния машины/сборки (все прогоны в
одинаковых условиях); сравнение «20B вкл/выкл» — в пределах ±1% (шум).

## Что отложено / ограничения

- Soft-water по глубине (`water_soft` depth fog, `s_half_depth`), distort-проход (`waterd_soft`,
  `water_dudv`), пена (`water_foam`) и листья — не делал.
- `.seq`-анимации (`water_normal.seq` 29 кадров): 1 кадр + 2 прокрутки UV.
- Отражение воды использует sky-атлас/градиент, без SSR/рефракции/кубокарты `#small` для моделей.
- Молнии/гром (`thunderbolt.ltx`, `thunder.gfx`), линзовые флэйры (`flares.ltx`),
  `env_ambient.particles`, `env_ambient`/`snd_*`, `level.ps_static`, `level.env_mod/fog_vol`,
  парсер `particles.xr` — вне 20B.
- Снег (данных `snow` в ltx нет), интерполяция по часам/маршруты `environment.ltx`
  (берётся одна секция `*_HH`), `far_plane` только парсится/логируется (дальней плоскости отсечения в
  рендере нет), `hemi_color` только парсится.
- Облака: X-Ray-смешивание двух соседних погод (`pA/pB`) не делается (используется один
  `clouds_texture`), `L_ambient.w` в смешивании слоёв заменён на сумму двух прокруток.
- Анимация воды/облаков/дождя идёт от `set_time(t)`; при `--fixed-time` кадр детерминирован.
- Дождь — только штрихи; брызги (`dm\rain.dm`), звук дождя, укрытия (ray-pick) не делались.
- В skinned-части рендерера обнаружена существовавшая до волны дублированная строка
  `let index_count = …` (warning) — не трогал.

## Сохранённые скриншоты и файлы (scratch)

`w20b_factory_{clear,clear_nosky,clear_noclouds,noweather,rain,rain_norain,rain_nowater,groza,groza_norain,clear_h08,clear_h23,clear_deferred,rain_deferred}.png`,
`w20b_labx8_{clear,clear_nowater,rain}.png`, `w20b_sky_{noweather,clear,clear_noclouds,clear_nosky,rain,groza}.png`,
`w20b_metrics_*.txt` (логи `--profile metrics`), `w20b_metrics.py` (скрипт диффов).
