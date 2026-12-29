# CVars и встроенная консоль GWE (план 40)

Настройки движка в рантайме: общий реестр **CVars** (`gwe-core/src/cvars.rs`),
консоль в окне (`gwe-app/src/console_app.rs` + виджет `gwe-ui/src/console.rs`)
и оверлей статистики/ФПС (`gwe-ui/src/stats_overlay.rs`). Все существующие
флаги CLI продолжают работать и сводятся к cvar'ам; в рантайме значения
меняются через консоль, `gwe.cvars.*` из Lua или `--cvar`.

## 1. Реестр CVars

- Один экземпляр на приложение: `SharedCVars = Arc<Mutex<CVars>>`
  (`gwe-app/src/cvars_app.rs::new_registry`), тот же handle получает
  Lua-API (`LuaApiConfig::with_cvars` → `gwe.cvars.*`) и консоль.
- Типы (`CVarKind`): `Bool` (`1/0`, `true/false`, `on/off`, `yes/no`),
  `Int { min, max }`, `Float { min, max }` (конечные, NaN/∞ отклоняются),
  `Str { max_len }` (trim), `Enum(&[...])` (без учёта регистра, хранится
  каноническое имя).
- Флаги (`CVarFlags`): `archive` — пишется в `appdata/gwe_settings.ltx`;
  `cheat` (задел для сети); `runtime` — можно менять на лету; `hidden` —
  не показывается в `cvars` без фильтра.
- Ошибки: `unknown cvar 'x'`, `bad value for r_exposure (expected float 0.05..8): '99'`,
  `cvar 'r_sky' is not a bool (expected bool)`.
- `set` возвращает `changed`; `revision()` растёт только при реальном
  изменении значения — подсистемы раз в кадр сравнивают `revision()` (один
  lock + сравнение, без аллокаций).
- Архив: `<root>/appdata/gwe_settings.ltx`, секция `[cvars]`, строки
  `name = value` (пишутся только `archive`-cvar'ы, отличающиеся от дефолта).
  Загрузка на старте; предупреждения (неизвестное имя/битое значение в файле)
  идут в лог (`cvars: ...`).
- **Приоритет: CLI (`--флаг` и `--cvar name=value`) > файл архива > дефолт.**
  Значения с CLI ставятся через `set_from_cli` (блокировка от файла).
  Пресет (`--rpreset`/`--rspec`) заполняет только не заданные на CLI
  настройки; значения пресета (`r2_sun`, `r2_sun_far`, `r2_sun_quality`,
  `r2_tonemap`) записываются в cvar'ы (`r_shadows`, `r_shadow_distance`,
  `r_shadow_pcf`, `r_tonemap`), если они не заблокированы CLI.
- Команда `save` без аргументов сохраняет все отличающиеся от дефолта
  архивные значения, в том числе заданные из CLI. При автоматическом сохранении
  на выходе у настроек, заданных из CLI, остаются прежние значения из файла.
- Числа CLI, выходящие за диапазон cvar'а, зажимаются в домен cvar'а
  (`--exposure 0..100` → `r_exposure 0.05..8`).

## 2. Связь CVar с параметрами запуска

[Полный справочник CVar](cvars.md) содержит допустимые значения и оценку
влияния на производительность. Ниже приведены значения по умолчанию и флаги
запуска для части переменных.

### Рендер (`r_*`)

| cvar | дефолт | тип | флаг CLI | применение |
|---|---|---|---|---|
| `r_deferred` | 0 | bool | `--deferred` / `--no-deferred` | рантайм: `Renderer::set_deferred` (пересборка пайплайнов) |
| `r_shadows` | 0 | bool | `--shadows` | рантайм: `Renderer::set_shadows` (вкл/выкл пассы теней) |
| `r_shadow_res` | 2048 | int 256..8192 | `--shadow-res` | рантайм (переаллокация карт теней) |
| `r_shadow_cascades` | 2 | int 1..4 | `--shadow-cascades` | рантайм |
| `r_shadow_distance` | 120 | float 1..5000 | `--shadow-distance` | рантайм |
| `r_shadow_pcf` | 1 | int 0..2 | `--shadow-pcf` | рантайм |
| `r_tonemap` | none | enum none\|reinhard\|aces\|xray | `--tonemap` | рантайм: `set_tonemap` |
| `r_exposure` | 1 | float 0.05..8 | `--exposure` | рантайм: `set_tonemap` |
| `r_hdr` | 1 | bool | `--hdr` / `--no-hdr` | только старт (пайплайны HDR) |
| `r_backend` | auto | enum auto\|vulkan\|dx12 | `--backend <api>` | только старт, для окна и `gwe --headless`. DX12 доступен на Windows |
| `r_vsync` | 1 | bool | `--no-vsync` → 0 | только старт: поверхность в `PresentMode::Fifo` (1) или без vsync (0); смена на лету требует перезапуска |
| `r_fps_cap` | 0 | int 0..1000 | `--fps-cap <N>` | рантайм, только без vsync (`r_vsync 0`/`--no-vsync`): лимит FPS оконного цикла (0 = без лимита; `FramePacer`: 1 мс разрешение таймера Windows + короткий спин остатка бюджета); при `r_vsync 1` кадр пейсит FIFO-презент и лимит не применяется, чтобы не было двойной задержки |
| `r_window_mode` | windowed | enum windowed\|borderless\|fullscreen | `--window-mode`, `--fullscreen`/`--borderless`/`--windowed` | рантайм: режим окна (winit `set_fullscreen`; exclusive по текущему размеру/видеорежиму монитора, иначе borderless) |
| `r_resolution` | 1280x720 | string `WIDTHxHEIGHT` (320..7680 × 240..4320) | `--resolution WxH` | старт: размер окна и целей рендера; рантайм: resize клиентской области (внутреннее разрешение рендера — со старта; `--width/--height` побеждают) |
| `r_pbr` | 1 | bool | `--no-pbr` | только старт (загрузка материалов) |
| `r_sky` | 1 | bool | `--sky` / `--no-sky` | рантайм (небо/погода/облака) |
| `r_rain` | 1 | bool | `--rain` / `--no-rain` | рантайм |
| `r_water` | 1 | bool | `--water` / `--no-water` | рантайм: `set_water` |
| `r_water_mode` | xray | enum xray\|high | `--water <xray\|high>`, `--water-quality` | рантайм: `set_water_mode` |
| `r_clouds` | 1 | bool | `--clouds` / `--no-clouds` | рантайм |
| `r_clouds_mode` | auto | enum auto\|off\|legacy\|cirrus\|altocumulus\|cumulus\|mixed\|stratus\|nimbus\|storm\|rts\|cinematic | `--clouds <mode>` | рантайм |
| `r_cloud_relief` | 1 | bool | `--cvar r_cloud_relief=1` | Рельеф и тени всех слоёв, во время игры |
| `r_cloud_volume` | 0 | bool | `--cvar r_cloud_volume=1` | Интегрирование по высоте при включённом рельефе и качестве `high`, во время игры |
| `r_cloud_brightness` | 1 | float 0.25..2 | `--cvar r_cloud_brightness=1.5` | Яркость облаков, во время игры |
| `r_cloud_density` | 1 | float 0..4 | `--cloud-density` | рантайм |
| `r_cloud_opacity` | 1 | float 0..1 | `--cloud-opacity` | рантайм |
| `r_cloud_shadow` | 1 | bool | `--cloud-shadow 0` → 0 | рантайм (сила тени ниже) |
| `r_cloud_shadow_strength` | 1 | float 0..1 | `--cloud-shadow F` | рантайм |
| `r_cloud_speed` | 1 | float 0..8 | `--cloud-speed` | рантайм |
| `r_cloud_scale` | 1 | float 0.05..20 | `--cloud-scale` | рантайм |
| `r_clouds_quality` | high | enum low\|high | `--clouds-quality` | рантайм |
| `r_weather` | "" | string 64 | `--weather` | рантайм: перезагрузка `weathers/<name>.ltx` (небо/туман/текстуры) |
| `r_weather_hour` | 12 | int 0..23 | `--weather-hour` | рантайм |
| `r_weather_fx` | low | enum low\|high | `--weather-fx <low\|high>` | рантайм: `apply_sky_options` → `Renderer::set_weather_fx` (погодные эффекты v2: молнии + флейры; `low` = выкл, 0 стоимости) |
| `r_lightning` | 1 | bool | `--lightning` / `--no-lightning` | рантайм (молнии и вспышка неба/тумана в `--weather-fx high`) |
| `r_flares` | 1 | bool | `--flares` / `--no-flares` | рантайм (солнечные/лунные флейры в `--weather-fx high`) |

### Погодная интеграция (волна 25, `weather_app.rs`)

Все — `archive` (пишутся в `appdata/gwe_settings.ltx`), кроме `r_weather_dynamic_state`
(рантайм-состояние машины, попадает только в сейв `Weather/Time`). Дефолты нейтральные
(визуалы off, dynamic off): кадр бит-в-бит прежний, накладных расходов нет (3 булевы проверки).

| cvar | дефолт | тип | флаг CLI | применение |
|---|---|---|---|---|
| `r_weather_visual` | 0 | bool | `--weather-visual` / `--no-weather-visual` | рантайм: мастер визуалов v2 (`WeatherVisualSettings`); 0 — `WeatherVisualSettings::default()` (нейтрально) |
| `r_weather_fog` | 0 | bool | `--weather-fog` / `--no-weather-fog` | рантайм: высотный туман (`HeightFogSettings.enabled`) |
| `r_weather_fog_density` | 0.0 | float 0..1 | `--weather-fog-density` | рантайм: плотность 1/м на базе (0 = авто из `fog_density/fog_distance` текущей погоды) |
| `r_weather_fog_falloff` | 0.12 | float 0..10 | `--weather-fog-falloff` | рантайм: спад плотности 1/м |
| `r_weather_fog_base` | 0.0 | float -1000..5000 | `--weather-fog-base` | рантайм: базовая высота тумана, м |
| `r_weather_fog_top` | 300.0 | float -1000..10000 | `--weather-fog-top` | рантайм: верхний зажим высоты, м |
| `r_weather_wet` | -1.0 | float -1..1 | `--weather-wet` | рантайм: мокрые поверхности (-1 = авто из `rain_density`, 0..1 явно) |
| `r_weather_rain_layers` | 1 | int 1..2 | `--weather-rain-layers` | рантайм: слои дождя (1 — прежний, 2 — ближний + дальняя пелена) |
| `r_weather_gust` | 0.0 | float 0..1 | `--weather-gust` | рантайм: сила порывов ветра (скорость/прозрачность/наклон дождя) |
| `r_weather_gust_period` | 4.0 | float 0.5..60 | `--weather-gust-period` | рантайм: период порывов, с |
| `r_weather_dynamic` | 0 | bool | `--weather-dynamic [seed]` / `--no-weather-dynamic` | рантайм: динамические переходы погоды (`DynamicWeather::update(dt)`: 240 с выдержка / 10 с бленд, классы clear\|pasmurno\|rain\|groza) |
| `r_weather_dynamic_seed` | 1 | int 0..2147483647 | `--weather-dynamic-seed` | рантайм: seed SplitMix64 (смена seed перезапускает расписание) |
| `r_weather_dynamic_hold` | 240 | float 1..3600 | `--weather-dynamic-hold` | рантайм: выдержка класса, с |
| `r_weather_dynamic_blend` | 10 | float 0.5..120 | `--weather-dynamic-blend` | рантайм: длительность бленда, с |
| `r_weather_dynamic_state` | "" | string 512 | — (только сейв/консоль) | состояние машины (`v1;cur=..;tgt=..;tr=..;be=..;he=..;t=..;trs=..;rng=..;slot=..;seed=..`), пишется runtime ≤1 раз/с и на переходах, сохраняется в `Weather/Time`, при загрузке восстанавливается (seed проверяется) |
| `r_fixed_time` | -1 | float -1..100000 | `--fixed-time` | рантайм: заморозка часов анимации (−1 = выкл) |
| `r_view_far` | 250 | float 10..5000 | `--view-far` | рантайм: дальняя плоскость камер (дефолт не навязывается: у `--play` свои 700 м) |
| `r_cull` | 1 | bool | `--no-cull` | Только при запуске. При 0 движок отключает пространственное отсечение мира, сохраняя маски подобранных предметов и запрещённых диапазонов в цвете и тенях |
| `r_portal_cull` | 0 | bool | `--no-portal-cull` | Для совместимости. Принимает 0 и 1, всегда возвращает 0 |
| `r_cull_budget` | 2 | int 0..1000 | `--cull-budget` | только старт |
| `r_cull_stats` | 0 | bool | `--cull-stats` | только старт (подробный отчёт) |
| `r_statics` | 1 | bool | `--no-statics` | только старт (спавн статики) |
| `r_draw_colliders` | 0 | bool | `--draw-colliders` | только старт (отладка) |
| `r_details` | 1 | bool | `--details on\|off`, `--no-details` | только старт (геометрия деталей) |
| `r_detail_radius` | 30 | float 5..60 | `--detail-radius` | рантайм (`DetailsSystem::apply_live_options`) |
| `r_detail_scale` | 1 | float 0.2..4 | `--detail-scale` | рантайм |
| `r_detail_density` | 0.6 | float 0.1..0.99 | `--detail-density` | только старт (сетка декомпрессии) |
| `r_detail_height` | 1 | float 0.01..16 | `--detail-height` | только старт |
| `r_shader_cache` | 1 | bool | `--shader-cache on\|off` | только старт (кэш шейдеров читают не только cvar'ы, но и `ShaderFileOptions`) |
| `r_shader_dir` | "" | string 260 | `--shader-dir` | только старт |
| `r_sync_shaders` | 0 | bool | `--sync-shaders` / `--no-sync-shaders` | только старт |
| `r_showfps` | 0 | int 0..3 | `--showfps <off\|compact\|detailed\|full\|0..3>` | рантайм: режим оверлея статистики (0 off, 1 compact, 2 detailed, 3 full) |
| `r_profile` | off | enum off\|metrics\|tracy\|all | `--profile` | рантайм: `gwe_profiler::set_mode` |
| `r_preset` | "" | string 64 | `--rpreset` | только старт |
| `r_rspec` | "" | string 260 | `--rspec` | только старт |

### Игра / симуляция (`g_*`), ввод, звук, сеть

| cvar | дефолт | тип | флаг CLI | применение |
|---|---|---|---|---|
| `g_sim_agents` | 200 | int 0..100000 | `--sim-agents` | только старт (размер симуляции) |
| `g_fixed_time` | 0 | bool | — | задел (симуляция идёт фикс. шагом 60 Гц) |
| `g_play` | 0 | bool | `--play` | только старт |
| `g_sim` | 0 | bool | `--sim` | только старт |
| `g_sim_render` | 64 | int 0..100000 | `--sim-render` | только старт |
| `g_sim_distance` | 100 | float 0..5000 | `--sim-distance` | только старт |
| `g_sim_combat` | 0 | bool | `--combat` | только старт |
| `g_npcs` | 6 | int 0..100000 | `--npcs` | только старт |
| `g_test_scene` | 0 | bool | `--test-scene` | только старт |
| `in_sensitivity` | 1 | float 0.05..20 | — | хранится (требует рестарта) |
| `snd_enabled` | 1 | bool | `--no-audio` | только старт (устройство звука) |
| `snd_volume` | 1 | float 0..2 | `--audio-volume` | только старт |
| `net_port` | 27015 | int 1..65535 | `--port` | только старт (`--host`: UDP-порт; архивный) |
| `net_max_clients` | 8 | int 1..64 | `--max-clients` | только старт (`--host`: слоты клиентов; архивный) |

### UI и консоль

| cvar | дефолт | тип | флаг CLI | применение |
|---|---|---|---|---|
| `ui_xray` | "" | string 64 | `--ui` | только старт |
| `ui_lua` | "" | string 64 | `--ui-lua` | только старт |
| `ui_lua_screen` | "" | string 64 | `--ui-screen` | только старт |
| `ui_lang` | rus | enum rus\|eng | `--ui-lang` | только старт |
| `ui_hud` | 0 | bool | `--ui-hud` | только старт |
| `ui_hud_inventory` | 0 | bool | `--hud-inventory` | только старт |
| `con_open` | 0 | bool | `--console` | открыть консоль при старте |
| `con_height` | 0.4 | float 0.15..0.9 | — | рантайм: высота панели (доля экрана) |
| `con_font_scale` | 1 | float 0.5..3 | — | хранится (размер шрифта панели фиксирован 14 dp) |

### Сохранения (план 44D)

| cvar | дефолт | тип | флаг CLI | применение |
|---|---|---|---|---|
| `save_autosave` | 0 | float 0..3600 | `--autosave <сек\|off>` | рантайм: интервал автосейва в слот `autosave` в секундах симуляции (тики 60 Гц; 0 = выкл; архивный); читается `RuntimeCvars` и `save_app::autosave` |

### Cutaway-окклюзия (план 39)

Читаются каждый кадр приложением (`gwe-app/src/cutaway_app.rs::options_from_cvars`), а не через `RuntimeCvars`: смена значения в консоли / по CLI применяется со следующего кадра. Все — `archive` (пишутся в `appdata/gwe_settings.ltx`; значения, заданные CLI, не сохраняются).

| cvar | дефолт | тип | флаг CLI | применение |
|---|---|---|---|---|
| `cutaway` | 0 | bool | `--cutaway` / `--no-cutaway` | вкл/выкл окклюзию; `0` — ни одного луча, рендерер получает выключенные настройки (кадр бит-в-бит как без cutaway) |
| `cutaway_mode` | dither | enum dither\|hide | `--cutaway-mode` | `dither` — экранная сетка (Bayer 4×4) с `cutaway_alpha`; `hide` — полный discard |
| `cutaway_alpha` | 0.75 | float 0..1 | `--cutaway-alpha` | доля пропускаемых пикселей в зоне выреза (`dither`) |
| `cutaway_radius` | 1.5 | float 0.05..256 | `--cutaway-radius` | радиус сферы выреза (м) |
| `cutaway_rays` | both | enum up\|camera\|both | `--cutaway-rays` | какие лучи кастовать на цель: вверх до `cutaway_max_height` / к камере Primary / оба |
| `cutaway_recast_ms` | 50 | int 0..10000 | `--cutaway-recast-ms` | период перекаста лучей (мс; 0 — каждый кадр); перекаст также при сдвиге цели > 0.25 м или смене настроек |
| `cutaway_max_height` | 60 | float 0.1..1000 | `--cutaway-max-height` | длина луча вверх от цели (м) |
| `cutaway_max_targets` | 8 | int 0..8 | `--cutaway-max-targets` | предел числа целей за перекаст |
| `cutaway_max_points` | 32 | int 0..32 | `--cutaway-max-points` | предел числа сфер выреза (точек попадания) |
| `cutaway_all_npcs` | 0 | bool | `--cutaway-all-npcs` / `--no-cutaway-all-npcs` | добавить живых NPC/агентов (ближайших к камере) в оставшиеся слоты целей |

## 3. Флаги CLI → cvar'ы

Все прежние флаги работают как раньше и записывают cvar через `set_from_cli`
(побеждают архив). Не-настройки (позиционные/действия) остаются только в CLI:
`--root`, `--level`, `--frames`, `--width`, `--height`, `--screenshot`,
`--headless`, `--free-cam`, `--camera`, `--dialog`, `--dialog-profile`,
`--bind`, `--reset-bindings`, `--dump-bindings`, `--items-selftest`,
`--weather-cycle`, `--host`, `--connect`, `--name`, `--report-shaders`,
`--metrics-out`, `--log-level`, `--shader-cache-clear`, `--exec`, `--cvar`, `--help`,
`--save`, `--load`, `--save-menu`, `--cutaway-entity` (см. ниже).

Новые флаги:

- `--cvar name=value` (повторяемый) — универсальная установка cvar'а с
  приоритетом CLI (ошибка имени/значения → код выхода 2).
- `--console` — открыть консоль при старте (`con_open=1`).
- `--exec "<cmd; cmd>"` / `--exec <file>` (повторяемый) — выполнить строки
  консоли после инициализации, до первого кадра; результаты печатаются
  (`echo`) и пишутся в лог (`gwe_console`). Работает в окне и в `--headless`.
- `--save <slot>` — записать сейв мира `appdata/saves/<slot>.gwesave` при
  штатном выходе (окно: при закрытии окна; headless: после `--frames` или
  `--exec quit`); `--load <slot>` — загрузить слот при старте после
  инициализации мира/игрока/Lua, до первого кадра/тика (ошибки проверки —
  код выхода 2 с понятным сообщением, мир не меняется). Имя слота проверяется
  сразу (`a-z A-Z 0-9 _ -`, 1..64 символа, без путей/устройств Windows);
  см. `docs/saves.md` §10.
- `--showfps <0|1|2|3|off|compact|detailed|full>` — алиас `r_showfps`.
- `--backend auto|vulkan|dx12` выбирает API до создания устройства. При одновременном указании `--cvar r_backend=...` имеет приоритет над `--backend`. В консоли выполните `r_backend dx12` и `save`, затем перезапустите игру. Чтобы вернуться к автоматическому выбору, задайте `r_backend auto`.
- `--fps-cap <0..1000>` — лимит FPS оконного цикла (0 = без лимита), алиас `r_fps_cap`; применяется на лету (сон + короткий спин остатка бюджета кадра).
- `--resolution <WxH>` — разрешение окна/рендера (алиас `r_resolution`, 320..7680 × 240..4320); `--width`/`--height` побеждают его.
- `--window-mode <windowed|borderless|fullscreen>`, `--fullscreen`, `--borderless`, `--windowed` — режим окна (алиасы `r_window_mode`).
- `--sync-shaders-force` / `--force-sync-shaders` — разработка: перезаписать устаревшие `.wgsl` в `<root>/gamedata/shaders/gwe/` каноническими файлами (по умолчанию существующие копии не перезаписываются, чтобы не терять правки мода); без cvar'а.
- `--weather-fx <low|high>`, `--lightning`/`--no-lightning`, `--flares`/`--no-flares` — погодные эффекты v2 (cvar'ы `r_weather_fx`, `r_lightning`, `r_flares`: молнии + вспышка неба/тумана, солнечные/лунные флейры; `low` — выключено).
- `--weather-visual` / `--no-weather-visual`, `--weather-fog` / `--no-weather-fog`, `--weather-fog-density <0..1>`, `--weather-fog-falloff <0..10>`, `--weather-fog-base <M>`, `--weather-fog-top <M>`, `--weather-wet <-1..1>`, `--weather-rain-layers <1|2>`, `--weather-gust <0..1>`, `--weather-gust-period <0.5..60>` — погодные визуалы v2 (cvar'ы `r_weather_visual`, `r_weather_fog*`, `r_weather_wet`, `r_weather_rain_layers`, `r_weather_gust*`; по умолчанию off = нейтрально, кадр бит-в-бит прежний; `--weather-wet -1`/`r_weather_fog_density 0` — авто из погоды: `rain_density` / `fog_density/fog_distance`).
- `--weather-dynamic [seed]` / `--no-weather-dynamic` / `--weather-dynamic off`, `--weather-dynamic-seed <0..2147483647>`, `--weather-dynamic-hold <1..3600>`, `--weather-dynamic-blend <0.5..120>` — динамическая смена погоды (cvar'ы `r_weather_dynamic`, `r_weather_dynamic_seed/_hold/_blend`; по умолчанию off); работает в окне и `--headless` (там шаг фиксирован 1/60 с на кадр, воспроизводимо по seed); `--fixed-time`/`r_fixed_time` замораживает только часы анимации рендерера, расписание погоды идёт по времени симуляции (детерминированные скриншоты: `--headless --fixed-time 0 --weather-dynamic N --frames K`).
- `--host`, `--connect <ip:port>` — сетевая сессия хост/клиент (волна 21C, `gwe-app/src/net_app.rs`, `docs/net.md`): `--host` слушает UDP-порт, `--connect` подключается к хосту; взаимоисключающие (exit 2). Работают в окне, в `--headless` и с `--test-scene`. Остальные сетевые флаги: `--port N` (алиас `net_port`), `--max-clients N` (алиас `net_max_clients`), `--name <string>` (имя игрока/хоста, 1..32 печатных символа, только CLI).
- `--cutaway`, `--no-cutaway`, `--cutaway-mode`, `--cutaway-alpha`, `--cutaway-radius`, `--cutaway-rays`, `--cutaway-recast-ms`, `--cutaway-max-height`, `--cutaway-max-targets`, `--cutaway-max-points`, `--cutaway-all-npcs` / `--no-cutaway-all-npcs` — cutaway-окклюзия (cvar'ы `cutaway*`, см. §2 «Cutaway-окклюзия»); значения валидируются при разборе (диапазоны те же, что у cvar'ов). Голый `--cutaway` = `1`; `--cutaway 0|1|on|off` тоже принимается.
- `--cutaway-entity <list>` (повторяемый, через запятую; только CLI, cvar'а нет) — цели cutaway: `player`, `npc:<i>` (индекс декоративного NPC в `NpcSystem::actor_positions()`), `agent:<i>` (индекс агента симуляции `WorldSim`, `sim:<i>` — алиас) или голый `<i>`: агент симуляции при `--sim`, иначе декоративный NPC. Порядок сохраняется, дубликаты отбрасываются, не более `cutaway_max_targets`.

Маппинг значения-флага: `--shadow-res`, `--shadow-cascades`,
`--shadow-distance`, `--shadow-pcf`, `--tonemap`, `--exposure`, `--weather`,
`--weather-hour`, `--weather-fx <low|high>`, `--clouds <mode>` (→ `r_clouds_mode`, включает `r_clouds=1`
кроме `off`), `--cloud-density`, `--cloud-opacity`, `--cloud-shadow`
(→ `r_cloud_shadow` + `r_cloud_shadow_strength`), `--cloud-speed`,
`--cloud-scale`, `--clouds-quality`, `--water <mode>` / `--water-quality`
(→ `r_water_mode` + `r_water=1`), `--details on|off`, `--detail-radius`,
`--detail-density`, `--detail-scale`, `--detail-height`, `--view-far`,
`--fixed-time`, `--cull-budget`, `--rpreset`, `--rspec`, `--shader-dir`,
`--shader-cache`, `--profile`, `--sim-agents`, `--sim-render`,
`--sim-distance`, `--npcs`, `--audio-volume`, `--ui`, `--ui-lang`, `--ui-lua`,
`--ui-screen`, `--showfps`, `--fps-cap <N>` (алиас `r_fps_cap`, лимит FPS оконного цикла),
`--autosave <секунды|off>` (cvar `save_autosave`: интервал автосейва в слот
`autosave`, 0/off = выкл; 0..3600),
`--port <N>` (алиас `net_port`), `--max-clients <N>` (алиас `net_max_clients`).

`--cutaway-mode <dither|hide>`, `--cutaway-alpha <0..1>`, `--cutaway-radius <0.05..256>`,
`--cutaway-rays <up|camera|both>`, `--cutaway-recast-ms <0..10000>`,
`--cutaway-max-height <0.1..1000>`, `--cutaway-max-targets <0..8>`,
`--cutaway-max-points <0..32>`.
Маппинг переключателя: `--no-vsync`, `--shadows`, `--hdr`/`--no-hdr`,
`--deferred`/`--no-deferred`, `--no-pbr`, `--sky`/`--no-sky`,
`--clouds`/`--no-clouds`, `--water`/`--no-water`, `--rain`/`--no-rain`,
`--lightning`/`--no-lightning`, `--flares`/`--no-flares`,
`--no-details`, `--no-cull`, `--no-portal-cull`, `--cull-stats`,
`--no-statics`, `--draw-colliders`, `--sync-shaders`/`--no-sync-shaders`,
`--play`, `--sim`, `--combat`, `--test-scene`, `--no-audio`, `--ui-hud`,
`--hud-inventory`, `--console`, `--cutaway` / `--no-cutaway`,
`--cutaway-all-npcs` / `--no-cutaway-all-npcs`.

Портальное отсечение удалено. Старые профили, `--no-portal-cull`,
`--cvar r_portal_cull=1` и команды консоли продолжают приниматься. Движок
один раз за запуск предупреждает об устаревшей настройке. Значение не влияет
на `r_cull` и не записывается при следующем сохранении настроек.

## 4. Применение в рантайме

`gwe-app/src/cvars_runtime.rs::RuntimeCvars::apply` вызывается каждый кадр:
один `lock` + сравнение `revision()` (при отсутствии изменений — ничего).
При росте ревизии изменённые имена классифицируются и применяются через
существующие сеттеры:

- рендер: `set_tonemap` (`r_exposure`, `r_tonemap`), `set_shadows`
  (`r_shadow*`), `set_deferred`, `set_water`, `set_water_mode`,
  `apply_sky_options` (`r_sky`, `r_rain`, `r_weather`, `r_weather_hour`,
  `r_cloud*`, `r_clouds_quality`, `r_weather_fx`, `r_lightning`, `r_flares`) — перезагрузка
  файла погоды, текстур неба/облаков/воды/дождя, настроек облаков и погодных эффектов v2
  (`--weather-fx`: молнии/флейры; `--weather-cycle` — флаг без cvar'а, только старт);
- погодная интеграция (`weather_app.rs`, план 38 §2): `r_weather_visual` + `r_weather_fog*`/
  `r_weather_wet`/`r_weather_rain_layers`/`r_weather_gust*` (`ChangeKind::WeatherVisual`) и
  `r_weather_dynamic`/`_seed`/`_hold`/`_blend` (`ChangeKind::WeatherDynamic`) обновляют
  снапшот `RuntimeCvars::weather_opts` (`rev`), сам runtime в кадре применяет
  `Renderer::set_weather_visual` (только при изменении) и dynamic-переходы через
  `DynamicWeather::update(dt)` + `set_sky/set_rain/set_environment/set_water_intensity/
  set_weather_fx/set_clouds/set_sky_textures`; `r_weather_dynamic_state` пишется runtime
  ≤1 раза в секунду симуляции (не архивный, только для сейвов); `apply_sky_options`
  смена погоды/облаков/погодных FX поднимает `RuntimeCvars::weather_generation`;
- детали: радиус/масштаб (`DetailsSystem::apply_live_options`);
- профилировщик: `gwe_profiler::set_mode`;
- состояние приложения: `r_fixed_time` (часы анимации), `r_view_far`
  (дальняя плоскость всех видов);
- темп кадра: `r_fps_cap` читается каждый кадр оконного цикла (0 = без лимита) — при `r_vsync 0`/`--no-vsync` лимит применяется на лету (`FramePacer`: сон + короткий спин до дедлайна, 1 мс разрешение таймера Windows, `gwe-app/src/frame_pace.rs`); при `r_vsync 1` поверхность в `PresentMode::Fifo` (кадр ограничен герцовкой монитора) и pacer не вызывается — иначе 60 Гц + cap 60 дало бы ~30 FPS; смена `r_vsync` на лету по-прежнему требует перезапуска;
- окно: `r_window_mode` и `r_resolution` читаются каждый кадр (`set_window_mode` / `set_inner_size` платформенного `Window`; winit `set_fullscreen` + `request_inner_size`); при возврате в `windowed` клиентский размер восстанавливается из `r_resolution`;
- консоль/оверлей читают `con_height` и `r_showfps` сами.
- сохранения: `save_autosave` (секунды, 0 = выкл) читается `RuntimeCvars`
  (`autosave_secs`) и планировщиком `save_app::autosave`: автосейв в слот
  `autosave` по тикам симуляции (60 Гц), пропуск при открытой панели
  сохранений/консоли и без загруженного уровня; при 0 — одна проверка float
  за кадр, без записи.
- cutaway-окклюзия: `cutaway*` читаются каждый кадр `CutawayApp` (`gwe-app/src/cutaway_app.rs`, см. §2 «Cutaway-окклюзия»); по таймеру `cutaway_recast_ms`, сдвигу цели > 0.25 м или смене настроек — лучи `PhysicsWorld::cast_ray_world` и загрузка сфер в `Renderer::set_cutaway_settings` / `set_cutaway_points`.

Настройки, которые нельзя менять на лету, сохраняют новое значение и один раз
пишут предупреждение `"<cvar> requires restart (stored value <v>)"`:
`r_backend`, `r_vsync`, `r_hdr`, `r_pbr`, `r_statics`, `r_cull`, `r_cull_stats`,
`r_cull_budget`, `r_draw_colliders`, `r_shader_cache`, `r_shader_dir`,
`r_sync_shaders`, `r_preset`, `r_rspec`, `r_details`, `r_detail_density`,
`r_detail_height`, `in_sensitivity`, `snd_enabled`, `snd_volume`, `g_play`,
`g_sim`, `g_sim_agents`, `g_sim_render`, `g_sim_distance`, `g_sim_combat`,
`g_npcs`, `g_test_scene`, `ui_*`.

## 5. Консоль в окне

- Клавиши: `` ` ``/`~` (Backquote, не зависит от раскладки) или `F10` —
  открыть/закрыть; `Escape` — закрыть; `F3` (при закрытой консоли) — цикл
  оверлея статистики; `Tab` — автодополнение (команды и имена cvar'ов),
  `Up`/`Down` — история, `PgUp`/`PgDn` и колесо мыши — прокрутка лога,
  `Enter` — выполнить, `Ctrl+C`/`Ctrl+V` — копирование/вставка буфера консоли
  (системный буфер обмена не используется).
- Открытая консоль потребляет **все** события ввода (клавиши, `Text`,
  колесо, клики) — они не доходят до игры, Lua-UI и HUD. Закрытая консоль
  не делает ничего (0 узлов UI, кадр бит-в-бит как без консоли).
- UI: нижняя панель (40 % высоты, `con_height`), лог последних 512 строк
  (`--exec`/результаты/ошибки — цвет по типу), строка ввода с курсором,
  подсказка. Панель строится в общем UI-пассе (`gwe-ui`, тот же
  `TextShaper`/атлас глифов, что HUD/диалог/`--ui-lua`), через
  `overlays_ui::OverlayPanels`; при `--console` / `--showfps` без
  `--ui-lua`/`--dialog` создаётся overlay-only Lua-пас, при нажатии
  `` ` ``/`F3` без UI-паса он создаётся лениво.
- История: `<root>/appdata/gwe_console_history.txt` (последние 100 строк).
- `save` без аргумента пишет `<root>/appdata/gwe_settings.ltx` (архив
  отличающихся от дефолта `archive`-cvar'ов); `save <slot>` — сейв мира в
  `appdata/saves/<slot>.gwesave`; `saves` — список слотов (размер, уровень,
  тик, игровое время, часы, дата, версия движка, превью `Preview`: HP/патроны/
  деньги/инвентарь/позиция игрока/агенты/погода; битые файлы — с ошибкой
  разбора); `saves delete <slot>` — удалить файл слота своего каталога (чужой или
  неопознанный/битый файл не удаляется — `UnknownKind`, план 70 S1); `load <slot>` —
  проверка и загрузка слота в живой мир (ошибка не меняет текущее состояние);
  `savemenu [on|off|toggle|status]` — панель сохранений (44D); см.
  `docs/saves.md` §10–11.
- История: `<root>/appdata/gwe_console_history.txt` (последние 100 строк);
  чистый выход дописывает cvar'ы, изменённые в рантайме (не CLI).

Команды: `help [cmd|cvar]`, `cvars [фильтр]`, `get <cvar>`,
`set <cvar> <значение>` (и просто `<cvar> <значение>`), `toggle <cvar>`,
`reset <cvar>|all`, `save [slot]`, `saves [delete <slot>]`, `load <slot>`,
`savemenu [on|off|toggle|status]`,
`exec <file>` (относительно `--root`), `echo <текст>`, `clear`,
`quit`/`exit`, `lua <код>`.
Несколько команд в строке — через `;`, комментарий — `//`.

Команды подсистем (`ConsoleHost` — `gwe-app/src/console_host.rs`):

- `stats` — сводка последнего кадра (FPS, кадр, CPU/encode/submit, GPU,
  пассы GPU, draw calls, sim, сцена, процесс, VRAM); `stats <mode>` —
  режим оверлея (`r_showfps`).
- `profile [off|metrics|tracy|all]` — показать/сменить режим профилировщика.
- `cam x y z yaw pitch` — поза-оверрайд камеры всех видов (как `--camera`);
  `cam` — показать, `cam off|reset` — сбросить.
- `weather <name>` — сменить файл погоды (`r_weather`); `weather off` —
  дефолтное небо; `weather` — показать.
- `weather dynamic [on|off|status|seed N|hold S|blend S]` — динамическая смена погоды (план 38 §2, cvar'ы `r_weather_dynamic*`, по умолчанию off): выдержка 240 с / бленд 10 с между классами `clear|pasmurno|rain|groza`; seed 0..2147483647 (SplitMix64), hold 1..3600 с, blend 0.5..120 с; состояние машины хранится в `r_weather_dynamic_state` и сейве `Weather/Time` (старые слоты грузятся). `weather visual [on|off|status|fog on|off|density F|falloff F|base M|top M|wet F|layers N|gust F|gust-period S]` — настройки визуалов v2 (`r_weather_*`: высотный туман, мокрые поверхности, 2-й слой дождя, порывы; мастер `r_weather_visual`, по умолчанию off = нейтрально/бит-в-бит).
- `time <hour>` — час секции погоды (`r_weather_hour`);
  `time fixed <sec|off>` — заморозка часов (`r_fixed_time`).
- `clouds` — показать настройки; `clouds on|off|mode <m>|density F|opacity F|shadow F|speed F|scale F|quality low|high`.
- `water [on|off|xray|high]`.
- `net` — статус сетевой сессии (`--host`/`--connect`, волна 21C): роль/фаза, пиры joined/max,
  RTT мс, пакеты/с tx/rx, drops, байты, уровень; без сессии — `net: no session ...`.
- `save <slot>`, `saves`, `load <slot>`, `savemenu` — сейвы мира (планы 44A и
  44D, `docs/saves.md` §10–11): запись/чтение `appdata/saves/<slot>.gwesave`;
  `load` после проверки контейнера/метаданных/секций применяет мир, игрока,
  инвентарь/актёра, экипировку/торговлю/диалоги, предметы, HUD, погоду/время
  и вызывает Lua-хуки `on_load`; скрытые визуалы подобранных предметов
  обновляются в куллере. `save` без аргумента (builtin) по-прежнему пишет
  архив cvar'ов. `saves` показывает превью-метаданные `Preview` (HP/патроны/
  деньги/инвентарь/позиция игрока/агенты/погода), `saves delete <slot>` удаляет
  файл слота своего каталога (чужой/неопознанный/битый — отказ `UnknownKind`,
  план 70 S1); `savemenu [on|off|toggle|status]` открывает панель сохранений
  в UI-пассе (слоты, превью, кнопки Save/Load/Delete с подтверждением).
  В окне `--play` быстрые F5 (сохранить) / F9 (загрузить) пишут/читают слот
  `quick` (действия `quick_save`/`quick_load`, переназначаются `--bind`);
  в headless они недоступны — используйте `--exec` / консоль.
- `cutaway` — показать состояние (`cutaway: on=.. mode=.. rays=.. alpha=.. radius=.. recast_ms=.. max_height=.. targets=.. points=.. all_npcs=..`);
  `cutaway on|off`, `cutaway mode dither|hide`, `cutaway alpha F`, `cutaway radius F`,
  `cutaway rays up|camera|both`, `cutaway recast|recast-ms N`, `cutaway max-height F`,
  `cutaway max-targets N`, `cutaway max-points N`, `cutaway all-npcs on|off` — меняют соответствующие cvar'ы (`cutaway*`, план 39).
- `registry_list [prefix]` — обзор доменных реестров набора API-2a/API-2b из
  `RegistryHub` (план 45): первая строка — сводка
  `registries: N set(s), M registry(ies), K record(s), I issue(s)`, далее по
  строке на подреестр `  <set>/<имя>: N record(s) [владельцы]`
  (`gwe-ui.registries/ui_widgets: 12 record(s) [builtin:gwe-ui x12]`);
  `prefix` (необязателен, регистронезависим) фильтрует по имени набора
  (`gwe-ui.registries`), по имени подреестра (`ui_widgets`) или по
  `set/имя`; без совпадений — `no registries matching '<prefix>'`.
- `registry_owner <registry> [key]` — владелец записи: `registry` — имя
  подреестра (`ui_widgets`, `alife.job_types`), имя набора
  (`gwe-ui.registries`) или `set/имя`; с `key` — владелец одной записи
  (`gwe-ui.registries/ui_screens[console]: owner builtin:gwe-ui`), без
  `key` — число записей и владельцы всего реестра
  (`gwe-input.actions/input_contexts: 2 record(s) [builtin:gwe-input x2]`).
  Ошибки: `unknown registry '<имя>'` (с подсказкой `registry_list`),
  `key '<key>' not found in <registry>`, `usage: registry_owner <registry> [key]`.
  Обе команды — внешние (`ConsoleHost::execute_external`), видны в `help` и
  в автодополнении по `Tab`; без созданного хаба (тестовый хост) отвечают
  `the registry hub is not available in this session`.
- `lua <код>` — выполнить в Lua-VM UI-паса (нужен загруженный VM:
  `--ui-lua`, `--console`, `--showfps` или лениво созданный по `` ` ``/`F3`);
  возвращается значение выражения (`1+1` → `2`). Вывод `print(...)` не
  перехватывается (у VM нет print-приёмника) — для лога используйте
  `gwe.log(...)` (пишет в лог движка, target `gwe_lua`).
- Каждая строка вывода консоли пишется в лог движка (target `gwe_console`);
  при `--exec` дополнительно печатается в stdout.

## 6. Оверлей статистики (ФПС)

- Режим: `r_showfps` `0 off | 1 compact | 2 detailed | 3 full` (флаг
  `--showfps`, команда `stats <mode>`, клавиша `F3` при закрытой консоли:
  Off → Compact → Detailed → Full → Off). `Off` — ноль узлов и нулевая работа
  (кадр бит-в-бит как без оверлея, проверено: `--showfps off` == без флага,
  0 отличающихся пикселей).
- Виджет `gwe-ui::build_stats_overlay` (верхний левый угол, полупрозрачная
  панель), тексты переформатируются не чаще 4 Гц (`STATS_TEXT_REFRESH_SECS`).
- Compact: `FPS | frame ms (p99, max) | GPU ms (%) | draws`.
- Detailed (доп. строки): `CPU` (encode/submit/other), `proc RAM` (rss/priv/peak),
  `proc CPU % / N thr`, `VRAM` (alloc/blocks/budget, tex/geom), `sim`
  (tick ms, Hz, agents, sim/real), `scene` (vis X/Y, batches, draws, tris,
  details, views), `hitches` 16.7/33 мс.
- Full: Detailed + таблица GPU-пассов (по последнему снятому кадру с
  метками времени GPU, `Renderer::last_gpu_passes`) + спарклайн frame ms.
- Откуда числа (`gwe-app/src/stats_app.rs`, `os_stats.rs`):
  - кадр: `FrameReport` (`frame_index`, `cpu_ms`, `encode_cpu_ms`,
    `submit_ms`, `gpu_frame_ms`, `draw_calls`, `ui_draw_calls`, `views`);
    `frame_ms` — реальный wall-интервал между кадрами;
  - GPU-пассы: `Renderer::last_gpu_passes` (только при `--profile metrics|all`
    и поддержке timestamp'ов адаптером; иначе строка `gpu passes n/a`);
  - GPU-память: `Device::allocator_report` (wgpu 31 `generate_allocator_report`)
    — `allocated_bytes` / число аллокаций / блоков; бюджет **недоступен** в
    wgpu 31 (`budget_bytes: None`, строка `VRAM <used> MB`);
  - текстуры/геометрия: `Renderer::tracked_memory_mb` (текстуры мира + вода
    `high`; VB/IB мира и скинов по их счётчикам и страйдам);
  - ОС: Windows — `GetProcessMemoryInfo` (working set / page file / peak),
    `GetProcessTimes`, число потоков из `PROCESSENTRY32W.cntThreads`.
    На Windows поток `gwe-os-stats` запрашивает снимок процессов при активном
    окне с Detailed/Full или открытой консолью. Пока результата нет,
    `stats` показывает `threads unavailable`. В строке `memory/os` у числа
    потоков есть своя отметка времени и возраст в секундах. Счётчик включает
    сам сборщик. На Linux источниками служат `/proc/self/status`,
    `/proc/self/stat`. `process_cpu_pct` — процент **одного ядра** (delta
    CPU-времени процесса / wall; на многопоточном процессе может быть >100 %,
    наблюдалось 280–600 %). Опрос ОС не чаще 4 раз в секунду;
  - sim: `SimRuntime` — `last_tick_ms`, тики/с и `sim/real` = сим-секунды /
    реальные секунды за окно 1 с (`sim/real 1.00` при `--sim --sim-agents 200`);
  - сцена: `CullContext::last_frame_stats` / `total_visuals`, `DetailsSystem::frame_instances`,
    `SimNpcView::rendered_last` / `NpcSystem::count`.
- В конце окна при включённом оверлее сводка `stats` печатается в лог/вывод
  (удобно для замеров без OCR скриншота).

## 7. Headless (`gwe-headless`)

- `--cvar name=value` (повторяемый) — тот же реестр `gwe_core::CVars` с
  `register_engine_cvars`, применение через `set_from_cli`; при старте
  печатается строка `cvars: N registered | M changed: ...`.
- `--exec "<cmd; cmd>"` / `--exec <file>` — минимальный исполнитель:
  `set/get/toggle/cvars/reset/echo/quit` + `<cvar> <value>`, `;`-разделитель,
  `"..."`, `//`-комментарий. `lua`/`profile`/`stats` и подсистемные команды
  окна в headless недоступны. Плюс `registry_list [prefix]` и
  `registry_owner <registry> [key]` — тот же вывод, что у окна: при старте
  стенд собирает `RegistryCatalog::headless()` (11 наборов реестров
  API-2a/API-2b, встроенные записи) и валидирует их (ошибки — `log::warn!`,
  не паника); сводка `registries: N set(s), ...` пишется в лог (`log::info!`,
  по умолчанию уровень `warn`).
- `--dedicated` (волна 23A, `docs/net.md` §12) — выделенный сетевой сервер без рендера/GPU:
  `WorldSim` (+ALife/Lua) и та же сессия хоста/клиента `gwe-net-session`, что у `gwe --host`,
  на 60 Гц; флаги `--level`, `--root`, `--port`, `--max-clients`, `--name`, `--config`
  (`<root>/appdata/mp_server.ltx`, секция `[server]`), `--frames N` (0 = до Ctrl+C/SIGINT),
  `--save`/`--load` (снапшот `WorldSim`, `docs/saves.md` §9), `--net-demo-item`, `--sim-agents`
  (алиас `--agents`). Dedicated-only флаги без `--dedicated` отклоняются.

## 8. Ограничения

- Часть настроек стартовая (см. таблицу колонку «применение»): их смена в
  рантайме сохраняется и пишет `requires restart`.
- `r_vsync` не переконфигурирует surface на лету; `con_font_scale` меняет
  масштаб текста панели на лету (0.5..3), `con_height` — высоту панели.
- `r_fps_cap` действует только при `r_vsync 0`/`--no-vsync`; при включённом vsync частота кадров равна герцовке монитора (лимит ниже герцовки не поддерживается);
- `--weather-cycle` обновляет небо/дождь/туман и погодные ключи FX (молнии, флейры, far_plane); в волне 25 runtime (`weather_app.rs::frame_cycle`) на границе часа дополнительно перезагружает кубокарту неба/облака (кэш DDS, GPU-загрузка только при смене имени текстуры) и профиль облаков (троттлинг по часу; переходы `dynamic`-режима — §6.6 `render.md`). Не реализованы: `env_ambient.particles`/клочья `fog_stormy`, брызги/капли на земле, высотный туман в воде/`rain.wgsl`, снег, Lua API `gwe.weather.*`.
- `r_resolution` на лету меняет размер клиентской области окна; внутренние
  цели рендера (`Renderer` width/height) задаются при старте (`r_resolution`
  из архива / `--resolution` / `--width`+`--height`) и на лету не
  пересоздаются — картинка масштабируется на swapchain. Для нового
  внутреннего разрешения нужен перезапуск.
- `r_detail_density`/`r_detail_height` требуют перезагрузки сетки деталей;
  `r_details` вкл/выкл — только старт.
- GPU-бюджет памяти (`VRAM ... / budget`) недоступен в wgpu 31.
- Вывод Lua `print` не перехватывается; `gwe.log` — в лог движка.
- Системный буфер обмена консоли не подключён (внутренний буфер).
- Cutaway-окклюзия: `discard` фрагментов в `world.wgsl` и `world_gbuffer.wgsl` (тени и depth-пасс не затрагиваются); выбор целей — только `--cutaway-entity` / `cutaway_all_npcs` (прицельного выбора и Lua-привязок `gwe.cutaway` пока нет); при `--sim` и отсутствии у игрока собственного мира лучи идут по общему миру симуляции, без мира целей нет (сфер нет).
- Сетевая синхронизация cvar'ов не реализована (консоль локальная).
- Сетевая сессия (`--host`/`--connect`, `docs/net.md`) в 21C — только handshake, join/leave,
  ping/pong и статус `net`; мир не репликуется (волна 22). `net_port`/`net_max_clients`
  читаются при старте сессии (рантайм-смена требует перезапуска).
