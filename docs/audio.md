# Звук GWE

Три слоя: **контракт** (`gwe-audio`), **адаптер** (`gwe-audio-cpal`: cpal + symphonia),
**звуковой слой игры** (`gwe-sound`: банк + дирижёр) и **склейка в приложении**
(`crates/gwe-app/src/audio_app.rs`).

| Слой | Файлы | Роль |
|---|---|---|
| Контракт | `crates/gwe-audio/src/{types,engine,mixer,bank,stats,null,lib}.rs` | команды/события, `AudioEngine`, чистый микшер, `VoiceBank`, счётчики колбэка, null-бэкенд |
| Адаптер | `crates/gwe-audio-cpal/src/{engine,decode,lib}.rs` | вывод через `cpal` 0.18.2, декод OGG/Vorbis и WAV через `symphonia` 0.6.1 |
| Звук игры | `crates/gwe-sound/src/{bank,director}.rs` | `SoundBank` (имя → PCM) и `SoundDirector` (шаги, выстрелы, эмбиент, UI) |
| Приложение | `crates/gwe-app/src/audio_app.rs`, `main.rs` | `AudioApp`: выбор файлов, слушатель от камеры игрока, отчёт |

## 1. Контракт: `gwe-audio`

**Типы** (`types.rs`): `SoundId(u64)` (логический звук),
`VoiceId(u64)` + `VoiceIdGen` (lock-free генератор, первый id = 1),
`DecodedAudio { sample_rate, channels, samples: Vec<f32> }` — interleaved f32 в
`[-1, 1]` (+ `frames()`, `duration_secs()`, `peak()`, `is_empty()`),
`Attenuation { min_distance, max_distance, rolloff }` (по умолчанию 1.0 / 100.0 / 1.0),
`ListenerPose { position, forward }` (правый вектор выводится как `cross(+Y, forward)`,
оси X-Ray: `+X` вправо, `+Y` вверх, `+Z` вперёд), `VoiceDesc { voice, sound, volume,
pan, looping, position, spatial, attenuation, priority }` (билдер:
`with_volume/with_pan/with_looping/with_spatial/with_priority`),
`Capabilities { max_voices, spatial, resampling }`,
`DeviceInfo { name, sample_rate, channels, backend }`, `BackendKind::Cpal | Null`.

**Команды и события.** Игровые потоки только кладут POD в неограниченную MPSC-очередь;
аудио-колбэк дренирует её через `try_recv` и никогда не блокируется (`types.rs:206-211`):

- `AudioCommand`: `RegisterSound { sound, audio: Arc<DecodedAudio> }`,
  `UnregisterSound`, `PlayVoice(VoiceDesc)`, `StopVoice(VoiceId)`, `StopAll`,
  `SetListener(ListenerPose)`, `SetMasterVolume(f32)`;
- `AudioEvent`: `VoiceFinished { voice }` (конец не-лупящегося звука, явный стоп или
  вытеснение), `VoiceRejected { voice }` (неизвестный звук, пустой буфер, плохие
  параметры или все слоты заняты более приоритетными).

**`AudioEngine`** (`engine.rs`) — трейт с методами `&self`: `device_info`,
`capabilities`, `submit_sound` (буфер разделяется, не копируется), `unregister_sound`,
`send_command`, `poll_event`, `stats`, `shutdown` (идемпотентен) и обёртки
`play_voice`, `stop_voice`, `stop_all`, `set_listener`, `set_master_volume`.
Команды применяются в порядке очереди, поэтому `submit_sound` перед `play_voice`
всегда наблюдаются в этом порядке.

**Микшер** (`mixer.rs`) — чистая логика без устройства и декодера:
`MixerConfig { sample_rate: 48 000, channels: 2, max_voices: 32, master_volume: 1.0 }`;
голоса, приоритеты и вытеснение (при равенстве приоритетов вытесняется самый старый),
пространственные голоса (дистанционное затухание `(1 − t)^rolloff`, направленность —
через постоянную мощность pan-закона `pan_gains`), линейный ресемплинг под частоту
выхода, мягкий лимитер (ниже `SOFT_KNEE = 0.8` прозрачен, выше — `tanh`-насыщение к
`±1.0`); при `channels > 2` каналы выше двух молчат.

**Счётчики колбэка** (`stats.rs`): `CallbackStats` на расслабленных атомиках
(`callbacks`, `frames`, `total_ns`, `max_ns`, `overruns`), `record(frames, elapsed,
buffer_duration)` считает overrun'ом колбэк дольше реального бюджета буфера;
`CallbackStatsSnapshot` даёт `avg_ns/avg_us/max_us`.

**Null-бэкенд** (`null.rs`): `NullAudioEngine` рендерит тот же микшер на своём потоке,
привязанном к стенным часам, и выбрасывает результат (`NullConfig { sample_rate 48 000,
channels 2, max_voices 32, master_volume 1.0, tick_interval }`). Используется как
фолбэк при отсутствии устройства и как тестовый двойник. `VoiceBank` (`bank.rs`)
хранит зарегистрированные буферы и состояние микшера; он живёт **только** на
аудио-потоке.

## 2. Адаптер `cpal` + `symphonia` (`gwe-audio-cpal`)

Зависимости (`crates/gwe-audio-cpal/Cargo.toml`): `cpal = "0.18.2"`,
`symphonia = "0.6.1"` с фичами `ogg`, `vorbis`, `wav`, `pcm`, `opt-simd`.

- `CpalAudio::start(AudioConfig { max_voices: 32, master_volume: 1.0, force_null: false,
  device_name: None })` открывает устройство вывода по умолчанию и его конфигурацию
  потока по умолчанию; `device_name` — подстрока имени устройства для выбора
  конкретного входа; `force_null` — сразу null-бэкенд. Если устройство/поток
  недоступны, движок **не падает**: пишет warn и поднимает null-бэкенд (реальное
  время, без звука). `is_fallback()` сообщает, что работает null.
- Вся работа со микшером — на аудио-потоке (`cpal`-колбэк или поток null-движка);
  он единолично владеет `VoiceBank`, игровые потоки только шлют команды.
- Декодирование (`decode.rs`): `decode_file(path)` / `decode_bytes(label, ext, bytes)`
  через symphonia — контейнер определяется по содержимому (расширение как подсказка),
  поддерживаются OGG/Vorbis (формат всех `.ogg` GlobalWar) и WAV с PCM/ADPCM.
  Декод рассчитан на рабочие потоки и **никогда** не выполняется в аудио-колбэке;
  профиль-зона `audio/decode`. Ошибки — `AudioError::Decode/UnsupportedFormat/Io`.
- Демо/бенч: `crates/gwe-audio-cpal/src/bin/audio_demo.rs`.

## 3. Звуковой слой игры (`gwe-sound`)

**`SoundBank`** (`bank.rs`): логическое имя → путь относительно корня игры.

- `register(name, "gamedata/sounds/...")`, `register_decoded(name, Arc<DecodedAudio>)`;
- `load(root)`: декодирует каждый файл один раз (кэш путей — общий буфер для разных
  имён), лимиты `BankConfig { max_file_bytes: 4 МиБ, max_total_pcm_bytes: 64 МиБ,
  decode: gwe_audio_cpal::decode_file }`; ни один сбой не роняет загрузку — битые/слишком
  большие/сверх бюджета звуки попадают в `errors()` и `SoundBankStats::failed`;
- `SoundBankStats { sounds, bytes, file_bytes, failed, load_ms }`,
  `submit_to(engine)` регистрирует все звуки в движке.

**`SoundDirector`** (`director.rs`) — превращает игровые события в голоса:

- **Слушатель** — от камеры игрока: `PlayerState::listener_pose()` даёт позицию
  `position + eye_height` и направление из `(yaw, pitch)` (`yaw = 0` смотрит в `−Z`);
  `set_listener` отправляется только при изменении позы.
- **Шаги** (`update_footsteps`): нет звука, если `!grounded` или горизонтальная
  скорость < `step_min_speed` (0.5 м/с); интервал `step_walk_interval = 0.5` с до
  `step_run_speed = 4.5` м/с и `step_run_interval = 0.32` с выше; варианты
  `footstep_a`/`footstep_b` чередуются; громкость `step_volume * (0.85 + 0.15 * faster)`
  (`step_volume = 0.6`).
- **Выстрелы NPC**: только позиционные — из событий симуляции `ShotEvent::ShotFired`
  (позиция стрелка `origin`), срезом `&[PositionalShot { position, volume }]` в
  `SoundDirector::update`. В пределах `max_shot_distance = 80.0` м играются ближайшие
  к слушателю, не больше `max_shots_per_update = 2` за обновление; выстрелы дальше
  дистанции, сверх бюджета и отклонённые бюджетом голосов считаются в `shots_dropped`.
  `play_shot(position, vol)` — всегда пространственный
  (`Attenuation { min_distance: 4.0, max_distance: 80.0, rolloff: 1.5 }`), громкость
  `shot_volume = 0.35` × `volume`; не-пространственного варианта нет — выстрел без
  позиции стрелка не звучит. Счётчик `SimSnapshot { shots }` (`WorldSim::counters.shots`)
  служит только для синхронизации (сброс при новой симуляции) и сам голосов не
  запускает.
- **Эмбиент**: `play_ambient(name)` — один лупящийся голос (`ambient_volume = 0.25`),
  заменяющий предыдущий.
- **UI-онишоты**: `ui_volume = 0.8`.
- **Приоритеты** (`PRIORITY_*`): `AMBIENT = 1` (вытесняется первым), `SHOT = 6`,
  `STEP = 8`, `UI = 9`. Когда бюджет голосов дирижёра (`DirectorConfig::max_voices = 32`)
  полон, вытесняется голос с наименьшим приоритетом (при равенстве — самый старый);
  новый голос с приоритетом **не выше** жертвы отклоняется (`rejected`).
- **События**: `poll_events()` дренирует `VoiceFinished`/`VoiceRejected` и освобождает
  слоты; `stats()` — `SoundStats { voices_active, voices_started, footsteps, shots,
  shots_dropped, ambient_started, ui_started, stolen, finished, rejected,
  missing_sounds }`.

## 4. Приложение: `AudioApp` (`crates/gwe-app/src/audio_app.rs`)

**Запуск** (`AudioApp::start(root, enabled, master_volume)`), вызывается в `main.rs`
до создания окна (`main.rs:2705-2707`):

- `enabled == false` (`--no-audio`) → лог `audio: disabled (--no-audio)`, возврат `None`;
- `CpalAudio::start(AudioConfig { max_voices: MAX_VOICES = 32, master_volume,
  force_null: false, device_name: None })`; ошибка старта — предупреждение и работа без
  звука (`audio: disabled (engine start failed: ...)`);
- банк: `BankConfig { max_file_bytes: 4 МиБ, max_total_pcm_bytes: 64 МиБ }`;
- **роли → файлы** (`ROLE_CANDIDATES`, первый существующий побеждает; запасные пути —
  заглушки тестового корня `D:\Games\GlobalWarRust`):

| Роль | Кандидаты (относительно `--root`) |
|---|---|
| `footstep_a` | `gamedata/sounds/material/human/step/asphalt1.ogg` → `gamedata/sounds/help_4.ogg` |
| `footstep_b` | `gamedata/sounds/material/human/step/asphalt2.ogg` → `gamedata/sounds/help_6.ogg` |
| `shot` | `gamedata/sounds/weapons/ak/ak_shoot1.ogg` → `gamedata/sounds/weapons/ak/ak_shoot.ogg`; файла нет — синтетическая заглушка `gwe_sound::synth::gunshot` (см. ниже), голосовая фраза никогда не используется |
| `ambient` | `gamedata/sounds/ambient/background/marsh_bkg_1.ogg` → `gamedata/sounds/intro_music_1.ogg` |

  Нет ни одного кандидата — warn `audio: sound '<role>' missing (...); role stays silent`,
  роль молчит. Исключение — `shot`: если файла оружия нет (лёгкий тестовый корень без
  `sounds/weapons`), один раз при старте регистрируется синтетический выстрел
  `synth::gunshot(частота устройства, 0)` (`SoundBank::register_decoded`, 280 мс,
  детерминированный шум + низкочастотный удар, пик 0.8) со строкой
  `audio: sound 'shot' <- synthetic gunshot placeholder (<Hz>, no weapon sample of [...]
  in the root)`. Это заглушка до подстановки реальных `snd_shoot` по оружию (план 72,
  W4/V3).
- `SoundDirector::new(engine, bank, DirectorConfig::default())`, затем
  `play_ambient("ambient")` (если не влез в бюджет голосов — warn).

**Логи старта** (stdout + `log`):
`audio: backend <Cpal|Null> device '<имя>' (<Hz>, <ch> ch) fallback <bool> | sounds <n>
(<MB>, errors <n>) in <ms> | voices max 32`, по строке на роль
(`audio: sound 'footstep_a' <- gamedata/sounds/...`) и
`audio: ambient looping|silent (...) | start <ms> (master volume <f>)`.

**Кадр**: `AudioApp::collect_sim_shots(&mut WorldSim)` (вызывается в `main.rs` перед
`frame` при `--sim`): дренирует события симуляции
(`WorldSim::drain_shot_events_into`) в переиспользуемый буфер и складывает
`ShotFired { origin }` с конечными координатами в `pending_shots` (аллокаций на кадр
нет после прогрева буферов). Затем `AudioApp::frame(dt, paused, player, sim_shots)`:

- `player_state(player)` — снимок игрока (`position` ног, `velocity`, `grounded`, `yaw`,
  `pitch`, `eye_height`); при `paused` скорость обнуляется, чтобы шаги стихли;
- слушатель = `listener_pose()`; `sim_shots` = `WorldSim::counters.shots` (когда есть
  `--sim --combat`);
- `director.update(dt, listener, player, sim, &pending_shots)` — шаги, позиционные
  выстрелы, опрос событий; `pending_shots` очищается.

**Отчёт** (`AudioApp::report_lines`, печатается при завершении рядом с прочими
сводками):

- строка бэкенда/банка/устройства + строки ролей;
- `audio: voices started N | active N | footsteps N | shots N (dropped N) | ambient N |
  ui N | stolen N | finished N | rejected N | missing N`;
- `audio: callbacks N | avg <µs> max <µs> | overruns N`.

`shutdown()` (идемпотентно) останавливает дирижёра и движок.

## 5. Настройки

| Что | Значение | Где |
|---|---|---|
| `--no-audio` | выключить звук (по умолчанию звук включён) | CLI, `cfg.no_audio` |
| `--audio-volume F` | мастер-громкость 0..=2 (умолч. 1.0) | CLI, `cfg.audio_volume` |
| `snd_enabled` | bool, дефолт 1, флаг `--no-audio` | cvar, [console.md](console.md) |
| `snd_volume` | float 0..2, дефолт 1.0, флаг `--audio-volume` | cvar |

Оба cvar'а помечены «только старт»: смена в рантайме сохраняется и один раз пишет
`requires restart` (`cvars_runtime.rs:85-86`). Остальные параметры звука
(`DirectorConfig`, `MAX_VOICES`, лимиты банка, чувствительность шагов) — константы
кода, cvar'ов у них нет.

**Lua и консоль.** Ни `gwe-lua-api`, ни `ConsoleHost` команд звука не имеют: из
скриптов доступны только `gwe.cvars.get/set` для `snd_*` (значение применится после
перезапуска).

## 6. Ограничения

- **Нет окклюзии/реверба и HRTF.** Пространственные выстрелы NPC используют
  дистанционное затухание и pan от слушателя, но не проверяют перекрытие стенами
  (окклюзия) и не используют реверб; фильтров/HRTF нет. Звук выстрела один на все
  оружия (роль `shot`), реальные `snd_shoot`/`snd_reload`/`snd_empty` из LTX оружия
  ещё не читаются (план 72, W4/V3).
- Нет выбора материала шагов (только `asphalt1/asphalt2` или заглушки), нет звуков
  анимаций (`Footstep`/`Shot` события `gwe-anim` в звук не подключены), нет звуков
  оружия игрока, диалогов (`<snd>` в диалогах не проигрывается), UI-кликов, музыки и
  реверба/окклюзии; нет 3D-HRTF.
- Звук нельзя сменить в рантайме: громкость читается только при старте
  (`snd_volume`/`snd_enabled` — «requires restart»), дирижёр не вызывает
  `set_master_volume` после создания.
- Декодирование банка синхронное на старте; файлы > 4 МиБ и суммарный PCM > 64 МиБ
  пропускаются (роль тогда остаётся на запасном кандидате или молчит).
- Выбор устройства — только через `AudioConfig::device_name` (подстрока), флага CLI
  для него нет.
- Ресемплинг линейный (качество не Hi-Fi), панорама — постоянной мощности без
  фильтров; каналы вывода > 2 не поддерживаются.
- Python/скриптовых средств микширования и внешнего аудио-API (как `gwe-audio`
  наружу) нет — контракт живёт только внутри Rust-крейтов.
