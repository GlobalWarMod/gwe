# Ввод GWE: действия, привязки, события платформы

Ввод разделён на три слоя: **события платформы** (`gwe-platform`), **семантические
действия** (`gwe-input`) и **склейка в приложении** (`gwe-app`). Игровой и UI-код
никогда не читают сырые клавиши — только `ActionId` (`gwe-input/src/lib.rs:4-20`).

| Слой | Крейт / файлы | Роль |
|---|---|---|
| События | `crates/gwe-platform/src/input.rs`, `lib.rs` | контракт `InputEvent`, `Key`, `MouseButton`, трейт `Window` (в т.ч. `set_cursor_capture`) |
| Адаптер | `crates/gwe-platform-winit/src/lib.rs` | winit 0.30 → `InputEvent`, захват курсора |
| Действия | `crates/gwe-input/src/{action,binding,map,state}.rs` | `ActionId`, `Context`, `BindingMap`, `ActionState`, файл `controls.ltx` |
| Склейка | `crates/gwe-app/src/{input_app.rs,controls_app.rs}` | загрузка/сохранение раскладки, `--bind`/`--reset-bindings`/`--dump-bindings`, `AppInput`, контекст, UI-клавиши, ввод игрока |
| Оконный цикл | `crates/gwe-app/src/main.rs` | захват курсора, консоль/F3/HUD-клавиши, передача событий в UI и игру |
| Скрипты | `gwe-lua-api` | `gwe.input.*` — [lua_api.md](lua_api.md) (строка 9) |

## 1. События платформы (`gwe-platform`)

`InputEvent` (`input.rs:264-337`):

| Вариант | Смысл |
|---|---|
| `CloseRequested` / `Resized { width, height }` / `ScaleFactorChanged { scale_factor }` | окно |
| `Focused(bool)` | фокус клавиатуры (см. захват курсора ниже) |
| `Key { key, pressed, repeat }` | нажатие/отпускание **физической** клавиши; `repeat` — автоповтор |
| `ModifiersChanged { shift, ctrl, alt, super_key }` | состояние модификаторов ОС; приходит **до** нажатия клавиши, чтобы можно было отличить `Shift+Backquote` от `Backquote`; для привязок не требуется |
| `MouseButton { button, pressed }` | кнопки мыши/мыши с боковыми |
| `Text(String)` | символы в активной раскладке (`"a"`, `"я"`), только для не-управляющих символов и никогда при Ctrl/Alt/Super |
| `MouseMoved { x, y }` | абсолютная позиция в клиентской области, физ. пиксели; доставляется всегда, в захвате не нужен |
| `MouseDelta { dx, dy }` | **сырое** относительное движение устройства (не пиксели, не масштабируется DPI, без акселерации ОС); только при фокусе; захват курсора для него не требуется (на Wayland без граба может отсутствовать) |
| `MouseWheel { delta_y }` | колесо в «щелчках» (`1.0` ≈ один щелчок), положителен при прокрутке контента вниз (конвенция winit); пиксельные дельты тачпадов делятся на `WHEEL_PIXELS_PER_LINE = 40.0` |
| `CursorCaptureChanged { captured }` | состояние захвата изменилось (по запросу или принудительно на потере фокуса) |

`Key` (`input.rs:29-136`) — **физическая** карта клавиш (позиция на клавиатуре, не
символ): `Escape`, `Enter`, `Tab`, `Space`, стрелки, `Insert/Delete/Home/End/PageUp/
PageDown`, `CapsLock/NumLock/ScrollLock/PrintScreen/Pause/ContextMenu`,
`ShiftLeft/Right`, `ControlLeft/Right`, `AltLeft/Right`, `SuperLeft/Right`, `F1..F12`,
`KeyA..KeyZ`, `Digit(0..=9)` (верхний ряд), `Minus/Equal/BracketLeft/.../Backquote/
IntlBackslash`, `Numpad0..9`, `NumpadAdd/Subtract/Multiply/Divide/Decimal/Enter/Equal/
Comma`, `Unknown` (всё, что вне контракта: F13–F35, медиа-клавиши и т.п.).
`MouseButton` — `Left`, `Right`, `Middle`, `Back` (X1), `Forward` (X2), `Other(u16)`.

## 2. Адаптер winit (`gwe-platform-winit`)

- **Клавиши:** `WindowEvent::KeyboardInput` → `translate_key(event.physical_key)`
  (`translate_key_code(KeyCode)`, `lib.rs:53-60+`) — только физический код, никогда не
  VK-код и не раскладка; затем `InputEvent::Key`; сразу после этого — необязательный
  `InputEvent::Text` через `translate_text` (управляющие символы отбрасываются,
  при зажатом Ctrl/Alt/Super символы не печатаются, `lib.rs:702-709`).
- **Модификаторы:** `WindowEvent::ModifiersChanged` → `translate_modifiers` →
  `InputEvent::ModifiersChanged`, только при изменении (`lib.rs:675-690`).
- **Мышь:** `MouseInput` → `MouseButton`; `CursorMoved` → `MouseMoved` (физ. координаты);
  `MouseWheel` → `translate_wheel_delta` → `MouseWheel`.
- **Сырое движение:** `ApplicationHandler::device_event` — `DeviceEvent::MouseMotion` →
  `InputEvent::MouseDelta`, **только пока `self.focused`** (`lib.rs:744-760`).
- **Захват курсора** (`Window::set_cursor_capture`): при захвате курсор скрывается
  (`set_cursor_visible(false)`) и берётся `CursorGrabMode::Locked`; если ОС отказала —
  фолбэк на `Confined` (лог `winit: cursor Locked grab failed (...); using Confined`);
  если не удалось и это — захват отменяется (warn, курсор снова видим). При снятии —
  `CursorGrabMode::None` + курсор видим (`apply_capture`, `lib.rs:357-385`). Смена
  состояния кладёт `InputEvent::CursorCaptureChanged { captured: actual }` в очередь
  событий (`queue_event`, дренаж на `about_to_wait`), т.е. событие приходит
  асинхронно относительно вызова.
- **Потеря фокуса:** `WindowEvent::Focused(false)` → `release_capture()` (захват
  снимается **до** доставки `Focused`), затем `InputEvent::Focused(false)` и
  `CursorCaptureChanged { captured: false }`; при возврате фокуса захват сам **не**
  возвращается, но OS-флаги граба переприменяются, если приложение уже запросило
  захват (`lib.rs:649-674`). `suspended()` тоже отпускает захват.

## 3. Семантические действия (`gwe-input`)

**Действия** (`action.rs`): 24 `ActionId` — `MoveForward`, `MoveBack`, `MoveLeft`,
`MoveRight`, `Jump`, `Sprint`, `Crouch`, `Interact`, `Use`, `Aim`, `Fire`, `Reload`,
`Inventory`, `Pause`, `UiAccept`, `UiCancel`, `UiUp`, `UiDown`, `UiLeft`, `UiRight`,
`UiTab`, `UiBackTab`, `QuickSave`, `QuickLoad`. Имена (`name()`): `move_forward`,
`jump`, `ui_accept`, `ui_back_tab`, `quick_save`, `quick_load`, …; `from_name`
игнорирует регистр, `_` и `-`. `is_ui()` — 8 UI-действий; `default_context()`:
UI-действия → `Menu`, остальные → `Gameplay`.

**Контексты** (`Context`): `Gameplay` и `Menu` — раздельные таблицы привязок; одно
имя клавиши может быть занято разными действиями (`Escape` = `Pause` в игре,
`UiCancel` в меню).

**Привязка** (`binding.rs`): `Binding { input, modifiers }`,
`BindingInput = Key(Key) | Mouse(MouseButton) | WheelUp | WheelDown`. Канонические
имена: вариант `Key` (`KeyW`, `Space`, `ShiftLeft`, `ArrowUp`, `Digit3`, …),
`Mouse0..Mouse4` (left, right, middle, back, forward; `Mouse5+` для `Other`),
`WheelUp`/`WheelDown`. Текстовая запись: `[Shift+][Ctrl+][Alt+]<ввод>`; при разборе
принимаются алиасы (`W`, `Shift`, `Ctrl`, `Alt`, `MouseLeft`, `Up`, `Esc`, …).

**`BindingMap`** (`map.rs`):

- на контекст и действие — упорядоченный список слотов (0 — основное, 1 —
  дополнительное, дальше добавленные), у каждого слота `priority: i32`;
- `actions_for(input, modifiers, context)`: привязка совпадает, если все её
  модификаторы зажаты; если хоть одна совпавшая привязка требует модификаторы, менее
  специфичные на том же вводе подавляются (`Shift+Tab` → только `UiBackTab`, при этом
  `Shift+KeyW` без своей привязки по-прежнему даёт `MoveForward`); порядок — по
  специфичности, затем по приоритету (больше — раньше), при равенстве — по порядку
  `ActionId::ALL`;
- `conflicts_for(binding, context)` — кто ещё занимает тот же ввод с совместимым
  набором модификаторов (`KeyE` → `[Interact, Use]` в дефолте);
- мутации: `add_binding`, `add_alternate`, `rebind(action, slot, binding, context)`
  (слот за концом — добавление с приоритетом основного), `unbind`, `unbind_all`,
  `reset_defaults`, `entries(context)`.

**Встроенная раскладка** (`BindingMap::defaults`, `map.rs:81-144`):

- `Gameplay`: `KeyW/S/A/D` (+ `ArrowUp/Down/Left/Right`) — `move_*`; `Space` — `Jump`;
  `ShiftLeft` (+ `ShiftRight`) — `Sprint`; `ControlLeft` (+ `KeyC`) — `Crouch`;
  `KeyE` — `Interact` (приоритет 10) и `Use` (0); `MouseRight` — `Aim`;
  `MouseLeft` — `Fire`; `KeyR` — `Reload`; `KeyI` (+ `Tab`) — `Inventory`;
  `Escape` — `Pause`; `F5` — `QuickSave` (слот `quick`), `F9` — `QuickLoad`
  (план 44D).
- `Menu`: `Enter` (+ `NumpadEnter`) — `UiAccept`; `Escape` — `UiCancel` (10) и
  `Pause` (0); стрелки (+ `W`/`S`/`A`/`D`) — `UiUp/Down/Left/Right`; `Tab` — `UiTab`;
  `Shift+Tab` — `UiBackTab`.

**`ActionState`** (`state.rs`): `held`, `just_pressed`, `just_released`; автоповторы
игнорируются; колесо: `delta_y > 0` → `WheelDown`, `< 0` → `WheelUp`; `end_frame()`
чистит только фронты, `clear()` сбрасывает всё (потеря фокуса/пауза);
`set_context` при смене контекста пересчитывает `held` без фронтов;
`refresh_bindings` пересчитывает `held` после смены раскладки; `axis(neg, pos)` для
осей движения.

## 4. Файл `controls.ltx`

Путь: `<root>/appdata/controls.ltx` (`input_app::controls_path`). Формат
(`BindingMap::serialize_ltx`, `map.rs:350-379`) — секции контекстов и строки
`действие|слот|приоритет|привязка`, слоты идут по порядку с 0:

```ini
[gameplay]
move_forward|0|0|KeyW
move_forward|1|0|ArrowUp
jump|0|0|Space
sprint|0|0|ShiftLeft
sprint|1|0|ShiftRight
interact|0|10|KeyE
use|0|0|KeyE
[menu]
ui_accept|0|0|Enter
ui_cancel|0|10|Escape
ui_back_tab|0|0|Shift+Tab
```

Загрузка: `load_or_default(path)` — отсутствующий, нечитаемый или испорченный файл
даёт встроенную раскладку (не ошибку). Разбор (`deserialize_ltx`): пустые строки и
комментарии `;` / `#` пропускаются; любая битая строка (нет секции, неизвестное
действие/контекст, плохой слот/приоритет/привязка, слот не по порядку) — ошибка,
и текущая карта не меняется. Сохранение (`save_file`) создаёт каталог и пишет файл
целиком.

## 5. Флаги CLI

| Флаг | Поведение |
|---|---|
| `--dump-bindings` | печатает `serialize_ltx()` в stdout и выходит (`main.rs:4183-4185`) |
| `--bind A=B` | `[context.]action=<binding>`; примеры `jump=KeyJ`, `menu.ui_accept=F`, `jump=none` (снять все слоты). Целевой контекст по умолчанию — `ActionId::default_context()` |
| `--reset-bindings` | встроенная раскладка + сохранение файла |

`input_app::apply_cli(root, binds, reset)`: при `reset` или непустом `binds` результат
сохраняется в `appdata/controls.ltx` (ошибка разбора/записи — сообщение вида
`--bind 'x': ...` / `save <путь>: ...`). Флаги — только CLI, cvar'а у раскладки нет.

## 6. Склейка в приложении (`input_app.rs`, `controls_app.rs`, `main.rs`)

**`AppInput`**: обёртка `ActionState` + живая раскладка `SharedBindings`
(`gwe_lua_api::SharedInput`), общая с Lua `gwe.input.*`:

- `from_shared` стартует в контексте `Menu` (меню идут первыми);
- `sync_map()` на каждом событии/кадре сверяет `revision()` и при изменении
  перечитывает карту из Lua (`rebind`/`unbind`/`reset` действуют на лету,
  `refresh_bindings` без фронтов);
- `feed(event)`: пока идёт захват клавиши (`gwe.input.capture_key`) — событие
  проглатывается: `capture_binding_name` отдаёт каноническое имя (`"KeyJ"`,
  `"Mouse0"`; только нажатие без автоповтора и не колесо) и завершает захват,
  `actions.clear()`; отпускания всё же прогоняются, чтобы клавиши не залипали;
- в `Menu` голые фронты `Space` дополнительно проходят как `UiKey::Space`
  (`Space` не привязан в `Menu`, но `gwe-ui` активирует им виджет);
- `player_input()` → `PlayerInput { forward: axis(MoveBack, MoveForward),
  strafe: axis(MoveLeft, MoveRight), run: held(Sprint), jump: just_pressed(Jump) }`;
- `ui_key_edges()` — фронты UI-действий в порядке нажатий, затем отпусканий, плюс
  `Space`-фронты; `ui_key_for` мапит `UiAccept→Enter`, `UiCancel→Escape`,
  `UiUp/Down/Left/Right→Up/Down/Left/Right`, `UiTab→Tab`, `UiBackTab→BackTab`;
- `end_frame()` чистит фронты (раз в кадр), `clear()` — всё.

**Контекст** в оконном цикле: `Gameplay` пока `--play` активен **и** курсор захвачен,
иначе `Menu` (`main.rs:3187-3191`, `3554-3561`; то же для колеса — `3974-3980`).

**Захват курсора** (подробнее о поведении в игре — [player.md](player.md)):

- При старте `--play` захватывает курсор, в том числе с пассивным `--ui-lua … --ui-hud`.
  Меню Lua без HUD, активные элементы управления, модальное окно, захват клавиши,
  диалог и открытый инвентарь оставляют курсор свободным. Журнал сообщает причину
  паузы и как вернуться в игру. Режим `--free-cam` всегда захватывает курсор.
  Escape в игре — `Pause`: пауза,
  `clear()`, `set_cursor_capture(false)`; клик мышью при отпущенном курсоре —
  повторный захват; `Focused(false)` — `clear()` + `UiEvent::FocusLost`;
  `Focused(true)` — восстановление захвата, если он был нужен и не мешают
  консоль/диалог (`should_restore_capture`);
- `CursorCaptureChanged { captured }` управляет флагами `PlayInput { captured, paused }`
  (`captured == false` → `paused = true` + `clear()`);
- консоль при открытии отпускает курсор и ставит паузу, при закрытии
  восстанавливает захват.

**UI и оверлеи** (`main.rs:3144-3182`, `3295-3414`, `3928-4010`):

- Lua-UI (`--ui-lua`): события клавиш приходят как `UiEvent::Key { key: UiKey, pressed }`
  из `ui_key_edges()`, плюс сырые `Space`-фронты; мышь — `PointerDown/PointerUp/
  PointerMove` (физ. координаты) и колесо `UiEvent::Wheel { delta_y }`
  (`delta_y * WHEEL_DP_PER_NOTCH`, константа `48.0`), только когда курсор не захвачен
  и не идёт `capture_key`;
- HUD (`--ui-hud` / `--hud-inventory`) и панель диалога (`--dialog`) перехватывают
  клавиши **до** Lua-экрана и до игры: `Tab`/`KeyI` → `UiKey::Tab`, `ArrowUp/Down`,
  `Enter`, `Space`, `Escape`. Потреблённые клавиши не доходят ни до Lua-экрана, ни до
  действий игры; клики и колесо сначала идут в `send_dialog_event` / `send_hud_event`;
- `F3` (консоль закрыта) — цикл `r_showfps` Off → Compact → Detailed → Full → Off,
  при необходимости лениво создаётся overlay-only UI-пас (`main.rs:3071-3097`);
- `--free-cam`: клавиши контекста `Gameplay` (`WASD`, `Space`/`Crouch`, `Sprint`),
  `Escape` переключает захват курсора, а не выходит.

**Консоль** (`gwe-app/src/console_app.rs` — см. [console.md](console.md) §5):

- закрытая консоль реагирует только на `` ` ``/`~` (`Key::Backquote`) — открыть
  командную консоль, **Shift+`~`** — открыть окно лога (только чтение), `F10` —
  переключить консоль, плюс изменения модификаторов и `Text` (чтобы проглотить
  символ самой клавиши-переключателя); всё остальное возвращает `ConsoleAction::None`;
- открытая консоль потребляет **все** события (клавиши, `Text`, колесо — 3 строки на
  щелчок, клики), они не доходят до игры, Lua-UI и HUD;
- `Esc` — закрыть, `Tab` — автодополнение, `Up/Down` — история, `PgUp/PgDn` и колесо —
  прокрутка, `Enter` — выполнить, `Ctrl+C`/`Ctrl+V` — внутренний буфер (системный
  буфер обмена не используется);
- `ModifiersChanged` даёт состояние Shift/Ctrl (`shift_down`/`ctrl_down`), клавиши
  Shift также обновляют `shift_down`.

**Скрипты.** `gwe.input.*` (живая раскладка, `rebind`, `unbind`, `unbind_all`,
`reset`, `conflicts`, `entries`, `save`, `context`, `capture_key`/`cancel_capture`/
`is_capturing`) — полная таблица и пример экрана управления в
[lua_api.md](lua_api.md) (строка 9). Имена действий и контекстов в Lua те же, что в
`controls.ltx` (`move_forward`, `gameplay`, `menu`).

## 7. Ограничения

- Клавиши HUD/диалога (`Tab`/`KeyI`, стрелки, `Enter`, `Space`, `Escape`), клавиши
  консоли (`Backquote`, `F10`, `F3`, `Esc`, `Tab`, `Up/Down`, `PgUp/PgDn`) и панели
  сохранений (стрелки, `Enter`, `Space`, `Esc`, `Tab`) — **литеральные**
  сопоставления в `main.rs`/`console_app.rs`/`save_ui.rs`, а не привязки
  `gwe-input`: переназначить их через `controls.ltx` нельзя. Быстрые сохранение/
  загрузка (план 44D) — наоборот, действия `QuickSave`/`QuickLoad` (`F5`/`F9` по
  умолчанию в `Gameplay`) и переназначаются `--bind quick_save=KeyK` /
  `--bind gameplay.quick_load=F8`; пока открыта консоль, панель сохранений или
  модальное окно, F5/F9 не срабатывают.
- `in_sensitivity` (cvar, диапазон 0.05..20) не подключён к чувствительности мыши
  игрока (0.002 рад/ед.) и `--free-cam`; значение только хранится.
- Привязки — только к физическим клавишам/кнопкам/колесу: нет скриптовых
  макросов/комбо (последовательных привязок), нет геймпадов/осей джойстика, нет
  хотрелоада файла с диска (читается на старте, меняется через `--bind`/Lua).
- Если захват курсора невозможен (Locked и Confined оба неудовлетворены платформой),
  адаптер оставляет курсор видимым, и `CursorCaptureChanged { captured: false }`
  оставит игру на паузе (по логу `cursor capture requested -> captured false`).
- `MouseDelta` доставляется только при фокусе окна; на платформах, где сырое
  движение требует граба (Wayland), без захвата дельт не будет.
- Аксиальных/полуосевых значений у действий нет (`axis` собирается из двух
  `held`-действий в `−1..=1`), «мышь как ось» тоже нет.
- Консоль использует внутренний буфер обмена; системный не подключён.
