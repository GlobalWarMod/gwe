# 40. CVars и встроенная консоль (крутить настройки движка в рантайме)

> **Статус на 28.12.2026 — Реализовано** · [Сводка](README.md#status) · `becdfb2`
>
> Реестр CVars, архив, графическая консоль, история и Tab, Lua `gwe.cvars`, параметры `--cvar` и `--exec` работают в предусмотренных режимах.
>
> **Границы реализации**
>
> Lua-команда использует `eval`. Системный буфер обмена и сохранение истории были опциональны.
>
> Проверено по [`core/cvars.rs:1`](../crates/gwe-core/src/cvars.rs#L1).

**Исходный статус:** проект (запрошен разработчиком 2026-12-24). Сейчас: **CVars нет, консоли нет** (0 упоминаний в
крейтах; всё через 91 CLI-флаг `gwe-app/src/main.rs`, которые применяются только при старте). Нужно:
реестр CVars (общий для движка/игр/модов) + консоль в `gwe-app` на `gwe-ui`, чтобы менять настройки
в рантайме (облака, cutaway, рендер, погода, режимы). Приоритет реализации — сразу после воды v2 и фикса
ревью волны 20, **до** облаков/cutaway/RTS-пресета (эти системы будут регистрировать свои cvar'ы).

## 1. CVars (`gwe-core/src/cvars.rs` или новый небольшой крейт `gwe-console`)

- Типы/определения:
  - `CVarKind { Bool, Int { min, max }, Float { min, max }, Str { max_len }, Enum(&'static [&'static str]) }`;
  - `CVarDef { name: &'static str, default: String, kind, help: &'static str, flags: CVarFlags }`;
  - `CVarFlags { archive: bool /* писать в appdata/gwe_settings.ltx */, cheat: bool, runtime: bool /* можно менять на лету */, hidden: bool }`.
- Реестр `CVars`:
  - `register(CVarDef)`, `get(name) -> Option<&str>`, `get_bool/get_i32/get_f32/get_enum`, `set(name, value) -> Result<SetOutcome{changed: bool}, CVarError>`;
  - парсинг значений: bool `1/0/true/false/on/off/yes/no`, int/float с проверкой диапазона, enum по строке,
    строка с trim; ошибки — понятный текст (`unknown cvar`, `bad value for r_exposure (expected float 0.05..8)`);
  - `list(filter) -> Vec<(&str, &str, &str, &str)>` (name, value, default, kind+range), `reset(name|all)`,
    `revision() -> u64` (инкремент на любое `changed` — подсистемы читают раз в кадр дёшево, без callback-
    аллокаций), `snapshot()/apply_archive(&str)` для LTX;
  - персистентность: `appdata/gwe_settings.ltx` (только `archive`-cvar'ы, секция `[cvars]`, `name = value`),
    загрузка на старте; **приоритет: CLI/`--cvar` > файл > default**;
  - имена: `r_*` рендер, `g_*` игра/симуляция, `in_*` ввод, `snd_*` звук, `net_*` сеть, `cut_*`/`cloud_*`/
    `weather_*` — по подсистемам.
- **Существующие 91 CLI-флаг не ломаем**: парсер `main.rs` остаётся, но значения сводятся в `CVars`
  (`--deferred` → `r_deferred 1`, `--shadows`/`--shadow-*` → `r_shadows`/`r_shadow_res`/…, `--tonemap` →
  `r_tonemap`, `--exposure` → `r_exposure`, `--rpreset` → `r_preset`, `--weather` → `r_weather`,
  `--weather-hour` → `r_weather_hour`, `--no-water` → `r_water 0`, `--no-rain` → `r_rain 0`, `--no-clouds` →
  `r_clouds 0`, `--no-sky` → `r_sky 0`, `--no-pbr` → `r_pbr 0`, `--no-hdr` → `r_hdr 0`, `--no-vsync` →
  `r_vsync 0`, `--view-far` → `r_view_far`, `--no-cull` → `r_cull 0`, `--no-portal-cull` → `r_portal_cull 0`,
  `--fixed-time` → `g_fixed_time`, `--sim-agents` → `g_sim_agents`, `--no-audio` → `snd_enabled 0`,
  `--audio-volume` → `snd_volume`, `--no-statics` → `r_statics 0`, `--no-pbr`… и новые: `cloud_*`, `weather_fx`,
  `cutaway*`). `--cvar name=value` (повторяемый) — общий путь для всех.
- Подсистемы читают cvar'ы: рендерер — `Renderer::apply_cvars(&CVars)` при изменении `revision()` раз в кадр
  (или точечные `set_*`, уже существующие: `set_deferred`, `set_sky`, `set_exposure`…, чего нет — добавить);
  погода/облака/cutaway — свои `set_*` по cvar'ам. `Renderer` и сим **не** зависят от текстового парсера
  консоли.
- Lua: `gwe.cvars.get(name)` → значение, `gwe.cvars.set(name, value)` → `true` | `nil, err`,
  `gwe.cvars.list(filter)`, `gwe.cvars.reset(name)` (для модов; документация — `docs/lua_api.md`, ru/en).
- Headless: `gwe-headless` поддерживает `--cvar name=value` и `--exec <file>` (batch-строки команд),
  результаты — в лог.

## 2. Консоль (`gwe-app/src/console_app.rs` + UI-виджет `gwe-ui/src/console.rs`)

- Открытие: клавиша `` ` ``/`~` (Backquote, работает независимо от раскладки) или `F10`; `--console` —
  открыть при старте; `--exec "<cmd; cmd>"` / `--exec <file>` — выполнить и показать в логе (для тестов/CI).
  Закрытие: та же клавиша / `Escape`. При открытой консоли клавиатура/мышь идут в консоль, игра и Lua-экран
  их не получают (как с HUD/диалогом — `handle_key`/`send_event`). Закрытая консоль — 0 работы/0 стоимости.
- UI (на `gwe-ui`, в том же UI-пассе, общий `TextShaper`, как HUD/инвентарь/диалог): нижняя панель ~40 %
  экрана, полупрозрачный фон; лог (последние N строк, прокрутка PageUp/PageDown/колесо), строка ввода с
  курсором, подсказка/автодополнение (Tab), история (Up/Down), подсветка ошибок (красным) и результатов;
  один размер шрифта (чтобы не плодить атлас-страницы).
- Ввод текста: сейчас `gwe-platform::InputEvent` несёт только клавиши (без текста). Добавить аддитивно
  `InputEvent::Text(String)` (winit 0.30 `KeyEvent::text`, отфильтровать control-символы, `\r` → Enter);
  пригодится и для будущего чата MP / SDK. Консоль обрабатывает `Text`, `Enter`, `Tab`, `Backspace`,
  `Delete`, `Left/Right/Home/End`, `Up/Down`, `PageUp/PageDown`, `Escape`, `Ctrl+C/V` (clipboard —
  опционально).
- Парсер команд (`CommandRegistry` рядом с `CVars`): токены через пробел с кавычками `"..."`, `;` —
  разделитель нескольких команд в строке, `//` — комментарий. Команды (минимум):
  - `help [cmd]`, `cvars [фильтр]`, `get <name>`, `set <name> <value>` (и просто `<name> <value>` для
    известного cvar'а), `toggle <name>`, `reset <name|all>`, `save`, `exec <file>`;
  - `echo <text>`, `clear`, `quit`/`exit`;
  - `lua <code>` и `lua <модуль>` — выполнить Lua через загруженную VM (вывод `print` — в лог консоли);
  - `stats` — FPS/CPU/GPU-пассы/DC из `FrameReport`; `profile on|off|metrics`;
  - `cam x y z yaw pitch` — камера (появится с режимом камеры/`--camera`), `weather <name>`, `time <hour>`,
    `clouds ...`, `cutaway ...`, `water ...` — по мере появления подсистем;
  - позже (не в этой задаче): `map`, `spawn`, `god`, `noclip`, `give`, `tp`.
- История в памяти (+ опционально `appdata/gwe_console_history.txt`, последние 100 строк); `Tab` дополняет
  имена cvar'ов/команд.
- При открытой консоли UI-кадр вырастает на панель (≈ как HUD): GPU ≤ 0.05–0.1 мс, CPU — только по вводу;
  при закрытой — 0.
- Сеть: консоль локальная (клиент/хост крутит свои cvar'ы; серверные cheat-настройки клиентом не меняются).
- SDK-консоль (`plans/31-sdk-editors.md`, SDK-5) использует ту же инфраструктуру (`CVars` + `CommandRegistry`)
  с панелью ImGui.

## 3. Приёмка

- **Тесты `CVars`**: типы/диапазоны/enum, парсинг bool/int/float/string и ошибок (неизвестное имя, выход за
  диапазон, NaN/∞), `set` возвращает `changed`/`revision()`, `reset`, `archive` roundtrip LTX, приоритеты
  CLI > файл > default, `list(filter)`.
- **Тесты команд/парсера**: токенизация (кавычки, `;`, `//`), `set/get/toggle/reset/exec`, неизвестная
  команда → сообщение без паники, история/автодополнение, headless `--cvar`/`--exec`.
- **UI/GPU**: `gwe.exe --console --exec "set r_exposure 1.5"` — скриншот открытой консоли с логом; ввод с
  клавиатуры (инъекция клавиш, как в волне 13) `set r_exposure 1.5` + Enter → картинка меняется
  (`frame-metrics` diff против default), `toggle r_deferred` переключает пассы (видно в `--profile metrics`),
  `lua gwe.log(1+1)` выводит `2`; `Escape` закрывает, дальше клавиши снова идут в игру; консоль не конфликтует
  с HUD (`Tab/I`), диалогом, инвентарём и `--ui-lua`; при закрытой консоли кадр бит-в-бит как раньше.
- **Регресс**: все прежние CLI-флаги работают (тесты парсинга `main.rs`), `cargo test --workspace` зелёный,
  FPS `--play --frames 240 --no-vsync` без падения, сим 1000/10k без изменений.
- **Документация**: `docs/console.md` (cvar'ы по подсистемам, команды, `--cvar/--exec/--console`, история,
  Lua `gwe.cvars.*`), запись в `docs/changelog.md`, строка в README и `docs/lua_api.md` (+en) для `gwe.cvars`.

## 4. Очередь

1. Вода v2 (`--water high`, `--camera`) — в работе (`9616b9b2`).
2. Фиксер ревью волны 20 (framegraph cycle/`depth_write`, `set_time` в `--play`, мипы, gutter, `set_rain_texture(None)`,
   дождь на все виды, `clouds_color` 4 числа, устойчивость тестов).
3. **CVars + консоль** (этот документ) — до облаков/cutaway/RTS-пресета, т.к. они регистрируют свои cvar'ы и
   команды.
4. Облака (`plans/38-clouds-and-weather.md`, §1 + §1.9) → погодные эффекты v2 (§2) → cutaway
   (`plans/39-cutaway-occlusion.md`).
5. Волна 21: 21B (`gwe-net-udp`) и 21C (`NetSession`) — параллельно/по очереди, файлы не пересекаются с
   консолью (21C трогает `gwe-app/main.rs` — координировать с консолью: `main.rs` только тонкая обвязка).

**Правило по размеру файлов** (владелец): `cvars.rs`, `console_app.rs`, `gwe-ui/src/console.rs` — отдельными
небольшими модулями; `main.rs`/`renderer.rs` не раздувать.

**Статус (2026-12-25):** реализовано — CVars (69 cvar'ов, архив `appdata/gwe_settings.ltx`, `--cvar`), консоль в окне (Backquote/F10, `--console`, `--exec`, команды подсистем), применение cvar'ов в рантайме, оверлей ФПС (`r_showfps`/F3, `--showfps`), headless `--cvar`/`--exec`; описание — `docs/console.md`, `docs/render.md` §7.1.
