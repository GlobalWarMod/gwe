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
| `scripts/<name>/main.lua` | GWE-модуль (каноническая раскладка): возвращает таблицу экспорта, живёт в своей среде (`__index = _G`), получает `on_load` / `on_unload` | `LuaApi::load_module_vfs("name", "scripts/<name>/main.lua")`, `reload_module_vfs`, `unload_module`; также `require("<name>")` |
| `scripts/<group>/<name>/main.lua` | вложенный GWE-модуль | `require("<group>.<name>")` (точка = разделитель каталогов) |
| `scripts/<name>.script` | X-Ray namespace: плоское пространство имён GW (569 файлов) | лениво по первому обращению к глобальной `<name>` (как `script_engine.cpp:1205-1233`), либо `LuaApi::load_script_namespace("name")` |
| `scripts/<name>.lua` | то же самое в `.lua` | так же |
| `scripts/<group>/<name>.script` / `.lua` | X-Ray namespace во вложенной папке (`gw_ui/kit.script`, `gw_faction_editor/*`) | `require("scripts.gw_ui.kit")` или `require("gw_ui.kit")` — как в xray-16 (`script_engine.cpp:68-147`) |
| `scripts/_g.script` | глобальное пространство имён X-Ray (грузится **в `_G`**, без таблицы-namespace) | `XrayCompat { global_script: Some("_g") }` при `LuaApi::open` (`LuaApi::load_global_script("_g")` вручную) |

`scripts/<name>/main.lua` **не** считается X-Ray namespace: ленивое чтение
глобальной `<name>` его не подхватывает (иначе снятый с загрузки GWE-модуль
«воскресал» бы при первом чтении глобальной). Такие модули грузятся только
явно — `require` или `load_module_vfs`.

## 2. Загрузчик X-Ray namespace

При открытии VM с файловой системой скриптов (`LuaApi::open` всегда передаёт
`AssetFs`; вручную — `LuaEngine::spawn_vm_with_fs` / `spawn_host_with_fs`)
устанавливается:

* **нативы файловой системы** (`__gwe_script_fs_read/write/exists/writable/list/remove`,
  `__gwe_script_log_write`);
* **ленивый индекс `_G`**: метатаблица глобальной таблицы получает `__index`,
  который на чтение отсутствующего глобального имени `<name>` (обычный Lua
  идентификатор, не начинающийся с `__gwe`) ищет `scripts/<name>.script`, затем
  `scripts/<name>.lua`. Найденный файл компилируется с именем чанка
  `@scripts/<name>.script` (в ошибках — путь и строка файла) и выполняется в
  новой таблице-namespace;
* **таблица-namespace** создаётся с `__index = _G` (аналог `file_header`
  xray-16, `script_engine.cpp:150-168`) и **до** выполнения тела пишется в
  `_G[<name>]` — поэтому `db.OnlineStalkers` внутри `db.script` разрешается через
  `_G` в саму таблицу, а `function add_obj()` попадает в namespace, не в `_G`;
* после тела, если в таблице есть функция `<name>_initialize`, она вызывается без
  аргументов (как `CScriptEngine::load_file`, `script_engine.cpp:1188-1203`);
* затем вызывается хук шима `__gwe_xray_on_namespace(name, table)` (если шим
  установлен) — через него `db.actor` получает прокси актора;
* **кэш**: состояния namespace — «загружается» / «загружен» / «нет файла» /
  «ошибка». Повторное чтение загруженного namespace ничего не делает; отсутствующее
  имя запоминается как отсутствующее (одна проверка ФС на имя за жизнь VM);
* **ошибки**: ленивая загрузка никогда не роняет вызывающий код — как X-Ray
  `auto_load` (`script_engine.cpp:985-997`), она возвращает `nil`, пишет
  `log::warn!` и складывает текст ошибки (со стеком Lua) в
  `LuaApi::script_errors()`. Явные вызовы (`LuaApi::load_script_namespace`,
  `load_global_script`, `require`) возвращают ошибку вызывающему Rust-коду:
  `ScriptError::Runtime { message, traceback }` с Lua traceback.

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
| `getFS()` | минимальная заглушка: `update_path(alias, rel)` → `rel`, `exist()` → `false`, `file_list_open` / `file_list_open_ex` → `nil` |
| `system_ini()` | минимальная заглушка: `section_exist` / `line_exist` → `false`, `r_string` / `r_line` → `nil`, `r_bool` → `false`, `r_float` → `0` |
| `ini_file` | пустая таблица (в неё пишет `_g.script` свои `r_string_ex`/`r_bool_ex`/`r_float_ex`/`r_line_ex`); вызов `ini_file(path)` → `nil` + предупреждение |
| `sound_object` | вызываемая заглушка-класс: флаги `s2d = 0`, `s3d = 1`, `looped = 2`; экземпляр (`sound_object(path)`) отвечает на `play` / `play_at_pos` / `play_no_feedback` (`false`), `stop`, `playing` (`false`), `length` (`0`), `volume` / `set_volume` / `set_position` / `set_frequency` / `set_looped` / `attach_tail`; звука нет (W2: `gwe.audio.*`) |
| `level.*` | `level.name()` — настоящий (`gwe.level.name()`); остальных полей нет (`nil`), поэтому guard-паттерны GW (`if level.get_target_obj then`, `if level.evolution_end then`) остаются ложными |
| `db.actor` | прокси: `id()` (значение `XrayCompat::actor_id`), `name()`, `alive()`, `position()` (нулевой вектор), `level_vertex_id()`, `game_vertex_id()`, `money()` (`gwe.actor.state().money`), `has_info()` / `give_info_portion()` / `disable_info_portion()` (`gwe.dialogs.*`), `is_talking()`, `object()`, `iterate_inventory()`, `transfer_item()`, `active_item()`, `active_slot()`, `give_money()`, `give_game_news()`. `db.add_actor(obj)` из `db.script` заменяет прокси настоящим объектом актора (как в GW); хук шима ставит прокси только когда `db.actor` ещё `nil`. Зеркало `storage` в движке (`npc_storage_bridge` → `_gw_internal.npc_storage`) не заведено — W2 |
| `utils.*`, `db` при отсутствии файла скрипта | заглушки через `__gwe_xray_stub_global(name)`: `utils.debug/warn/error/debug_stack/addon_quiet_call/addon_protected_call/clamp`; `db = { actor, storage = {}, OnlineStalkers = {}, offline_objects = {} }`. Если `scripts/utils.script` / `scripts/db.script` есть в VFS — грузятся настоящие |

### Реестр колбэков (`axr_main`)

Шим подменяет глобальную таблицу `axr_main` (настоящий `axr_main.script` в W0 не
грузится — он тянет `xr_logic`, `xr_conditions`, `xr_effects`, шину событий):
`callback_set` / `callback_unset` / `make_callback` / `is_declared` /
`event_source` / `callback_exists` / `callback_count`.

Поэтому настоящие функции `_g.script` работают как в GW:
`RegisterScriptCallback(name, fn[, throttle_ms])` →
`axr_main.callback_set`, `UnregisterScriptCallback(name, fn)` →
`axr_main.callback_unset`, `SendScriptCallback(name, ...)` →
`axr_main.make_callback(name, ...)` (возвращает число доставок). Поддерживаются
функции, таблицы/userdata с полем `Call` (обёртка `function(...) return obj:Call(...) end`);
`throttle_ms` — минимальный интервал между вызовами по `time_global()`.
Снимок списка берётся до рассылки, поэтому `Register/Unregister` внутри
обработчика безопасны.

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

`lfs` — минимальная заглушка (`attributes` / `symlinkattributes` → `nil`, `dir` → пустой итератор, `currentdir` → `"."`, `mkdir` / `rmdir` / `remove` → `nil, сообщение`): X-Ray `lfs` тоже не регистрирует, GW зовёт его только в отладочном меню.

`marshal` в W0 не эмулируется (`.scoc` и маршал-путь сейвов GW отключены): `USE_MARSHAL = false`, сериализация — `gwe.save`; собственный адаптер `gwe.save` под формат GW-сейвов появится в W5.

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
}
pub struct XrayCompat { pub shim: bool, pub global_script: Option<String>, pub preload: Vec<String>,
                        pub actor_id: u32, pub command_line: String }
impl XrayCompat {
    pub fn enabled() -> Self;              // shim + _g.script
    pub fn with_command_line(self, s: impl Into<String>) -> Self;
    pub fn with_actor_id(self, id: u32) -> Self;
    pub fn with_preload<I: IntoIterator<Item = S>, S: Into<String>>(self, names: I) -> Self;
    pub fn with_global_script(self, name: Option<&str>) -> Self;
}
impl LuaApi {
    pub fn load_script_namespace(&self, name: &str) -> Result<(), LuaApiError>;
    pub fn load_global_script(&self, name: &str) -> Result<(), LuaApiError>;
    pub fn require_script(&self, name: &str) -> Result<(), LuaApiError>;
    pub fn script_errors(&self) -> Result<Vec<String>, LuaApiError>;
    pub fn script_namespace_loaded(&self, name: &str) -> Result<bool, LuaApiError>;
    pub fn set_level_name(&self, name: impl Into<String>);
    pub fn level_name(&self) -> String;
}
```

Из Lua: `gwe.level.name()` (см. `docs/lua_api.md`, раздел «Загрузчик скриптов и
X-Ray-совместимость»).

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
```

* `crates/gwe-script-lua/tests/loader.rs` (11 тестов): `require` для всех
  раскладок (включая `scripts.gw_ui.kit`), кэш `package.loaded`, `preload`,
  `package.path`, цикл, попытка побега, ленивые `.script`-глобалы + `<name>_initialize`
  (ровно один раз), ошибки ленивой и явной загрузки, `_g` в глобалы,
  `dofile`/`loadfile`/`load`/`loadstring`, `io` (чтение/запись/строки/seek/типы/
  лимиты), песочницы `Trusted`/`Standard`/`Strict` и VM без ФС.
* `crates/gwe-lua-api/tests/scripts_lua.rs` (6 тестов): `require` через
  `LuaApi`, ленивые namespace и `script_errors`, запись `io` только в
  `appdata` (и отключённая запись), `gwe.level.name()`, шим на фикстурах
  (`printf`, `time_global`, `vector`, `GetString`, `utils.*`, `db.actor:id()`,
  `level.name()`, колбэки, `class "name"`), и **smoke на реальных скриптах GW**
  (`_g.script`, `utils.script`, `db.script` из `C:\Games\stalker\GW\GlobalWar`;
  если корня нет — тест пропускается): загрузка без ошибок, `GAME_VERSION`,
  `utils.protect_addon_fn`, `db.add_obj` (доказывает, что загружены настоящие
  файлы), `printf`/`strformat`/`time_global`/`vector`/`db.actor:id()`/
  `RegisterScriptCallback` + `SendScriptCallback`/`level.name()`.

## 9. Ограничения и что дальше (W1/W2)

Что осталось заглушкой (неизвестные поля — `nil`, чтобы guard-паттерны GW
`if level.get_target_obj then` / `if level.evolution_end then` оставались
ложными; где нужен вызов — явный список методов, отвечающий `nil`/`false`):

* `level.*`, кроме `name()`: полей `object_by_id`, `get_time_hours/minutes/factor`,
  `vertex_id/vertex_position`, карта (`map_*_spot`), эффекторы, `ray_pick`,
  `present`, `show_weapon` нет (`nil`) — нужны движковые экспорты `gwe.level.*`
  (план 49 §5, W1/W2);
* `alife()` и `alife_object`-зависимости: `alife():object/actor/release/create/level_name/level_id/objects`
  отвечают `nil`; `gwe.alife.object(id)`, `spawn`, `release`, стори-ид,
  `game_graph()`, `patrol()` — W2–W4;
* `system_ini()` / `ini_file` (чтение и запись LTX из Lua) — `gwe.configs.*` (W1:
  редактор фракций);
* `getFS()`: `update_path(alias, rel)` → `rel`, `exist()` → `false`, листинга
  файлов нет — VFS-листинг в W1;
* `sound_object` — no-op заглушка (звука из Lua нет до `gwe.audio.*`, W2);
* `game.time()` / `game.get_game_time()` / `game.CTime()` — стоят на `0`
  (игровое время — W2); `time_global()` — монотонные мс процесса, не игровое
  время и не `gwe.time()`;
* `_gw_internal.npc_storage` (зеркало `db.storage` в движке для
  `npc_storage_bridge`) не заведено — присваивание `db.storage[id]` работает как
  обычная Lua-таблица;
* `get_hud()`, `CScriptXmlInit`, `relation_registry`, `device()` — W2–W3;
* `axr_main.script` целиком (шина `event_bus`, `xr_logic`) — W2–W4; до этого
  колбэки живут в Lua-реестре шима и не связаны с `gwe.events`;
* `lfs` — минимальная заглушка (`require("lfs")` возвращает таблицу, см. §6);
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

1. **W1**: `gwe.configs.*` (чтение секций/строк LTX и запись для
   `faction_editor_config.ltx`) → снять заглушки `system_ini()` / `ini_file`;
   загрузка `gw_ui/*` через `require("scripts.gw_ui.*")` (уже работает, нужен
   адаптер `native`) и `gw_faction_editor/*`; `gwe.level.*` (`name` уже есть,
   добавить `object_by_id`, `get_time_*`, `vertex_*`).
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
