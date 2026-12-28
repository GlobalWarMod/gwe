# Скрипты в GWE: загрузчик, `require`, `io` и X-Ray-совместимость

Документ по волнам **W0/W1** плана 49 (`plans/49-gw-scripts-analysis.md`): как GWE
загружает скрипты GlobalWar, что именно доступно из Lua в песочницах и какие
движковые имена закрывает X-Ray-шим. Связанные документы: `docs/lua_api.md`
(полная поверхность `gwe.*`), `docs/architecture.md`.

Исходники: `crates/gwe-script-lua/src/{fs,loader,loader_lua,vm,init,engine}.rs`,
`crates/gwe-lua-api/src/{scripts,xray_compat,api}.rs`.
Тесты: `crates/gwe-script-lua/tests/loader.rs`,
`crates/gwe-lua-api/tests/scripts_lua.rs`.

## 1. Раскладка скриптов

| Путь в `gamedata/` | Что это | Как грузится |
|---|---|---|
| `scripts/<name>/main.lua` | GWE-модуль (каноническая раскладка): возвращает таблицу экспорта, живёт в своей среде (`__index = _G`), получает `on_load` / `on_unload`. **X-Ray namespace только если имя есть в манифесте раскладки** (§1.1) | `LuaApi::load_module_vfs("name", "scripts/<name>/main.lua")`, `reload_module_vfs`, `unload_module`; также `require("<name>")`; для имени из манифеста — ленивое чтение глобальной `<name>`, `LuaApi::load_script_namespace` |
| `scripts/<group>/<name>/main.lua` | вложенный GWE-модуль; так же лежат папки-библиотеки GW (`gw_ui/kit`, `gw_faction_editor/*`), которые возвращают таблицу | `require("<group>.<name>")` (точка = разделитель каталогов) — как в xray-16 `gw_vfs_require_loader`, без namespace-обёртки |
| `scripts/<name>.script` | X-Ray namespace: плоское пространство имён GW (569 файлов эталона) | лениво по первому обращению к глобальной `<name>` (как `script_engine.cpp:1205-1233`), либо `LuaApi::load_script_namespace("name")` |
| `scripts/<name>.lua` | то же самое в `.lua` | так же |
| `scripts/<group>/<name>.script` / `.lua` | X-Ray namespace во вложенной папке (`gw_ui/kit.script`, `gw_faction_editor/*`) | `require("scripts.gw_ui.kit")` или `require("gw_ui.kit")` — как в xray-16 (`script_engine.cpp:68-147`) |
| `scripts/_g.script` | глобальное пространство имён X-Ray (грузится **в `_G`**, без таблицы-namespace) | `XrayCompat { global_script: Some("_g") }` при `LuaApi::open` (`LuaApi::load_global_script("_g")` вручную) |
| `scripts/gwe_layout.txt` | манифест раскладки (необязательный): `global <name>` / `namespace <name>`, `#` — комментарий | читается через `ScriptFs` при первой классификации; сброс кэша — `LuaApi::invalidate_script_cache()` / `LuaHost::invalidate_script_cache()`; подробности — §1.1 |

`scripts/<name>/main.lua` **без записи в манифесте** не считается X-Ray namespace:
ленивое чтение глобальной `<name>` его не подхватывает (иначе снятый с загрузки
GWE-модуль «воскресал» бы при первом чтении глобальной), и fallback «любой
`main.lua` — namespace» намеренно отсутствует. Такие модули грузятся только
явно — `require` или `load_module_vfs`.

### 1.1. Манифест раскладки `scripts/gwe_layout.txt` (мигрированное дерево GW, план 54 X1)

Эталон GW хранит 569 скриптов плоско (`scripts/<name>.script`, из них 35 во
вложенных папках), а перенесённое дерево на `D:\Games\GlobalWarRust` — как
`scripts/<name>/main.lua` (побайтно те же файлы) плюс демо-модули GWE
(`gwe_demo`, `hud_demo`, ...). Чтобы не путать `<name>/main.lua`-модуль с
X-Ray-скриптом, в корне скриптов лежит **явный индекс вида записи**:

```
# scripts/gwe_layout.txt (UTF-8, '#' — комментарий до конца строки)
global _g                  # глобальный namespace X-Ray (грузится в _G)
namespace utils            # namespace: таблица __index=_G, глобал utils
namespace gw_ui/kit        # вложенный скрипт (папка-библиотека, грузится require)
```

* **Без манифеста** — прежнее поведение: плоские `scripts/<name>.script` /
  `.lua` автоматически считаются namespace/global, `scripts/<name>/main.lua`
  — GWE-модуль.
* **С манифестом** имя из строки `global`/`namespace` получает путь
  `scripts/<name>/main.lua` (затем плоские `scripts/<name>.script`/`.lua` как
  запасной вариант для недоперенесённого дерева). Остальные имена — как без
  манифеста; демо-модули GWE в манифест не входят.
* **Семантика** имени из манифеста — как у X-Ray-скрипта: `namespace` — новая
  таблица с `__index = _G`, публикуется глобалом до выполнения тела, затем
  `<name>_initialize` и хук шима `__gwe_xray_on_namespace`; `global` — тело
  выполняется прямо в `_G` без таблицы-namespace. Явные вызовы проверяют вид:
  `load_script_namespace` на `global`-имени (`_g`) и `load_global_script` на
  `namespace`-имени возвращают ошибку с текстом «classified as global/namespace
  in scripts/gwe_layout.txt».
* **`require`**: для корневого имени из манифеста (`utils`, `data`) возвращается
  таблица-namespace, а если скрипт что-то вернул (`return { ... }`) — это
  значение (так грузятся data-модули GW: `require("scripts.gw_keybinding_data").keys`,
  `require("scripts.gw_options_engine_rows")`; namespace-таблица при этом тоже
  создаётся, публикуется и инициализируется). `require("_g")` отвечает `_G`.
  Псевдонимы (`scripts.utils`, `scripts/gw_ui/kit`, `gw_ui/kit`, `gw_ui.kit`)
  сводятся к одному каноническому ключу до классификации и кэширования.
  Вложенные имена с `/` (`gw_ui/kit`, `gw_faction_editor/actions`) — обычные
  модули-папки (их находит `package.path`, как `gw_vfs_require_loader` в
  xray-16), не namespace; обычные GWE-модули без записи в манифесте не
  меняются.
* **Диагностика**: отсутствие манифеста — норма (не ошибка). Нечитаемый
  существующий манифест, строка без имени, неизвестный вид (не `global` /
  `namespace`), недопустимое имя, `global` с `/` и дубликат (остаётся первая
  запись) пишутся в лог (`gwe_script`) и в `LuaApi::script_errors()` / `_g`
  `__gwe_script_errors()`; валидные строки при этом работают. Ошибка чтения
  найденного файла скрипта тоже отличается от «файла нет»: она попадает в
  диагностику и в состояние отказа, а не в негативный кэш.
* **Кэш и инвалидация**: состояния namespace (загружен / нет файла / ошибка) и
  разобранный манифест кэшируются на жизнь VM. После смены слоёв VFS
  (добавили/убрали скрипты или манифест) вызывайте
  `LuaApi::invalidate_script_cache()` (`LuaHost::invalidate_script_cache()`,
  из Lua — `__gwe_script_invalidate()`): кэш и негативный кэш сбрасываются, и
  следующее обращение перечитывает ФС; уже опубликованные глобалы остаются до
  следующей загрузки.
* **Генерация**: манифест создаёт инструмент миграции, который раскладывает
  `scripts/<name>.script` → `scripts/<name>/main.lua` (по строке на каждый
  перенесённый скрипт: `_g` — `global`, остальные — `namespace`; имя — путь
  относительно `gamedata/scripts` без `.script`; вложенные — через `/`). Для
  `D:\Games\GlobalWarRust\gamedata\scripts\gwe_layout.txt` он сгенерирован из
  эталона `GlobalWar/gamedata/scripts`: 569 записей (`global _g` + 568
  `namespace`), демо-модули (`gwe_demo`, `hud_demo`, ...) не перечислены.

### Регистрация и замена модуля

VM выполняет загрузку, замену или выгрузку GWE-модуля одной командой. Каждая
попытка получает новое поколение. Ошибка чтения, компиляции, тела модуля,
`on_load` или старого `on_unload` оставляет прежний экспорт, обработчики и их
порядок. После ошибки первой загрузки можно сразу повторить `load_module_vfs`.
Очередь событий выбирает обработчики во время доставки.

Владелец берётся из контекста VM и восстанавливается во вложенных вызовах.
Глобал `__gwe_module` нужен для совместимости. Его запись не меняет владельца.
При замене снимаются подписки `gwe.on`, `gwe.events`, RPC, хуки сохранения,
селекторы, обработчики диалогов, UI и шима X-Ray. Исходящие RPC и команды
подготовки публикуются после успеха. Хост симуляции получает команды через
`LuaApi::take_scoped_commands` и проверяет срок жизни модуля перед применением
команды и срабатыванием таймера. Выгрузка отзывает и повторяющиеся таймеры.

Граница отката охватывает регистрации. Не выполняйте в этих хуках запись
файлов, прямое изменение игрового мира или произвольных общих таблиц Lua.
Такие изменения не входят в транзакцию. Для обновления игровых данных
используйте команды или выполняйте изменения после успешной загрузки.

## 2. Загрузчик X-Ray namespace

При открытии VM с файловой системой скриптов (`LuaApi::open` всегда передаёт
`AssetFs`; вручную — `LuaEngine::spawn_vm_with_fs` / `spawn_host_with_fs`)
устанавливается:

* **нативы файловой системы** (`__gwe_script_fs_read/write/exists/writable/list/remove`,
  `__gwe_script_log_write`);
* **ленивый индекс `_G`**: метатаблица глобальной таблицы получает `__index`,
  который на чтение отсутствующего глобального имени `<name>` (обычный Lua
  идентификатор, не начинающийся с `__gwe`) ищет скрипт по манифесту раскладки
  (§1.1): для имени из `scripts/gwe_layout.txt` — `scripts/<name>/main.lua`
  (затем плоские файлы как запасной вариант), для остальных — только плоские
  `scripts/<name>.script`, затем `scripts/<name>.lua`. Найденный файл
  компилируется с именем чанка `@<путь>` (в ошибках — путь и строка файла) и
  выполняется в новой таблице-namespace; `global`-имя (`_g`) выполняется прямо
  в `_G` без таблицы-namespace;
* **таблица-namespace** создаётся с `__index = _G` (аналог `file_header`
  xray-16, `script_engine.cpp:150-168`) и **до** выполнения тела пишется в
  `_G[<name>]` — поэтому `db.OnlineStalkers` внутри `db.script` разрешается через
  `_G` в саму таблицу, а `function add_obj()` попадает в namespace, не в `_G`;
* после тела, если в таблице есть функция `<name>_initialize`, она вызывается без
  аргументов (как `CScriptEngine::load_file`, `script_engine.cpp:1188-1203`);
* затем вызывается хук шима `__gwe_xray_on_namespace(name, table)` (если шим
  установлен) — через него `db.actor` получает прокси актора;
* **кэш**: состояния namespace — «загружается» / «загружен» / «нет файла» /
  «ошибка» — и разобранный манифест живут на жизнь VM. Повторное чтение
  загруженного namespace ничего не делает; отсутствующее имя запоминается как
  отсутствующее (одна проверка ФС на имя); ошибка чтения существующего файла
  отличается от отсутствия и тоже запоминается как отказ. После смены слоёв VFS
  кэш сбрасывает `LuaApi::invalidate_script_cache()` / `LuaHost::invalidate_script_cache()`
  (`__gwe_script_invalidate()` из Lua) — иначе ни новый файл, ни новая строка
  манифеста не подхватятся;
* **ошибки**: ленивая загрузка никогда не роняет вызывающий код — как X-Ray
  `auto_load` (`script_engine.cpp:985-997`), она возвращает `nil`, пишет
  `log::warn!` и складывает текст ошибки (со стеком Lua) в
  `LuaApi::script_errors()`. Туда же попадают диагностика манифеста (строка без
  имени, неизвестный вид, недопустимое имя, дубликат, нечитаемый существующий
  манифест) и ошибки чтения файлов скриптов. Явные вызовы
  (`LuaApi::load_script_namespace`, `load_global_script`, `require`) возвращают
  ошибку вызывающему Rust-коду: `ScriptError::Runtime { message, traceback }` с
  Lua traceback; `load_script_namespace` на `global`-имени и `load_global_script`
  на `namespace`-имени — ошибка про вид записи в манифесте.

Для `Trusted` в `_G` ставится тот же индекс; для `Strict` загрузчик не
устанавливается вообще (см. §5).

## 3. `require`, `package`, `dofile`, `loadfile`

`Standard` (и `Trusted` — см. §5) получает таблицу `package` и глобальный
`require`:

* `package.path` по умолчанию:
  `scripts/?/main.lua;scripts/?.lua;scripts/?.script;?/main.lua;?.lua;?.script`
  (`?` заменяется на имя модуля с точками вместо `/`). Шаблоны с префиксом
  `scripts/` обслуживают `require("<name>")`, шаблоны без префикса —
  X-Ray-стиль `require("scripts.gw_ui.kit")` → `scripts/gw_ui/kit.script`.
  `package.path` можно менять из Lua; любой путь всё равно проходит через VFS,
  поэтому `..`, абсолютные пути и диски недостижимы (`not found`, без выхода на
  реальную ФС);
* `package.loaded` — кэш значений модулей; модуль без `return` кэшируется как
  `true`;
* `package.preload[name] = function(name) ... end` — проверяется до файлов;
* **имена из манифеста раскладки** (§1.1, `scripts/gwe_layout.txt`) грузятся с
  семантикой X-Ray до поиска по `package.path`: корневое `namespace`-имя
  (`require("utils")`, `require("scripts.utils")` — псевдонимы сводятся к одному
  ключу) возвращает свою таблицу-namespace, а если скрипт вернул значение
  (`return { ... }`, data-модули GW) — это значение; `global`-имя (`_g`) — `_G`.
  Вложенные имена с `/` (`gw_ui/kit`, `scripts.gw_ui.kit`) и модули без записи в
  манифесте идут обычным путём `package.path` (папки-библиотеки возвращают свою
  таблицу, как `gw_vfs_require_loader` в xray-16);
* **циклическая загрузка** — понятная ошибка
  `require: circular dependency while loading module '<name>'` (после ошибки
  загрузчик не «залипает»: следующая загрузка работает);
* **модуль не найден** — `module '<name>' not found:` + список проверенных путей;
* синтаксическая ошибка модуля — `error loading module '<name>' from '<path>':`
  с текстом компилятора;
* чанк модуля выполняется в глобальной среде и отдаёт значение через `return`
  (как `gw_vfs_require_loader` xray-16: без namespace-обёртки);
* `package.loaders` / `package.searchers` — пустая таблица (наш `require` не
  использует список искателей); `package.config` — стандартный;
* `package.preload` заполняется шимом (`lua_extensions`, `marshal` — см. §6).

`dofile(path)` читает файл через VFS, компилирует и выполняет; ошибки
(нет файла, синтаксис, рантайм) поднимаются как ошибки Lua.

`loadfile(path[, mode, env])` читает файл через VFS и возвращает функцию или
`nil, сообщение` (нет файла / ошибка компиляции); `env` ставится через
`setfenv`. `path == nil` (чтение stdin) не поддерживается — `nil, сообщение`.
Глобальные `load` и `loadstring` остаются стандартными.

## 4. `io`

`Standard` получает собственную реализацию `io` поверх VFS (не stdlib `io`):

| Поддержано | Примечания |
|---|---|
| `io.open(path[, mode])` | `r`, `rb`, `w`, `wb`, `a`, `ab`, `r+`, `w+`, `a+`; ошибка открытия — `nil, сообщение` |
| `file:read(...)` | `"*a"`/`"a"`, `"*l"`/`"l"`, `"*L"`/`"L"`, `"*n"`/`"n"`, число байт `N` |
| `file:write(...)`, `file:flush()`, `file:close()`, `file:seek([whence[, offset]])` | `seek` возвращает 0-базовую позицию; `flush`/`close` пишут файл в VFS |
| `file:lines(...)`, `io.lines([path])` | `io.lines(path)` закрывает файл на EOF |
| `io.input` / `io.output` / `io.read` / `io.write` / `io.flush` / `io.close` | файл или путь; `io.read`/`io.write` идут через файлы по умолчанию |
| `io.stdout` / `io.stderr` / `io.stdin` | запись в `stdout`/`stderr` уходит в лог (`gwe_script`), `io.stdin:read` всегда `nil` (EOF) |
| `io.type(f)` | `"file"` / `"closed file"` / `nil` |
| `io.exists(path)` | расширение GWE: есть ли файл в VFS |

Ограничения и лимиты:

* чтение — только VFS (`gamedata/...`, а также записанные ранее `appdata/...`);
* запись — только в `appdata/...` (`<game root>/appdata`, X-Ray `$app_data_root$`).
  `io.open("scripts/x.lua", "w")` возвращает `nil, "... writes are not allowed
  here (only the appdata area is writable)"` и ничего не создаёт. Каталог записи
  задаётся `LuaApiConfig::with_script_write_dir(path)`; по умолчанию — `<game
  root>/appdata`, если он есть, иначе запись запрещена; `without_script_writes()`
  отключает запись явно (чтение остаётся);
* лимиты: **4 MiB** на файл (`MAX_WRITE_FILE_BYTES`) и **16 MiB** суммарно на
  жизнь VM (`MAX_WRITE_TOTAL_BYTES`); превышение — ошибка при `flush`/`close`
  (`nil, сообщение`), файл не появляется;
* `io.popen` и `io.tmpfile` — `nil, сообщение` (процессы не запускаются,
  временного каталога нет);
* `os` не расширяется: в `Standard` по-прежнему нет `os.execute` / `os.remove` /
  `os.rename` / `os.tmpname` / `os.exit`.

## 5. Песочницы и безопасность

| Уровень | `package`/`require`/`dofile`/`loadfile` | `io` | Ленивые `.script`-глобалы | Что изменилось |
|---|---|---|---|---|
| `Trusted` | stdlib + VFS-искатель в `package.loaders` (позиция 2) | stdlib (реальная ФС) | да | Добавлен VFS-искатель и ленивый индекс `_G`; поведение stdlib не меняется |
| `Standard` (по умолчанию) | **VFS-версии** (`package` / `require` / `dofile` / `loadfile`) | **VFS-версия** (`io`) | да | Раньше было `nil` — теперь доступны, но только внутри VFS (см. §3–§4) |
| `Strict` | нет (`nil`) | нет | нет | Без изменений: загрузчик не устанавливается даже при переданной ФС; `load_script_namespace` возвращает ошибку «script loader is not configured» |

Песочница задаётся `LuaApiConfig::with_sandbox` (по умолчанию `Standard`),
лимиты и бюджеты (`VmLimits`) — `with_limits`, как и раньше. VM без файловой
системы скриптов (`LuaEngine::spawn_vm`) сохраняет прежнее поведение: в
`Standard` `io`, `package`, `dofile`, `loadfile` отсутствуют.

Безопасность путей целиком на стороне VFS: `AssetRoot::normalize` отвергает `..`,
NUL, префиксы дисков; `AssetFs` пишет только в `appdata/...` (нормализованный
путь + проверка префикса) и не следует символическим ссылкам (не проверяются —
не кладите симлинки в `appdata`).

## 6. X-Ray шим (`XrayCompat`)

Включается `LuaApiConfig::with_xray_compat(XrayCompat::enabled())`
(`shim: true`, `global_script: Some("_g")`). Шим — Lua-пределюда поверх `gwe.*`
(`crates/gwe-lua-api/src/xray_compat.rs`), ставится последней (оборачивает
`class` из `gwe.classes`).

### Движковые имена

| Имя | Реализация |
|---|---|
| `log`, `log1`, `error_log`, `flush`, `flush1`, `print_stack`, `prefetch`, `verify_if_thread_is_running`, `callstack` | `gwe.log` / no-op |
| `command_line()` | строка из `XrayCompat::command_line` (по умолчанию `""`; `_g.script` читает из неё `-logs`, `-dbg`, `-dbgdev`, `-fatal`, `-npc_update_profile`, ...) |
| `get_path_separator()`, `get_platform()`, `editor()` | `"\\"`/`"/"`, `"windows"`/`"linux"` (по `jit.os`), `false` |
| `time_global()`, `time_global_async()` | монотонные миллисекунды от первого открытия VM в процессе (`__gwe_xray_time_ms`, `OnceLock<Instant>`) — не `gwe.time()` и не игровое время |
| `lua_error(msg)` | `error(msg, 0)` |
| `game.translate_string(id)` | `gwe.loc(id)` |
| `game.time()`, `game.get_game_time()`, `game.CTime()` | `0` и заглушка `CTime` с нулями: игрового времени в Lua API ещё нет (W2), с `time_global()` намеренно не смешивается |
| `get_console():execute(cmd)` | `gwe.cvars.set(name, value)` для `"name value"`, иначе строка в лог |
| `class "name"(base)` | класс `gwe.classes` + размещение в таблице текущего namespace (`this.<name>`, как luabind ищет `local this` в xray-16) + вызываемость `cls(...)`: создаёт экземпляр и вызывает `__init(self, ...)` |
| `device()` | `{ time_global = time_global, precalc_time }` |
| `vector`, `Vector`, `Entity`, `class(parent)` | из адаптера (`gwe-script-lua`) — без изменений |
| `alife()` | таблица с явным списком методов (`object`, `actor`, `release`, `create`, `level_name`, `level_id`, `objects`), все отвечают `nil` |
| `get_hud()`, `game_graph()`, `patrol()`, `get_story_object(_id)`, `get_story_object_id(_id)` | `nil` |
| `getFS()`, `FS`, `lfs`, `bit_or`/`bit_and`/`bit_xor`/`bit_not` | настоящий VFS-фасад (`crates/gwe-lua-api/src/{xray_vfs,xray_fs_lua}.rs`): `update_path`, `exist`, `physical_path`, `file_copy`, `file_delete`, `file_list_open(_ex)`, `path_exist`, `rescan_path`; `FS` — таблица перечислений (`FS_ListFiles = 1`, `FS_ListFolders = 2`, `FS_ClampExt = 4`, `FS_RootOnly = 8`, `FS_sort_*`); `lfs` — мини-VFS (`dir`/`attributes`/`currentdir`/`mkdir`/`touch`/`remove`/`rmdir`); подробно — §6.2 |
| `system_ini()`, `ini_file`, `game_ini()`, `openxray_ini()`, `create_ini_file`, `reload_system_ini()`, `reload_faction_editor_config()` | настоящее чтение и запись LTX (`crates/gwe-lua-api/src/{xray_ini,xray_ini_lua}.rs`): `gwe-assets` `LtxEditor`/`LtxDocument` (с `#include` и `[section]:base`), запись построчная, цели — `gamedata/configs` (по умолчанию, как GW) / `appdata` / оба (`XrayCompat::ini_save_mode`); подробно — §6.2 |
| `gwe.configs.*` | фасад над тем же хранилищем: `system`/`open`/`from_string`/`read`/`section`/`sections`/`write`/`save`/`invalidate` (`docs/lua_api.md`) |
| `sound_object` | вызываемая заглушка-класс: флаги `s2d = 0`, `s3d = 1`, `looped = 2`; экземпляр (`sound_object(path)`) отвечает на `play` / `play_at_pos` / `play_no_feedback` (`false`), `stop`, `playing` (`false`), `length` (`0`), `volume` / `set_volume` / `set_position` / `set_frequency` / `set_looped` / `attach_tail`; звука нет (W2: `gwe.audio.*`) |
| `level.*` | `level.name()`, `level.get_time_hours/minutes/days` — настоящие (`gwe.level.*`; игрового времени в Lua API ещё нет, `get_time_*` отвечают `0`); остальных полей нет (`nil`), поэтому guard-паттерны GW (`if level.get_target_obj then`, `if level.evolution_end then`) остаются ложными |
| `db` | фасад (план 50 §3.5, гибрид C+D; `crates/gwe-lua-api/src/{db_compat,db_lua_a,db_lua_b}.rs`): `db.storage` — таблица-прокси (работает `pairs`), записи — прокси с backing-таблицей (модель GW `npc_storage_bridge.script`), поля белого списка зеркалируются в Rust (`gwe.script.*`); `db.actor` — прокси-таблица (не userdata), `db.add_actor` её не затирает; `_gw_internal.npc_storage` (`keys`/`set`/`get`/`acquire`/`release`/`handle`/`push`); подробно — §6.1 |
| `db.actor` | прокси-таблица `__index`/`__newindex`: `id()`, `object()`, `name()`, `alive()`, `position()`, `level_vertex_id()`, `game_vertex_id()`, `money()`, `give_money()`, `has_info()` / `give_info_portion()` / `disable_info_portion()` (`gwe.dialogs.*`), `is_talking()`, `item_in_slot()`, `active_item()`, `active_slot()`, `activate_slot()`, `iterate_inventory()`, `transfer_item()`, `give_game_news()`, `clsid()`, `set_actor_position()`, `direction()`; свойства `health`/`power`/`radiation`/`bleeding`/`satiety`/`psy_health` с записью (зеркало + `gwe.actor` для `health`/`power`); динамические поля (`deimos_intensity`, `afterFirstUpdate`) — обычные поля таблицы; неизвестное поле — `nil`, вызов неизвестного метода — ошибка Lua (как в GW), без паники |
| `db` при отсутствии файла скрипта | `__gwe_xray_make_db()`: та же поверхность, что `scripts/db.script` — 31 поле (`storage`, `OnlineStalkers`, `offline_objects`, `used_level_vertex_ids`, `zone_by_name`, `actor_binder`, `spawned_vertex_by_id`, `sound`, `anomaly_by_name`, `campfire_table_by_smart_names`, `signal_light`, `camp_storage`, `heli`, `dynamic_ltx`, `goodwill`, `smart_terrain_by_id`, `heli_enemies`, `anim_obj_by_name`, `no_weap_zones`, `script_ids`, `level_doors`, `plastin`, `info_restr`, `story_object`, `story_by_id`, `cc_npc`, `cc_vrb`, `cc_icc`, `trader`, `gameover_credits_started`, `vehicle`; `campfire_by_name`/`actor_binder`/`vehicle` — `nil`) и 19 функций (`add_obj`/`del_obj`/`add_actor`/`del_actor`/`add_stalker`/`del_stalker`/`del_stalker_by_id`/`add_zone`/`del_zone`/`add_anomaly`/`del_anomaly`/`add_heli`/`del_heli`/`add_smart_terrain`/`del_smart_terrain`/`add_anim_obj`/`del_anim_obj`/`add_enemy`/`delete_enemy`). Если `scripts/db.script` есть — грузится настоящий (§6.1) |
| `utils.*` при отсутствии файла скрипта | заглушка через `__gwe_xray_stub_global(name)`; `clsid` — таблица, отдающая `nil` на любое имя (сравнения `obj:clsid() == clsid.script_stalker` ложны, ошибки индексации нет; настоящую таблицу хоста/скрипта шим не трогает) |

### Реестр колбэков (`axr_main`)

Шим подменяет глобальную таблицу `axr_main` (настоящий `axr_main.script` в W0 не
грузится — он тянет `xr_logic`, `xr_conditions`, `xr_effects`, шину событий):
`callback_set` / `callback_unset` / `make_callback` / `is_declared` /
`event_source` / `callback_exists` / `callback_count`.

Поэтому настоящие функции `_g.script` работают как в GW:
`RegisterScriptCallback(name, fn[, throttle_ms])` →
`axr_main.callback_set`, `UnregisterScriptCallback(name, fn)` →
`axr_main.callback_unset`, `SendScriptCallback(name, ...)` →
`axr_main.make_callback(name, ...)` (возвращает число успешных доставок). Поддерживаются
функции, объекты с методом имени события (вызывается с `self`: `obj[name](obj, ...)`) и
таблицы/userdata с полем `Call` (обёртка `function(...) return obj:Call(...) end`); приоритет —
функция, затем метод события, затем `Call`. Ошибка слушателя изолирована (`pcall`) и не прерывает
остальных, считается в `axr_main.callback_errors(name)` (без имени — сумма); лог ошибок
троттлится (игровые события — по `gwe.tick()` раз в 60 тиков при тике > 0, UI-события
`on_key_press/release/hold`, `opt_menu_on_accepted` — по `time_global()` раз в 1000 мс).
`throttle_ms` — минимальный интервал между вызовами по `time_global()`.
Снимок списка берётся до рассылки, поэтому `Register/Unregister` внутри
обработчика безопасны; слушатель, отписанный во время рассылки, пропускается.

Объявленными (`axr_main.is_declared`) считаются имена движковых событий GW:
`actor_on_first_update`, `actor_on_update`, `actor_on_update_fast`,
`actor_on_update_slow`, `actor_on_net_destroy`, `actor_on_before_hit`,
`actor_on_hit_callback`, `actor_on_before_death`, `actor_on_item_use`,
`actor_on_item_take`, `actor_on_item_drop`, `actor_on_weapon_reload`,
`actor_on_weapon_jammed`, `actor_on_weapon_zoom_in`, `actor_on_weapon_zoom_out`,
`npc_on_update`, `npc_on_net_spawn`, `npc_on_hit_callback`,
`npc_on_death_callback`, `monster_on_death_callback`, `squad_on_update`,
`squad_on_npc_death`, `smart_terrain_on_update`, `on_game_load`, `on_game_save`,
`on_level_changing`, `on_key_press`, `on_key_release`, `on_key_hold`,
`opt_menu_on_accepted`, `save_state`, `load_state`, `on_save_objects_skipped`,
`sim_initialized`, `sim_on_activate`, `on_actor_critical_power`,
`on_actor_bleeding`, `on_actor_radiation`, `on_actor_weapon_jammed`.
Остальные имена из 97 реестра GW регистрируются и вызываются так же — список
влияет только на `is_declared` (и на то, зовёт ли `SendScriptCallback` одноимённую
функцию `axr_main`, которой в заглушке нет).

### `package.preload` шима

`lua_extensions` и `marshal` — в `gamedata/scripts` GW таких файлов нет, а
`_g.script:322-324` требует их при загрузке. Шим отдаёт их через
`package.preload` как «необязательные»: наш `require` возвращает для них `nil`
(без ошибки), поэтому `USE_MARSHAL` остаётся `false`, а сериализация — за
`gwe.save`.

`lfs` — мини-VFS на том же дереве (`xray_fs_lua.rs`, §6.2): `dir` (итератор + объект с `close`), `attributes(path[, name])` (`mode`/`size`/`modification`), `currentdir` → `"."`, `mkdir`/`touch`/`remove`/`rmdir` — только в `appdata/...` (`nil, сообщение` вне оверлея). `lua_extensions` в GW даёт ещё битовые функции `bit_or`/`bit_and`/`bit_xor`/`bit_not`/`bit_lshift`/`bit_rshift` — шим определяет их поверх LuaJIT `bit`, если их ещё нет.

`marshal` в W0 не эмулируется (`.scoc` и маршал-путь сейвов GW отключены): `require("marshal")` и `require("lua_extensions")` возвращают `nil` (обёртка `require` в шиме — загрузчик не видит `__gwe_optional_module`, объявленный позже его прелюдии), поэтому `_g.script:323-324` даёт `marshal = nil`, `USE_MARSHAL = false`, сериализация — `gwe.save`; собственный адаптер `gwe.save` под формат GW-сейвов появится в W5.

## 6.1. `db` — гибрид C+D: `db.storage`, зеркало полей, `db.actor`

Решение владельца (2026-12-26, план 50 §3.5/§9): данные скриптов — на сущности/в Rust-индексе,
`db` — тонкий метатабличный фасад. Единой глобальной таблицы-копии X-Ray нет; при выключенном
шиме (`XrayCompat::default()`) `db`, `gwe.script` и `_gw_internal` в VM не создаются вовсе
(нулевая цена). При включённом шиме таблицы строятся лениво: `db` — по первому обращению
(`__gwe_xray_make_db` или namespace `scripts/db.script`), `_gw_internal.npc_storage` — по первому
чтению `_gw_internal.npc_storage`, `db.storage[id]` — только при первом `db.storage[id] = {}`.

### Слои

| Что | Где живёт | Владелец |
|---|---|---|
| Запись `db.storage[id]` (таблицы `pstor`, `pstor_ctime`, `overrides`, `object`, …) | Lua: backing-таблица прокси (модель GW `npc_storage_bridge.script`); сама карта `db.storage` — **таблица-прокси** (`pairs(db.storage)` работает; `pairs(db.storage[id])` пуст, как в GW) | сущность/слот (id) |
| Индекс `id → запись`, обратная привязка `entity → id`, зеркало скаляров | Rust: `gwe-sim::script_store::ScriptStore` (`BTreeMap`, детерминированный порядок по id; `ScriptFields` на запись) | сущность |
| `db.actor` | Lua-прокси-таблица (одна на VM), делегирует в `gwe.actor` / `gwe.inventory` / `gwe.dialogs` и в объект, переданный `db.add_actor` | синглтон VM |
| `db.actor_binder` и малые реестры (`zone_by_name`, `heli`, `OnlineStalkers`, `goodwill`, …) | Lua-таблицы (как в GW); `OnlineStalkers`/`heli_enemies` — массивы | модуль-писатель |
| Связь Lua ↔ Rust | `gwe-lua-api::script_store::ScriptStoreHost` (`ScriptStoreRef = Arc<dyn ScriptStoreHost>`), `LuaApiConfig::with_script_store(...)`; в `gwe-sim` реализация — `SharedScriptStore` | хост |

### Жизненный цикл записи

* `db.storage[id] = {}` создаёт запись. Чтение существующей записи Rust
  привязывает к ней прокси без очистки сохранённых полей. Замена живой записи
  новой таблицей меняет поколение. Запись через старую ссылку игнорируется.
* `db.add_obj(obj)` — обёртка гарантирует запись `db.storage[id]` (создаёт `{}` при отсутствии)
  и вызывает настоящий `db.script:add_obj`; `db.del_obj(obj)` → `npc_storage_bridge.release` →
  `_gw_internal.npc_storage.release(id)` → `store_release` + удаление `db.storage[id]`;
* `db.storage[id] = nil` сразу освобождает запись в Rust и Lua.
  `script_store_sync()` возвращает число таких освобождений с прошлой сверки
  и удаляет устаревшие представления Lua. Для обхода карты используйте
  `pairs(db.storage)` или `next(db.storage)`. Обход через `rawget` и запись
  через `rawset` не поддерживаются.
* `net_destroy`/удаление сущности: `ScriptStore::bind_entity(id, entity)` (`net_spawn`),
  `remove_entity(entity)` / `release_entity` (снимает запись и `db.storage[id]`),
  `release_missing(|entity| ...)` (чистка по отсутствующим сущностям);
* владелец/аддон: `ScriptStore::set_owner(id, Some(owner))` / `drop_owner(owner)` (чистка по
  владельцу при выгрузке); `gwe.script.store_clear()` / `ScriptStore::clear()` — новая игра/смена
  уровня; `_gw_internal.npc_storage.release(id)` — то же, что `db.del_obj`;
* `scripts/db.script` при загрузке: namespace-хук `__gwe_xray_db_on_namespace(table)` сохраняет
  настоящие поля и мутаторы `db.script`, ставит GWE-метатаблицу на `db.storage` (install/release),
  подменяет `db.actor_proxy` безопасным объектом (без `alife():actor().id`) и вешает на таблицу
  `db` метатаблицу, которая отдаёт `db.actor`-прокси и перехватывает присваивание `db.actor`
  (объект актора хранится рядом с прокси; `db.add_actor`/`db.del_actor` прокси не затирают).
  Таблица `db` и карта `storage` не пересоздаются; без файла `db.script` используется заглушка с
  той же поверхностью (§6). Порядок: шим → нативы `gwe.script.*` → `SHIM_PRELUDE` → `db`-прелюдия
  → `_g.script` → preload-namespace (`db` и др.).

### Зеркало полей (`MirrorField`, белый список)

Ключи повторяют зеркало GW-движка `xray-16/src/xrGame/addon_storage.cpp` (список
`_gw_internal.npc_storage.keys()`, который читает `npc_storage_bridge.script`), плюс витальные поля
`db.actor` и скалярные поля записи, которые реально пишут GW-скрипты. У каждого поля есть тип
(`MirrorKind`: `Bool`/`Int`/`Float`/`Str`) и значение по умолчанию (`MirrorField::default_value()`);
в хранилище кладётся фактически записанный скаляр (число принимается для `Int`/`Float`), чужие
типы и ключи вне списка отвергаются (`false`), запись при этом не создаётся.

* `db.actor`: `health` (Float, 1.0), `radiation` (0.0), `bleeding` (0.0), `power` (1.0),
  `satiety` (1.0), `psy_health` (1.0);
* поля записи: `active_scheme`, `active_section`, `section_logic`, `gulag_name` (Str),
  `stype`, `activation_time`, `enemy_id`, `death_by_id`, `victim_surrender`,
  `corpse_already_selected`, `wounded_already_selected`, `state_target`, `state_mgr_skip_until`,
  `monster_follow_lvid`, `monster_follow_gvid`, `monster_follow_squad`, `check_sleep`,
  `surge_timer`, `hitted_by`, `old_aim_time`, `registred_camp` (Int), `danger_flag`,
  `heli_enemy_flag`, `rx_dont_shoot`, `panicked`, `heli_dead`, `monster_kick`,
  `monster_enemy_release`, `show_health`, `need_sleep` (Bool), `script_combat_type`,
  `__update_lane`, `plugin_note`, `monster_follow_mode`, `ini_filename`, `debug_state` (Str),
  `monster_follow_x`, `monster_follow_y`, `monster_follow_z` (Float);
* подтаблицы схем (`db.storage[id].sub.field`): `meet.meet_set`, `meet.gtfo`,
  `meet.dtimer`, `meet.commander_threat`, `meet.commander_threat_active`,
  `meet.contact_distance`, `meet.use`, `meet.__last_update`; `danger.danger_time`,
  `danger.inertion`, `danger.type`, `danger.danger_result`, `danger.script_danger_result`,
  `danger.__danger_eval_expire`, `danger.__script_danger_eval_expire`,
  `danger.last_danger_type`, `danger.last_danger_time`, `danger.last_danger_object_id`,
  `danger.last_eval_time`, `danger.last_eval_result`, `danger.last_script_candidate`,
  `danger.last_script_danger_type`, `danger.last_script_danger_time`,
  `danger.last_script_danger_object_id`, `danger.last_script_eval_time`,
  `danger.last_script_eval_result`; `help_wounded.selected_id`,
  `help_wounded.help_wounded_enabled`, `help_wounded.scan_enabled`;
  `gather_items.selected_id`, `gather_items.items_enabled`, `gather_items.cstackprevent`;
  `corpse_detection.selected_corpse_id`, `corpse_detection.analse_mode`,
  `corpse_detection.enabled`, `corpse_detection.cstackprevent`;
  `kill_wounded.selected_id`, `kill_wounded.scan_enabled`, `kill_wounded.vertex_id`,
  `kill_wounded.timer`; `turn_on_campfire.selected_id`;
  `overrides.min_post_combat_time`, `overrides.max_post_combat_time`;
  `smartcover.cover_name`, `smartcover.loophole_name`; `combat.enabled`,
  `combat.script_combat_type`; `wounded.wound_state`, `wounded.wound_fight`,
  `wounded.wounded_set`, `wounded.not_for_help`, `wounded.enable_talk`,
  `wounded.__hp_gate`, `wounded.__psy_gate`; `rx_ff.__result`, `rx_ff.__enemy_id`;
  `post_combat_wait.timer`, `post_combat_wait.anim_active`; `abuse.abused_until`;
  `camper.radius`, `camper.locked`; `patrol.patrol_commander`;
  `animpoint.am_i_reached`, `animpoint.reach_distance`, `animpoint.point_x`,
  `animpoint.point_y`, `animpoint.point_z`, `animpoint.current_action`,
  `animpoint.point_gen`, `animpoint.started`; `facer.target_id`, `facer.check_time`,
  `facer.abtime`; `fight_from_cover.fight_from_point`; `script_danger.danger_time`,
  `script_danger.danger_inertion`, `script_danger.who_id`, `script_danger.pos_x`,
  `script_danger.pos_y`, `script_danger.pos_z`.

При чтении зеркальных полей `db.storage` источником служит Rust, включая
отсутствие значения. Для записи `SharedScriptStore` проверяет поколение записи
и эпоху восстановления под той же блокировкой, что и изменение поля. При
восстановлении секции 9 прокси привязываются заново. Поля вложенных таблиц
(например `meet.gtfo`) восстанавливаются вместе с простыми. Без секции 9
остаются значения `on_load`. Замена или удаление `st.meet` очищает зеркало
подтаблицы и отключает её старый прокси. `pairs(record)` пуст.
`empty_table(record)` из `_g.script` работает через `npc_storage_bridge.backing_of` (метатаблица
прокси хранит `backing`/`npc_storage_id`/`prefix`).

### `db.actor`

`db.actor` — таблица с метатаблицей (`__index`/`__newindex`), не userdata; `db.add_actor(obj)`
запоминает объект рядом с прокси и вызывает `add_obj(obj)` (настоящий `db.script:add_actor` или
заглушка), `db.del_actor()` снимает запись и очищает объект — прокси остаётся. Методы прокси:
`id`, `object`, `name`, `alive`, `position`, `level_vertex_id`, `game_vertex_id`, `money`,
`give_money`, `has_info`, `give_info_portion`, `disable_info_portion`, `is_talking`,
`item_in_slot`, `active_item`, `active_slot`, `activate_slot`, `iterate_inventory`,
`transfer_item`, `give_game_news`, `clsid`, `set_actor_position`, `direction` — с делегированием
объекту актора (если он есть) и фолбэками на `gwe.actor`/`gwe.inventory`/`gwe.dialogs`.
Свойства-витали: `health` (чтение — подтверждённое `gwe.actor.state().hp/max_hp`, не кеш;
запись `db.actor.health = v` — дельта X-Ray `ChangeHealth`: `+ v*max_hp` через
`gwe.actor.change_hp`, clamp 0..max_hp), `power` (то же для стамины через
`gwe.actor.change_stamina`), `radiation`/`bleeding` (0.0), `satiety`/`psy_health` (1.0) —
пока зеркало без clamp. Смена объекта актора (`db.actor = obj`, `add_actor`, `del_actor`)
очищает зеркало свойств. Динамические поля (`deimos_intensity`,
`afterFirstUpdate`) — обычные поля прокси. Неизвестное поле — `nil`; вызов неизвестного метода —
ошибка Lua `attempt to call a nil value` (как в GW), без паники VM.

### `_gw_internal.npc_storage`

Ленивый объект (создаётся при первом обращении): `keys()` — белый список; `set(id, key, value)` /
`get(id, key)` — зеркало (`nil` очищает); `acquire(id, backing)` — создать запись и запомнить
backing для `push`; `release(id)` — снять запись и `db.storage[id]`; `handle(id)` — `generation << 32 | id` или `nil`; `push(id, key, value)` — то же, что `__gwe_script_store_push`. Настоящий
`npc_storage_bridge.script` из GW работает поверх этого объекта без изменений.

### Тесты

* `crates/gwe-lua-api/tests/db_lua.rs` (6 тестов): выключенный шим (`db == nil`, `gwe.script == nil`,
  `_gw_internal == nil`), заглушка `db` (31 поле / 19 функций, `OnlineStalkers`, `pairs(db.storage)`,
  отсутствие хранилища), записи/`pairs`/зеркало/подтаблицы/`db.storage[id] = nil`/`del_obj`/
  `store_acquire`/`store_release`/`store_clear`/`_gw_internal.npc_storage`, зеркало в обе стороны
  (`field_set`/`field_get`/`script_store_push`/отказ чужих ключей и таблиц), `db.actor`
  (методы/свойства/динамические поля/неизвестные/`add_actor` без затирания), smoke на реальных
  `_g.script`/`utils.script`/`db.script`/`npc_storage_bridge.script` (`db.add_obj`/`db.storage`/
  `pairs`/`empty_table`/`db.add_actor`/`USE_MARSHAL == false`, `script_errors` пуст);
* `crates/gwe-sim/src/script_store/tests.rs` (5 unit): белый список/типы/дефолты, `ScriptFields`,
  детерминированный индекс и привязка к сущности/`release_missing`/`drop_owner`, снимок/восстановление
  (детерминизм, отказ битого payload без порчи), `ScriptStoreHost` у `SharedScriptStore`;
* `crates/gwe-sim/tests/script_store.rs` (2): полный белый список в `LuaApi` + `SharedScriptStore`
  (зеркало в обе стороны, `db.actor`, привязка/снятие сущности, `script_store_sync`, снимок),
  `LuaBridge` (`script_field_set`/`script_release`/`script_remove_entity`/`sync_script_store`,
  пустое хранилище — нулевая цена);
* `sim_snapshot.rs::script_store_section_roundtrips_mirror_fields`: аддитивная секция 9 `Script`
  в снапшоте `WorldSim` (поля и привязка к сущности восстанавливаются; Lua-записи — нет).

## 6.2. `ini_file`, `system_ini()`, `getFS()`, `lfs` (план 50 §4/§6.3/§10, W1)

Исходники: `crates/gwe-lua-api/src/xray_vfs.rs` (модель путей, чтение/запись/листинг/stat),
`xray_fs_lua.rs` (нативы `__gwe_fs_*` + прелюдия `FS_PRELUDE`: `getFS()`, `FS`, `lfs`, `bit_*`),
`xray_ini.rs` (хранилище `ini_file`, нативы `__gwe_ini_*`, диспетчер операций),
`xray_ini_lua.rs` (прелюдия `INI_PRELUDE`: класс `ini_file`, `system_ini()`, `gwe.configs.*`).
Тесты: `crates/gwe-lua-api/tests/xray_ini_lua.rs`.

### Пути

Виртуальные пути — как у ассетов: `/` или `\\`, относительно корня `gamedata`. Разрешение
(`XrayVfs::resolve`):

| Путь | Куда ведёт | Запись |
|---|---|---|
| `appdata/...`, `configs/appdata/...` | оверлей `<appdata>/...` (последнее — то, что собирает `ini_file_ex` из `update_path("$app_data_root$", name)` с префиксом `$game_config$`) | всегда оверлей |
| `configs/...`, `gamedata/configs/...`, голое имя GW (`system.ltx`, `misc/trade/x.ltx`) | `gamedata/configs` | по `XrayCompat::ini_save_mode` |
| `gamedata/...` вне `configs`, голое имя верхнего каталога `gamedata` (`scripts/...`, `levels/...`) | игровое дерево | только чтение |
| `$alias$` / `$alias$/rel` | таблица алиасов: `$game_config$` → `configs/`, `$game_data$` → корень, `$app_data_root$` → `appdata/`, `$game_saves$` → `appdata/saves/`, `$logs$`, `$game_sounds$`, `$game_textures$`, `$textures_ui$`, `$game_anims$`, `$game_scripts$`, `$game_meshes$`, `$game_levels$`, `$game_ai$`, `$game_spawns$` | по месту |

`..`, абсолютные пути (`/…`, `C:…`), NUL и пустое имя отклоняются (`AssetRoot::normalize`); неизвестный
`$alias$` — ошибка Lua (`unknown file system alias`). Голое имя, чей первый компонент совпадает с
каталогом `gamedata` (`scripts`, `levels`, …), считается конфигом, если файл есть в `configs` (GW:
`ini_file("scripts\\camp.ltx")` → `configs/scripts/camp.ltx`), иначе — файлом `gamedata` (GW:
`ini_file("$game_levels$", file)` → `levels/<file>`). Для листинга и `lfs` (`list`, `list_ex`, `stat`,
`isdir`) голое имя каталога `gamedata` всегда означает этот каталог (`lfs.dir("scripts")` —
`gamedata/scripts`, а не `configs/scripts`). `update_path(alias, rel)` возвращает **виртуальный** путь
(`$game_config$` + `""` → `configs/`, `$game_meshes$` + `actors` → `meshes/actors`); неизвестный алиас
склеивается буквально. Абсолютных путей ОС шим не отдаёт (их не понимает VFS `io`/`loadfile`).

### Чтение и запись LTX

Чтение — `LtxDocument::parse_with_root` (`gwe-assets`): `#include` резолвится относительно каталога
файла по игровому дереву, `[section]:base` раскрывается парсером. Запись — `LtxEditor`
(построчные правки: комментарии, выравнивание, `#include`, `[section]:base` и кодировка файла
сохраняются; CP1251/UTF-8 BOM/CRLF поддерживаются `gwe-assets`). Хэндл держит **два** представления:
`LtxEditor` (правки) и разобранный `LtxDocument` (чтение, пересобирается после каждой правки), поэтому
`r_string` видит и ключи из `#include`.

Семантика xray-16, которую шим сохраняет:

* `ini_file(path)` / `ini_file(alias, name)` — новый хэндл, **только чтение** (как `CInifile` с
  `ReadOnly = true`); `set_readonly(false)` разрешает правки, запись на чтение-only хэндле — ошибка Lua
  (`ltx document is read-only`, как `R_ASSERT(!eReadOnly)`). Разобранный документ общий из кэша по
  каноническому ключу (`configs/x.ltx`, `appdata/x.ltx`, `scripts/x.ltx`);
* отсутствующий файл — не ошибка: хэндл пустой, чтения дают `false`/`nil` (как пустой `CInifile`);
* существующий, но нечитаемый файл — ошибка Lua `cannot read '<путь>': …`: чтение, первая правка
  (`set_readonly(false)`/`w_string`) и `save`/`save_as` возвращают ошибку, а не пустой документ;
  `save_as` при ошибке чтения источника не трогает файл цели (прежние байты остаются);
* `system_ini()` — синглтон `system.ltx` (один и тот же Lua-объект на VM: `rawequal(system_ini(), system_ini())`,
  поэтому `ini_cache[ini]` из `_g.script` попадает); `game_ini()` / `openxray_ini()` — такие же
  синглтоны `game.ltx` / `openxray.ltx`; `reload_system_ini()` сбрасывает кэш и перечитывает файл,
  возвращая тот же объект; `reload_faction_editor_config()` сбрасывает кэш `faction_editor_config.ltx`
  и возвращает новый хэндл; `create_ini_file(text)` — документ в памяти (только чтение, `#include`
  относительно `$game_config$`, как в движке);
* класс `ini_file` — **таблица**: `function ini_file.r_string_ex(ini, s, k, def)` из `_g.script:2601-2658`
  дописывается в неё, экземпляры находят методы через `__index = ini_file` (как luabind-класс);
* чтение: `section_exist`, `line_exist`, `line_count`, `section_count`, `section_for_each(fn)`,
  `r_string` (кавычки сохраняются, как в движке), `r_string_wq` (снимает обрамляющие кавычки),
  `r_string_wb`, `r_float`, `r_s32`, `r_u32` (`atoi`-семантика: `12abc` → 12), `r_bool`
  (`on`/`yes`/`true`/`1`, как `isBool`), `r_vector` (`vector`), `r_color`, `r_line(section, i, "", "")`
  → `true, key, value` (индекс с 0; нет строки — `false, "", ""`), `fname()`; `r_clsid`/`r_token` — `nil`;
  на отсутствующем ключе `r_string`/`r_float`/`r_s32`/`r_u32`/`r_vector` возвращают `nil` (движок в
  этом месте падает), `r_bool` — `false`;
* запись: `w_string(section, key, value)` (4-й аргумент-комментарий игнорируется — движок его тоже
  игнорирует), `w_bool` (`on`/`off`), `w_float` (`%f`), `w_s32`/`w_u32`/`w_s16`/`w_u16`/`w_s8`/`w_u8`/
  `w_s64`/`w_u64` (`%d`), `w_vector`/`w_fvector3`/`w_fvector2`/`w_fvector4`, `w_color` (`r,g,b,a`),
  `remove_line`, `truncate` (весь документ), `truncate_section(section)` (расширение), `add_section(section)`
  (расширение), `set_readonly`, `is_readonly` (расширение), `save_at_end(bool)`, `set_override_names(bool)`;
* **пустой ключ** `w_string(section, "", value)` (визуалы редактора фракций, `state_config.script:171`)
  пишется как строка `value =` — та форма, что лежит в GW-конфигах на диске (`r_line` вернёт
  `key = value, value = ""`); пустое значение при пустом ключе — no-op;
* `save()` пишет по своему пути, `save_as(path)` — по указанному пути и **перепривязывает** хэндл
  (`fname()` меняется), `save_as_direct(path)` — прямо в конкретное дерево пути в обход режима
  (configs → `gamedata/configs`, appdata → оверлей); результат — `true` или `nil, сообщение`
  (плюс `WARNING` в лог через `gwe.log`);
* `save_at_end` и `set_override_names` — только флаги: C++-деструктора, который автосохраняет, нет,
  каждая запись идёт явным `save`/`save_as`/`save_as_direct` (GW и так ставит `save_at_end(false)`,
  `_g.script:2692`); `set_override_names` не нужен — writer всегда перезаписывает ключ;
* после сохранения запись кэша пути заменяется, поэтому любой хэндл и `ini_file(path)`, открытый
  позже, видит новое значение сразу; `reload()`/`reload_system_ini()`/`gwe.configs.invalidate(path|nil)`
  сбрасывают кэш разбора (нужно после правки файлов на диске вне Lua); `invalidate` снимает **только
  кэш разбора** — живые хэндлы сохраняют свои несохранённые правки (`owned`), поэтому
  `write → invalidate → save` пишет правки, а документ `create_ini_file` не теряется; `reload()`
  дополнительно сбрасывает правки самого хэндла;

### Куда пишется: `XrayCompat::ini_save_mode` (`LtxSaveMode`)

Решение владельца (план 50 §10 п.6-7): запись должна уметь и в `gamedata/configs` как в GW, и в
`appdata`-оверлей. Режим задаётся явно:

| Режим | `configs/...` пишется в | Кто использует |
|---|---|---|
| `LtxSaveMode::GamedataConfigs` (**по умолчанию**, как GW) | `<game root>/gamedata/configs/...` (`GamedataConfigsTarget`) | `XrayCompat::enabled()`; редактор фракций, опции, квиксейв-конфиги GW — `ini_file_ex:save()` → `save_as("configs/…")` |
| `LtxSaveMode::AppData` | `<appdata>/configs/...` (`AppDataTarget`) | сессия, которая не хочет трогать `gamedata` |
| `LtxSaveMode::Both` | в оба (`LtxSaveTarget`; сначала `gamedata/configs`, затем оверлей; путь обязан быть `configs/...`) | отладка/миграция |

`XrayCompat::with_ini_save_mode(mode)` (тип реэкспортирован как `gwe_lua_api::LtxSaveMode`).
`appdata/...` всегда пишется в оверлей (независимо от режима). Чтение всегда проверяет оверлей
первым, затем игровое дерево: запись в `gamedata/configs` видна сразу (у `AssetRoot` нет кэша), запись
в оверлей — тоже (оверлей перекрывает `gamedata`). `gamedata`-файлы вне `configs` — только чтение.
Цели — `gwe-assets` (`GamedataConfigsTarget`/`AppDataTarget`/`LtxSaveTarget`): атомарная запись
(временный файл + переименование), лимит 8 МиБ (`MAX_LTX_WRITE_BYTES`), проверка путей (нет `..`,
абсолютов, дисков, NUL, зарезервированных имён Windows; запись только под `<root>/gamedata/configs`).
Реальные `gamedata` и `appdata` эталонного корня GW тестами не пишутся — только временные копии.

### `getFS()` и `FS`

`getFS()` возвращает одну таблицу на VM:

| Метод | Поведение |
|---|---|
| `update_path(alias, rel)` | виртуальный путь (см. «Пути»); `rel` нормализуется (`\\` → `/`), пустой `rel` оставляет завершающий `/` |
| `exist(alias, name)` / `exist(path)` | `true` или **`nil`** (как указатель движка: GW проверяет `~= nil`); файл или каталог, оверлей или `gamedata` |
| `physical_path(alias, name)` | виртуальный путь файла или `""`, если файла нет (в GWE — не путь ОС) |
| `path_exist(alias)` | есть ли каталог алиаса |
| `file_copy(src, dst)` | копия байтов (чтение — оверлей → `gamedata`; запись — по режиму для `dst`); `true`/`false` + `WARNING` в лог |
| `file_delete(alias, name)` / `file_delete(path)` | удаляет копию в оверлее (если есть) и файл `gamedata/configs` (если режим не `AppData`); `true`, если что-то удалено |
| `file_list_open_ex(path, flags, mask)` | `FS_file_list_ex`: `Size()`, `GetAt(i)` → объект с `NameShort()`/`NameFull()`/`Size()`/`Modif()`/`ModifDigitOnly()`, `Sort()` (no-op); `flags` — `FS_ListFiles` (1), `FS_ListFolders` (2), `FS_ClampExt` (4), `FS_RootOnly` (8); `mask` — `*`/`?`, через запятую; без `FS_RootOnly` — рекурсивно, имена относительно каталога через `\\` |
| `file_list_open(alias, [folder,] flags)` | `FS_file_list`: `GetAt(i)` → строка, `Size()`; `nil`, если каталога нет |
| `rescan_path(alias)` | no-op (`AssetRoot` не кэширует) |
| `append_path(alias, path)` | не поддерживается: `WARNING` в лог |

Глобальная таблица `FS` (если её ещё нет) — перечисления `FS_ListFiles`/`FS_ListFolders`/`FS_ClampExt`/
`FS_RootOnly`, `FS_sort_*`, `FSType_*` и функции `update_path`/`exist`/`physical_path`/`file_copy`/
`file_delete`/`file_list_open(_ex)`/`append_path`/`rescan_path`. Каталоги в листинге — без
завершающего `/`.

### `lfs`

Мини-VFS на том же дереве (решение владельца, план 50 §10 п.1): `require("lfs")` и глобал `lfs`.
`lfs.dir(path)` → `итератор, объект` (итератор отдаёт `"."`, `".."` и имена; нет каталога — ошибка Lua
`'…': no such directory`); `lfs.attributes(path[, name])` → `{mode = "file"|"directory", size,
modification}` или только поле, `nil, сообщение` если нет; `lfs.currentdir()` → `"."`;
`lfs.mkdir`/`touch`/`remove`/`rmdir` — только в `appdata/...`, иначе `nil, сообщение` (`touch`
создаёт пустой файл или обновляет mtime; `rmdir` — только пустой каталог). `lfs.dir("scripts")` и
`lfs.attributes("scripts/_g.script")` смотрят в `gamedata/scripts` (см. «Пути»).

### `time_global_async()` и `level.get_time_*`

`time_global()` и `time_global_async()` — один и тот же монотонный счётчик миллисекунд от первого
открытия VM в процессе (`__gwe_xray_time_ms`, `OnceLock<Instant>`; решение владельца, план 50 §10 п.2),
без отдельного таймера и не игровое время. `level.get_time_hours/minutes/days` переадресуют в
`gwe.level.get_time_*`, которые отвечают `0`: игрового времени в Lua API ещё нет (W2).

### Ограничения

* абсолютные пути ОС не поддерживаются (только виртуальные пути VFS): файл пака локаций вне
  `gamedata` (`ini_file_ex` с абсолютным путём) прочитать/записать нельзя — ошибка `drive prefix`/
  `absolute paths are not allowed`; `physical_path` возвращает виртуальный путь;
* `save_at_end` не автосохраняет (только флаг), `r_clsid`/`r_token` — `nil`, `FS.Sort()` — no-op;
* `#include` в `LtxEditor` не раскрывается при записи: правка идёт в тот файл, где строка записана
  (включающий файл не меняется) — как в движке; `w_string` в секцию, пришедшую из `#include`, добавит
  ключ в файл хэндла (движок правит общий `CInifile` в памяти);
* `lfs` не умеет `symlinkattributes` (синоним `attributes`), `lfs.dir` держит список в памяти (файл,
  созданный во время обхода, не появится);
* `ini_file_ex` из `_g.script` работает как есть (его `save()` → `save_as(fname)`, где `fname` —
  `configs/...` или `configs/appdata/...` → оверлей); `gw_spawner`-хранилище `$app_data_root$`
  оказывается в `<appdata>/spawner.ltx`;
* хэндлы `ini_file` в LuaJIT не собираются GC (`__gc` для таблиц недоступен): шим держит до 4096
  хэндлов и вытесняет самые старые без правок (`owned`), поэтому «долгие» объекты (`utils.ini_cached`,
  `db.dynamic_ltx`) не страдают; число `ini_file(...)` в кадр лучше не гонять (`utils.ini_cached`).

## 7. Публичный API
`gwe-script-lua`:

```rust
pub trait ScriptFs: Send + Sync + 'static {
    fn read(&self, path: &str) -> Result<Vec<u8>, String>;
    fn exists(&self, path: &str) -> bool;
    fn write(&self, path: &str, data: &[u8]) -> Result<(), String>;
    fn append(&self, path: &str, data: &[u8]) -> Result<(), String>;
    fn writable(&self, path: &str) -> bool;
    fn list_dir(&self, path: &str) -> Result<Vec<String>, String>;
    fn remove(&self, path: &str) -> Result<(), String>;
}
pub struct MemoryFs;                       // тестовая ФС в памяти
impl LuaEngine {
    pub fn spawn_host_with_fs(&self, config: VmConfig, fs: Arc<dyn ScriptFs>) -> ScriptResult<Arc<LuaHost>>;
    pub fn spawn_vm_with_fs(&self, config: VmConfig, fs: Arc<dyn ScriptFs>) -> ScriptResult<Arc<dyn ScriptHost>>;
}
impl LuaHost {
    pub fn load_script_namespace(&self, name: &str) -> ScriptResult<()>;
    pub fn load_script_global(&self, name: &str) -> ScriptResult<()>;
    pub fn require_script(&self, name: &str) -> ScriptResult<()>;
    pub fn script_errors(&self) -> ScriptResult<Vec<String>>;
    pub fn invalidate_script_cache(&self) -> ScriptResult<()>;  // сброс кэша namespace/негативного/манифеста
}
```

`gwe-lua-api`:

```rust
pub struct AssetFs;                        // ScriptFs над AssetRoot + appdata
impl LuaApiConfig {
    pub fn with_level_name(self, name: impl Into<String>) -> Self;
    pub fn with_script_write_dir(self, dir: impl Into<PathBuf>) -> Self;
    pub fn without_script_writes(self) -> Self;
    pub fn with_xray_compat(self, compat: XrayCompat) -> Self;
    pub fn with_script_store(self, store: ScriptStoreRef) -> Self;  // Arc<dyn ScriptStoreHost>
}
pub struct XrayCompat { pub shim: bool, pub global_script: Option<String>, pub preload: Vec<String>,
                        pub actor_id: u32, pub command_line: String,
                        pub ini_save_mode: LtxSaveMode }  // default: GamedataConfigs (as GW)
impl XrayCompat {
    pub fn enabled() -> Self;              // shim + _g.script + GamedataConfigs
    pub fn with_command_line(self, s: impl Into<String>) -> Self;
    pub fn with_actor_id(self, id: u32) -> Self;
    pub fn with_preload<I: IntoIterator<Item = S>, S: Into<String>>(self, names: I) -> Self;
    pub fn with_global_script(self, name: Option<&str>) -> Self;
    pub fn with_ini_save_mode(self, mode: LtxSaveMode) -> Self;  // AppData | GamedataConfigs | Both
}
pub use gwe_assets::LtxSaveMode;  // re-exported by gwe-lua-api
impl LuaApi {
    pub fn load_script_namespace(&self, name: &str) -> Result<(), LuaApiError>;
    pub fn load_global_script(&self, name: &str) -> Result<(), LuaApiError>;
    pub fn require_script(&self, name: &str) -> Result<(), LuaApiError>;
    pub fn script_errors(&self) -> Result<Vec<String>, LuaApiError>;
    pub fn script_namespace_loaded(&self, name: &str) -> Result<bool, LuaApiError>;
    pub fn invalidate_script_cache(&self) -> Result<(), LuaApiError>;  // после смены слоёв VFS/манифеста
    pub fn set_level_name(&self, name: impl Into<String>);
    pub fn level_name(&self) -> String;
    pub fn script_store(&self) -> Option<&ScriptStoreRef>;
    pub fn script_store_push(&self, id: u32, key: &str, value: Option<&ScriptScalar>) -> Result<(), LuaApiError>;
    pub fn script_store_drop(&self, id: u32) -> Result<(), LuaApiError>;
    pub fn script_store_sync(&self) -> Result<usize, LuaApiError>;
}
pub enum ScriptScalar { Bool(bool), Int(i64), Float(f64), Str(String) }
pub trait ScriptStoreHost: Send + Sync + fmt::Debug {
    fn acquire(&self, id: u32) -> bool;
    fn release(&self, id: u32) -> bool;
    fn has(&self, id: u32) -> bool;
    fn ids(&self) -> Vec<u32>;
    fn count(&self) -> usize;
    fn handle(&self, id: u32) -> Option<u64>;
    fn proxy_token(&self, id: u32) -> Option<u64>;
    fn proxy_set(&self, id: u32, token: u64, key: &str, value: Option<ScriptScalar>) -> bool;
    fn proxy_release(&self, id: u32, token: u64) -> bool;
    fn checkpoint(&self) -> Option<Box<dyn FnOnce() + Send>>;
    fn set_field(&self, id: u32, key: &str, value: Option<ScriptScalar>) -> bool;
    fn get_field(&self, id: u32, key: &str) -> Option<ScriptScalar>;
    fn field_keys(&self) -> Vec<&'static str>;
    fn clear(&self) -> usize;
    fn entity(&self, id: u32) -> Option<u64>;
    fn release_entity(&self, entity: u64) -> Option<u32>;
}
pub type ScriptStoreRef = Arc<dyn ScriptStoreHost>;
```

Методы `proxy_token`, `proxy_set`, `proxy_release` и `checkpoint` имеют реализации
по умолчанию для существующих хостов. Если хост меняет записи из нескольких потоков,
проверку поколения и запись или освобождение нужно выполнять под одной блокировкой.
При восстановлении мира выдавайте новый токен даже для совпадающего сохранённого
дескриптора. Для отката изменений хосту нужно возвращать из `checkpoint` действие
восстановления. Пример обеих гарантий есть в `SharedScriptStore`.

`gwe-sim` (`crates/gwe-sim/src/script_store/`):

```rust
pub enum MirrorKind { Bool, Int, Float, Str }
pub struct MirrorField;                    // белый список: MirrorField::parse/key/kind/default_value/all, mirror_keys()
pub struct ScriptFields;                   // get/get_or_default/set/set_by_key/get_by_key/iter/clear
pub struct ScriptRecord { pub id: u32, pub generation: u32, pub entity: Option<EntityId>,
                          pub owner: Option<u64>, pub fields: ScriptFields }
pub struct ScriptStore;                    // acquire/release/has/ids/iter/bind_entity/unbind_entity/
                                           // entity_of/id_of_entity/remove_entity/release_missing/
                                           // set_owner/drop_owner/handle/set_field/get_field/clear/
                                           // snapshot/restore
pub struct SharedScriptStore;              // SharedScriptStore::new/with_store/lock/as_host/snapshot/restore;
                                           // impl ScriptStoreHost
```

`gwe-sim::lua_bridge::LuaBridge`: `pub script_store: SharedScriptStore`, `script_field_set(id, key, value)`,
`script_release(id)`, `script_remove_entity(entity)`, `sync_script_store()`; `LuaBridge::open` включает
X-Ray-шим (`shim: true`, без `_g.script`) и подключает хранилище. `WorldSim` пишет его в аддитивную
секцию 9 `Script` снапшота (только когда хранилище не пусто).

Из Lua: `gwe.level.name()`, `gwe.level.get_time_*` (пока `0`), `gwe.configs.*`, `gwe.script.*`, `db.*` (см. `docs/lua_api.md`, разделы «Загрузчик
скриптов и X-Ray-совместимость», «`gwe.script`», «`gwe.configs`» и §6.1–6.2 выше).

Пример запуска на эталонном корне GW:

```rust
let api = LuaApi::open(
    r"C:\Games\stalker\GW\GlobalWar",
    LuaApiConfig::new()
        .with_level_name("l01_escape")
        .with_xray_compat(XrayCompat::enabled().with_preload(["utils", "db"])),
)?;
// _g.script уже загружен в _G; utils/db — в namespace-таблицах.
let _ = api.eval("printf('hello from GW')")?;
```

## 8. Тесты

```
cargo test --offline -p gwe-script-lua -p gwe-lua-api
cargo test --offline -p gwe-sim
```

* `crates/gwe-script-lua/tests/loader.rs` (18 тестов): `require` для всех
  раскладок (включая `scripts.gw_ui.kit`), кэш `package.loaded`, `preload`,
  `package.path`, цикл, попытка побега, ленивые `.script`-глобалы + `<name>_initialize`
  (ровно один раз), ошибки ленивой и явной загрузки, `_g` в глобалы,
  `dofile`/`loadfile`/`load`/`loadstring`, `io` (чтение/запись/строки/seek/типы/
  лимиты), песочницы `Trusted`/`Standard`/`Strict` и VM без ФС; **манифест
  раскладки (§1.1)**: паритет двух временных деревьев (плоское и
  `<name>/main.lua` + манифест — одинаковые `_g`, `utils`, `db`, вложенная
  `gw_ui.kit`, `<name>_initialize`, вызовы между скриптами и счётчики
  исполнений), `main.lua` без записи в манифесте остаётся GWE-модулем (ленивое
  чтение глобала — `nil`, `require` — таблица экспорта), снятый модуль не
  воскресает после чтения глобала, `global`/`namespace` и их `require`/ошибки
  неверного вида, диагностика и ошибка чтения манифеста, сброс кэша
  (`invalidate_script_cache`) после добавления скрипта/строки манифеста.
* `crates/gwe-lua-api/tests/scripts_lua.rs` (8 тестов): `require` через
  `LuaApi`, ленивые namespace и `script_errors`, запись `io` только в
  `appdata` (и отключённая запись), `gwe.level.name()`, шим на фикстурах
  (`printf`, `time_global`, `vector`, `GetString`, `utils.*`, `db.actor:id()`,
  `level.name()`, колбэки, `class \"name\"`), манифест раскладки на `LuaApi`
  (`_g`/`utils`, `require` из манифеста и возврат таблицы data-скрипта,
  `invalidate_script_cache`), и **smoke на реальных скриптах GW**:
  эталон `C:\Games\stalker\GW\GlobalWar` (`_g.script`, `utils.script`,
  `db.script`; если корня нет — тест печатает `skip: ...` и возвращается, в
  отчёте считается пропущенным): загрузка без ошибок, `GAME_VERSION`,
  `utils.protect_addon_fn`, `db.add_obj` (доказывает, что загружены настоящие
  файлы), `printf`/`strformat`/`time_global`/`vector`/`db.actor:id()`/
  `RegisterScriptCallback` + `SendScriptCallback`/`level.name()`; и
  мигрированное дерево `D:\Games\GlobalWarRust` с `scripts/gwe_layout.txt`
  (569 записей, `global _g` + 568 `namespace`, демо-модули не в манифесте; если
  манифеста нет — `skip: ...` и ранний возврат): `_g`/`utils`/`db` из настоящих
  `<name>/main.lua`, ленивая загрузка `npc_storage_bridge` из `main.lua`,
  `require(\"scripts.gw_keybinding_data\")`/`require(\"scripts.gw_options_engine_rows\")`
  возвращают таблицы, `gwe_demo` остаётся модулем; тест печатает число реально
  исполненных файлов (`--nocapture`).
* `crates/gwe-lua-api/tests/db_lua.rs` (6 тестов) и `crates/gwe-sim/tests/script_store.rs` (2):
  `db`-фасад, зеркало, `db.actor`, `_gw_internal.npc_storage`, снимок/восстановление хранилища — §6.1.

* `crates/gwe-lua-api/tests/xray_ini_lua.rs` (13 тестов, §6.2): чтение `ini_file` (`#include`,
  `[section]:base`, типы, `r_line`, `section_for_each`, `_ex`-обёртки фрагментом `_g.script`,
  `ini_cache`); синглтон `system_ini()` + `reload_system_ini()` после правки файла на диске;
  запись в `gamedata/configs` (по умолчанию: комментарии/`#include`/`[section]:base` целы,
  `w_string`, пустой ключ, `remove_line`, `truncate`, `truncate_section`, `add_section`, новый файл,
  `save_as`, `save_as_direct`, чтение видит запись); режимы `AppData` (оверлей, `gamedata` не тронут,
  `save_as_direct` пишет `gamedata`, `appdata/...` и `configs/appdata/...` → оверлей) и `Both`;
  read-only по умолчанию, флаги `save_at_end`/`set_override_names`, `create_ini_file`, path-safety
  (`..`, `C:`, `$unknown$`, пустой путь, `save_as` за пределы); `getFS()` (`update_path` всех
  алиасов, `exist` → `true`/`nil`, `physical_path`, `file_copy`, `file_delete`,
  `file_list_open(_ex)`, `FS.*`, `bit_or`, `rescan_path`); `lfs` (`dir`/`attributes`/`mkdir`/`touch`/
  `remove`, ошибки вне `appdata`); `time_global_async` == `time_global`, `gwe.level.get_time_*` = 0;
  `gwe.configs.*`; **smoke на реальном корне GW** (только чтение): `system_ini()` с `#include`
  (`actor.class = S_ACTOR`), `r_float_ex`, `utils.ini_cached`, `ini_file_ex("axr_options.ltx", true)`
  (`r_line`, `collect_section`, `get_sections`, `r_value`), `file_list_open_ex`, `lfs.dir("scripts")`

## 9. Ограничения и что дальше (W1/W2)

Что осталось заглушкой (неизвестные поля — `nil`, чтобы guard-паттерны GW
`if level.get_target_obj then` / `if level.evolution_end then` оставались
ложными; где нужен вызов — явный список методов, отвечающий `nil`/`false`):

* `level.*`, кроме `name()` и `get_time_hours/minutes/days` (они отвечают `0` — игрового времени в Lua
  API ещё нет): полей `object_by_id`, `get_time_factor`, `vertex_id/vertex_position`, карта
  (`map_*_spot`), эффекторы, `ray_pick`, `present`, `show_weapon` нет (`nil`) — нужны движковые
  экспорты `gwe.level.*` (план 49 §5, W1/W2);
* `alife()` и `alife_object`-зависимости: `alife():object/actor/release/create/level_name/level_id/objects`
  отвечают `nil`; `gwe.alife.object(id)`, `spawn`, `release`, стори-ид,
  `game_graph()`, `patrol()` — W2–W4;
* `ini_file`/`system_ini()`/`getFS()`/`lfs` — сделаны в W1 (§6.2); остаток: абсолютные пути ОС
  (файл пака локаций вне `gamedata`) не поддерживаются, `save_at_end` не автосохраняет,
  `r_clsid`/`r_token` — `nil`, `getFS():append_path` не поддерживается;
* `sound_object` — no-op заглушка (звука из Lua нет до `gwe.audio.*`, W2);
* `game.time()` / `game.get_game_time()` / `game.CTime()` — стоят на `0`
  (игровое время — W2); `time_global()` — монотонные мс процесса, не игровое
  время и не `gwe.time()`;
* `db.storage`-записи (таблицы `pstor`/`pstor_ctime`/…) в сейв **не** пишутся: `marshal = nil`
  (`USE_MARSHAL = false`), старый путь `alife_storage_manager`/`.scoc` отключён; в снапшот `WorldSim`
  попадает только Rust-хранилище (индекс + зеркало, секция 9 `Script`), Lua-таблицы записей не
  сериализуются. Свой адаптер `gwe.save` (блоки `db.objects.<n>` с `pstor`/`pstor_ctime`) — W5;
* `pairs(db.storage[id])` пуст (как в GW): запись — прокси с backing-таблицей; перебирать нужно
  `pairs(db.storage)` или `npc_storage_bridge.backing_of(record)`; H2/MP-репликация `pstor` и
  перенос произвольных Lua-таблиц в сейв остаются отдельными задачами.
* `clsid` — заглушка с `nil`-полями (настоящие значения `script_clsid` движка — W1); `db.add_obj`
  не пополняет `db.OnlineStalkers` для сталкеров, пока `clsid.script_stalker` не задан;
* `get_hud()`, `CScriptXmlInit`, `relation_registry`, `device()` — W2–W3;
* `axr_main.script` целиком (шина `event_bus`, `xr_logic`) — W2–W4; до этого
  колбэки живут в Lua-реестре шима и не связаны с `gwe.events`;
* `lfs` — мини-VFS (§6.2): без `symlinkattributes` и без слежения за файлами, созданными во время
  обхода `lfs.dir`;
* `marshal` / `lua_extensions` — «необязательные» модули `package.preload`
  (`USE_MARSHAL = false`, `.scoc`/маршал-путь сейвов GW не эмулируется — свой
  адаптер `gwe.save` в W5);
* `utils.debug` молчит без `-logs`/`-dbgdev` в `command_line()` — это поведение
  самого `utils.script`; в тестах можно передать
  `XrayCompat::enabled().with_command_line("-logs")`;
* запись `io` — только `appdata/...`, лимиты 4/16 MiB (§4);
* `Trusted` использует настоящую ФС для `io`/`dofile`/`loadfile` (stdlib) —
  песочница `Trusted` по определению «всё».

Рекомендации на следующие волны:

1. **W1 (сделано)**: `ini_file` / `system_ini()` / `getFS()` / `lfs` / `gwe.configs.*` (§6.2);
   дальше — `gwe.level.*` (`object_by_id`, `vertex_*`, `present`), `gwe.time` (игровое время и
   `game.CTime`/`get_time_factor`), адаптер `native` для `gw_ui/*` и перенос `gw_faction_editor/*`.
2. **W2**: `gwe.alife.object(id)` / `spawn` / `release`; события движка →
   `SendScriptCallback` (связать Lua-реестр шима с `gwe.events`/шиной, чтобы
   `actor_on_first_update`, `on_game_load`, `save_state`/`load_state` приходили из
   движка); `actor`/`level` объектные прокси.
3. Перенос `axr_main.script` (шина + `event_bus`) — после появления событий
   движка; тогда заглушку `axr_main` можно отключать флагом
   (`XrayCompat` уже отделяет `shim` от `global_script`, добавьте `axr_main: bool`
   при необходимости).
4. Хранить список поддержанных имён колбэков в одном месте (`xray_compat.rs`,
   `declared`) и синхронизировать с `events_meta.json` при подключении шины.
