# Аддоны и плагины GWE: этапы API-0 (фундамент) и API-1a (ядро)

Спека: `plans/45-addon-plugin-api.md` (этапы **API-0** и **API-1a** из §11.2). Этот документ
описывает, что уже есть в коде, как это проверяется и что остаётся на следующие этапы
(API-1b…API-6). Поведение существующих крейтов и приложения в API-0 **не менялось**; в
API-1a добавлены только аддитивные API в `gwe-assets`, `gwe-addon` и `gwe-tools`
(`gwe-addon` CLI). Интеграция в `gwe-app`/`gwe-headless`/`gwe-configs`/`gwe-render`/
`gwe-ui-xray` (API-1b) не выполнялась: новых зависимостей у этих крейтов нет.

## Состав API-0

| Крейт | Что даёт | Зависимости |
|---|---|---|
| `crates/gwe-registry` | `Owner`, `Order`, `Registry<K,T>`, `ListRegistry<T>`, `ProviderSlot<T>`, `PatchOp`/`PatchLayer`/`AtomTrace`, `EventBus`, `HookRegistry`, `Scope`/`ScopeHandle`, `RegistryHub`/`RegistryRef` | только `std` |
| `crates/gwe-addon` | `AddonId` (реэкспорт из `gwe-registry`), модель манифеста `addon.toml` schema 1, парсер + валидатор с диагностиками, JSON-схема; в API-1a — discovery/резолвер/профиль/`addon.lock`/патчи/пакет/`import-xray` | `gwe-registry`, `gwe-assets`, `toml` |
| `crates/gwe-plugin-sdk` | типы C ABI v1 (`#[repr(C)]`), генератор канонического `gwe_plugin_api.h`, каркас Rust SDK (`Plugin`, `InitCtx`, `SaveWriter`/`SaveReader`, `EventView`) | нет |

### `gwe-registry`

| Модуль | Содержимое |
|---|---|
| `ids` | `AddonId` (`[a-z0-9_]{1,64}`), `BuiltinId`, `Owner::{Base, Builtin, Addon, Unknown}`, `Order { order: i32, rank: u16, seq: u64 }`, `Ctx` (владелец + ранг + монотонный `seq`), `RegistryKey` |
| `registry` | `Registry<K,T>`: именованные записи с владельцем и порядком; `ConflictPolicy::{Deny, Override, WarnAndKeepFirst, WarnAndReplace}` (по умолчанию `Override`), запись конфликтов в `conflicts()`, `version()`, `remove_owner()`, `patch()` (с откатом при ошибке и `AtomTrace`) |
| `list` | `ListRegistry<T>`: упорядоченные вклады без ключа (вкладки ПДА, кнопки, виджеты, пассы); `remove`/`remove_owner` |
| `slot` | `ProviderSlot<T>`: один активный провайдер подсистемы (меню, HUD-тема, погода, пак); явный выбор `select()` или победитель с наибольшим `Order` |
| `patch` | `Value` (детерминированное дерево значений), `PatchOp::{Set, Merge, Append, Prepend, Remove, Replace}`, `Patch`, `PatchLayer` (порядок `(order, rank, seq)`, условия, транзакционный откат), `apply_layers`, `AtomTrace`, `PatchReport` |
| `events` | `EventBus`: типизированные события (`subscribe_typed`/`emit_typed`) и именованные (`declare` со схемой аргументов и `EventFlags`, `subscribe_named`, `emit_named`); порядок доставки `priority ↓ → rank ↓ → seq ↑`; `once`, `Cancel`/`Replace`, `catch_unwind`-изоляция, лимит вложенности 8 (`RecursionLimit`), быстрый путь при нуле подписчиков |
| `hooks` | `HookRegistry`: `Before`/`After`/`Around`/`Replace`, порядок `priority ↓ → rank ↓ → seq ↑`, `Replace`-конфликт фиксируется в `HookRun.conflicts`, паника изолируется и трактуется как «без хука» (аргументы/результат восстанавливаются), быстрый путь без хуков |
| `scope` | `Scope` + `ScopeHandle`: релиз в обратном порядке регистрации, идемпотентность, авто-релиз на `Drop`; `EventBus::subscription_handle`, `HookRegistry::hook_handle` |
| `hub` | `RegistryHub` — типизированные реестры по `TypeId`, `RegistryRef<T>` (дешёвая копия `Arc`, `read()`/`write()`); имена для `registry_list` |

Правила порядка (Q3): выше `Order` = позже применяется и побеждает — единообразно для
реестров, патчей и слотов. Равный `Order` в `Registry` детерминированно разрешается по строке
ключа.

### `gwe-addon` (манифест, API-0)

`addon.toml` (TOML, решение Q1), `schema = 1` обязателен; другое значение — понятная ошибка
`E_SCHEMA_VERSION`. Валидатор: `parse_manifest` / `parse_manifest_with(src, &ValidateOptions)`,
`Manifest::parse_str(src)`; результат — `ParseOutcome { manifest: Option<Manifest>, diagnostics }`.
Диагностика — `Diagnostic { severity, code, path, message }`; коды константами в
`gwe_addon::codes` (`E_*`, `W_*`). Неизвестные поля — предупреждение `W_UNKNOWN_FIELD` в
обычном режиме и ошибка `E_UNKNOWN_FIELD` в строгом (`ValidateOptions::strict`,
`--addon-strict`). Поля `trust` в манифесте нет (его назначает установщик/профиль, §9.1).

Секции манифеста (§3.1/§4.11/Приложение A):

| Секция | Ключи |
|---|---|
| `schema` | `1` |
| `[addon]` | `id`, `name`, `version`, `kind`, `description`, `authors`, `license`, `api_min` (обязателен при `[lua]`/`[plugin]`), `engine` (semver-диапазон), `sides`, `priority`, `save_compat`, `pack` (bool или таблица) |
| `[dependencies]` | `required`, `optional`, `conflicts`, `load_after`, `load_before`, `provides` |
| `[[content]]` | `path` (по умолчанию `content`), `priority`, `private`, `exclude` |
| `[lua]` | `entry`, `modules`, `[[lua.context]] { side, entry }` |
| `[plugin]` | `name`, `abi` (=1), `api_min`, `required`, `entry` (по умолчанию `gwe_plugin_init`) |
| `[capabilities]` | `fs_write`, `fs_outside`, `net`, `process`, `ffi`, `input`, `ui`, `console`, `save`, `threads`, `native`, `render`, `tools` (bool) |
| `[[settings]]` | `id`, `type` (`bool/int/float/string/enum`), `default`, `min`, `max`, `enum`, `label`, `description`, `tab`, `order`, `scope` (`saved/session/profile`), `requires` |
| `[save]` | `sections` |
| `[config]` | `patches`, `schema` (строка или массив строк) |
| `[locales]` / `locales` | `[locales] languages = [...]` или top-level `locales = [...]` |
| `[catalog]` | `tags`, `homepage` (`http(s)://`), `preview`, `changelog`, `released`, `game` |
| `[integrity]` | `algorithm` (`sha256`/`blake3`), `content_hash` (hex, 64 символа; пусто до `gwe-addon pack`), `signature`, `signed_by` |
| `[pack]` | `name`, `description`, `preview` |

Раскладка пакета (решение Q2): `addon.toml`, `content/`, `patches/`, `scripts/`,
`native/<os>/<arch>/`, `loc/`, `docs/`. Каталога `wasm/` и секции `[wasm]` **нет**: Wasm
исключён решением Q4 (§7.7); `[wasm]` в манифесте — неизвестное поле (предупреждение в обычном
режиме, ошибка в строгом) с пояснением про Q4.

JSON-схема манифеста: `crates/gwe-addon/schema/addon.schema.json` (draft 2020-12), в крейте
доступна как `gwe_addon::ADDON_SCHEMA_JSON` (`ADDON_SCHEMA_PATH`). Согласованность схемы с
парсером и фикстурами проверяется тестом `tests/schema_json.rs`.

Фикстуры манифеста: `crates/gwe-addon/tests/fixtures/valid/` (6 шт., включая полный пример
Приложения A `demo_addon.toml`) и `tests/fixtures/invalid/` (21 шт. с ожидаемыми кодами ошибок в
`tests/invalid_fixtures.rs`).

### `gwe-plugin-sdk` (ABI v1 + заголовок)

Единственный источник правды — `crates/gwe-plugin-sdk/src/abi.rs`; канонический C-заголовок
`crates/gwe-plugin-sdk/include/gwe_plugin_api.h` генерируется из него:

```
cargo run --offline -p gwe-plugin-sdk --bin gwe-plugin-sdk-gen
```

(в заголовок из Rust подставляются `GWE_STATIC_ASSERT` на каждый размер, выравнивание и
смещение полей; тест `tests/header.rs` проверяет, что закоммиченный заголовок совпадает с
генератором).

Что определено в v1 (замороженный префикс `GweEngineApi`):

* версии: `GWE_PLUGIN_API_MAJOR/MINOR/PATCH`, `GWE_PLUGIN_API_VERSION` (упаковка 10/10/12,
  `GWE_MAKE_VERSION`), символы экспорта `gwe_plugin_init` и `gwe_plugin_api_built`;
* `GweResult` и коды `GWE_OK`, `GWE_ERROR`, `GWE_ERROR_VERSION_MISMATCH`, …,
  `GWE_ERROR_UNTRUSTED` (значения -1…-11);
* типы: `GweValue` (`type`, `reserved`, union `u`: `i/f/s/v3/entity`), `GweSlice`, `GweVec3`,
  `GweEntityRef`, `GweEvent`, `GweSubscribeOpts`, `GwePluginDesc` (колбэки жизненного цикла
  `on_unload/on_sim_start/on_sim_tick/on_save/on_load/on_event`);
* константы: типы значений `GWE_VALUE_*`, флаги событий `GWE_EVENT_FLAG_*`, виды хуков
  `GWE_HOOK_*`, стороны `GWE_SIDE_*`, флаги подписки `GWE_SUB_FLAG_*`, биты способностей
  `GWE_CAP_*`, операции патча `GWE_PATCH_*`, области `addon_dir` `GWE_DIR_*`;
* таблица `GweEngineApi`: поля `abi_major`, `size`, `api_version`, `reserved` и группы
  v1 — ядро/лог (9 функций), события (7), хуки (3), реестры (8). Макрос `GWE_API_HAS(api, field)`
  проверяет доступность поля по `offsetof + sizeof` против `api->size`. Остальные группы
  (данные/хранилище, таймеры, VFS/ini, консоль, мир, alife, персонаж, GOAP, эффекты, сеть, RNG,
  сейвы, задачи, сервисы, Lua-мост, инструменты) дописываются в конец таблицы на этапе API-4
  без изменения уже зафиксированных смещений.

Раскладка (размеры/выравнивания/смещения) проверяется с двух сторон:
`crates/gwe-plugin-sdk/tests/layout.rs` (`size_of`/`align_of`/`offset_of!`) и C-фикстура
`crates/gwe-plugin-sdk/tests/c/gwe_plugin_api_smoke.c` (`_Static_assert` на все размеры,
смещения полей и полей `GweEngineApi`, затем запуск и проверка `GWE_API_HAS`). Тест
`tests/c_abi.rs` компилирует её локальным `gcc` (`-std=c11 -Wall -Wextra -Werror`) и запускает;
если компилятора нет — тест пропускается с сообщением. Целевые размеры: `GweValue` = 24,
`GweEvent` = 32, `GweSubscribeOpts` = 24, `GwePluginDesc` = 88, `GweEngineApi` = 232,
`GweSlice` = 16, `GweVec3` = 12, `GweEntityRef` = 8.

Rust SDK (`gwe_plugin_sdk::sdk`): `Plugin` (все методы с безопасными реализациями по
умолчанию), `InitCtx` (с `addon_id`, `api_version`, `log`), `UnloadCtx`, `SimCtx`,
`SaveWriter`/`SaveReader` (именованные блоки с проверкой дублей/пустого имени), `EventView`,
`EventReply`, `Error { code, message }`. Макрос `#[gwe_plugin]`, загрузчик (`libloading`) и
диспетчер `GweEngineApi` — этап API-4.

## API-1a (ядро): VFS, discovery/резолвер, data-патчи, `import-xray`, CLI

Этап API-1a реализован в разрешённых крейтах без интеграции в приложение. Публичные API
аддитивны: существующие API `gwe-assets`/`gwe-addon`/`gwe-registry` и их поведение не менялись.

### `gwe-assets`: слоистый `Vfs`

Модули `layers` (типы слоёв, scoped-пути, маски, glob) и `vfs_layered` (`Vfs`); реэкспорт из
корня крейта (`gwe_assets::{Vfs, Layer, LayerId, VfsError, VfsMeta, VfsEntry, VfsFile,
ScopedPath, parse_scoped_path, glob_match}`).

* Слои упорядочены по возрастанию `(rank, order_in_addon, mount_seq)`; файл выигрывает слой с
  **наибольшим** кортежем. Базовый `AssetRoot` — слой 0 (`rank = 0`, `mount_seq = 0`).
* Конструкторы: `Vfs::empty()`, `Vfs::from_root(AssetRoot)`, `Vfs::with_base(AssetRoot)`,
  `with_data_root(self, dir)` (builder), `set_data_root`, `data_root`; `Vfs` — дешёвый `Clone`
  поверх `Arc<RwLock<State>>`, `Send + Sync`. Также `layer_count`, `layers`, `base_root`,
  `generation`.
* Монтирование: `mount(Layer)` (слой с теми же `id`/`order_in_addon`/`prefix` заменяется —
  горячая перезагрузка), `mount_addon(id, root, rank, order_in_addon)` (монтирует с алиасом
  `@<id>`), `unmount(&LayerId)`, `unmount_addon(&str)` (базовый слой не снимается).
  `Layer::base(&AssetRoot)`, `Layer::addon(id, root, rank)` и builder-методы
  `with_order_in_addon`, `with_prefix`, `with_writable`, `with_private`, `with_exclude`,
  `with_alias` задают `rank`, `order_in_addon`, `virtual_prefix`, `writable`, `private_masks`,
  `exclude_masks`, `alias`. Каждое монтирование/замена/размонтирование/смена data-root
  увеличивает `generation()` (0 — пустой VFS, 1 — `from_root`) для инвалидизации кэшей
  шейдеров/конфигов.
* Чтение/обзор: `exists`, `stat`/`resolve -> Option<VfsMeta>` (физический путь
  `VfsMeta::physical_path`, слой/ранг/private/writable), `providers -> Result<Vec<VfsMeta>,
  VfsError>` (все слои для пути), `open -> VfsFile` (`meta`, `read_all`, `read_text`, `Read`),
  `read -> Vec<u8>`, `read_text`, `list_dir`, `list_entries`, `list_files`;
  `resolve_data_path(&self, id, inner)`, `resolve_profile_path(&self, inner)`.
* Семантика путей: виртуальные пути нормализуются (`\` → `/`, ведущий `/` отбрасывается),
  `..`, абсолютные пути/диск и NUL отклоняются (`VfsError::InvalidPath`); поиск
  регистронезависимый (включая кириллицу), листинги отсортированы. Без смонтированных
  аддон-слоёв поведение совпадает с `AssetRoot` (существующие тесты `ltx_vfs.rs` зелёные).
* Scoped-корни: `$addon$/<id>/...` и алиас `@<id>/...` видят `private`-файлы слоя этого
  аддона; `$addon_data$/<id>/...` → `<data_root>/addons/<id>`; `$profile$/...` → `<data_root>`.
  `private`-маски скрывают файлы из глобального пространства, но не из scoped-вида;
  `exclude`-маски скрывают файлы всегда (и в scoped-виде). Glob-маски: `*` в пределах сегмента,
  `**` через сегменты (`**/` допускает ноль каталогов), `?` — один байт; без учёта регистра.
* Тесты: `crates/gwe-assets/tests/vfs_layers.rs` (12 тестов: победитель по order/rank,
  private/alias, exclude, `$addon_data$`/`$profile$`, обход путей, кириллица/регистр, generation,
  `Send + Sync` и параллельные чтения).

### `gwe-addon`: discovery, semver-резолвер, `profile.toml`, `addon.lock`

Новые модули: `discovery`, `resolve` (+ внутренний `resolve_order`), `profile`, `lock`,
`hash`, `sha256`, `patches`, `package`, `import` (+ внутренний `import_meta`); реэкспорты из
корня крейта (`discover`, `resolve`, `Profile`, `parse_profile`, `Lock`, `write_lock`,
`verify_lock`, `load_addon_patches`, `extend_patch_layer`, `validate_package`, `import_xray`,
`content_hash_dir` и типы).

* **Discovery** — `discover(&DiscoveryOptions { addon_dirs, profile, validate })`:
  явные каталоги `addon_dirs` в порядке списка (если внутри лежит `addon.toml` — один кандидат;
  иначе подкаталоги без ведущей `.` сортируются по имени, берутся содержащие `addon.toml`),
  затем записи `[[addons]]` профиля. Манифесты валидируются существующим парсером
  (`ValidateOptions`). Дубликат id: первый побеждает, последующие помечаются `duplicate_of` и
  `skipped` (`W_DUPLICATE_ID`). Отсутствующий каталог — `E_ADDON_DIR_MISSING`.
* **Резолвер** — `resolve(&Discovery) -> Resolution { addons, active_order, edges, conflicts,
  diagnostics }`. Состояния `AddonState::{Active, Disabled, Failed, Skipped}`. Обязательные
  зависимости (`required`) разрешаются по id или через `provides` (виртуальный пакет; версия
  провайдера проверяется диапазоном); ошибки: `E_RESOLVE_MISSING_DEPENDENCY`,
  `E_RESOLVE_VERSION_MISMATCH`, `E_RESOLVE_DEPENDENCY_DISABLED`, `E_RESOLVE_DEPENDENCY_FAILED`,
  `E_RESOLVE_AMBIGUOUS_PROVIDER`; циклы обязательных зависимостей (Tarjan SCC) переводят в
  `Failed` всех участников (`E_RESOLVE_CYCLE`, «dependency cycle among: …»).
  `optional` при отсутствии/несовместимости — предупреждения
  (`W_RESOLVE_OPTIONAL_MISSING`/`W_RESOLVE_OPTIONAL_INCOMPATIBLE`); объявленные `conflicts`
  среди активных аддонов остаются активными с предупреждением `W_RESOLVE_CONFLICT` и записью в
  `Resolution::conflicts`.
* **Порядок загрузки (Q3)**: сначала обязательные зависимости (зависимый грузится после
  провайдера), затем мягкие рёбра: активные `optional`, `load_after` (`from` грузится раньше
  `to`), `load_before`. Цикл мягких рёбер детерминированно разрывается с предупреждением
  `W_RESOLVE_LOAD_CYCLE`. Среди готовых выбирается меньший `(priority, source_index)` —
  раньше в списке/профиле грузится раньше; `priority` из профиля переопределяет `[addon]
  priority` манифеста. Итоговый `rank = 0..N-1` по порядку загрузки; **больший `rank` = больший
  приоритет** в VFS-слоях и реестрах/патчах. Ошибки и сообщения детерминированы.
* **`profile.toml`** (`schema = 1`):
  ```toml
  schema = 1
  pack = "content_b"            # необязательный активный мир/пак

  [[addons]]
  id = "content_a"
  enabled = true                # по умолчанию true
  priority = 5                  # переопределение tie-break (алиас `order`)
  path = "../addons/content_a"  # относительно каталога профиля; по умолчанию <dir профиля>/<id>
  trust = "local"               # builtin|first_party|signed|index|local|untrusted (по умолчанию local)

  [slots]
  world = "content_a"

  [conflicts]
  "pair:content_b" = "content_a"
  ```
  API: `Profile::parse_str`, `Profile::load`, `parse_profile`, `Profile::to_toml_string`
  (детерминированный рендер), `Profile::effective_priority`, `Profile::resolve_addon_dir`;
  диагностики `E_PROFILE_SYNTAX`, `E_PROFILE_SCHEMA`, `E_PROFILE_ADDON_ID`,
  `E_PROFILE_DUPLICATE`, `E_PROFILE_TRUST`, `E_PROFILE_FIELD_TYPE`.
* **`content_hash`** (`hash`/`sha256`, чистый Rust SHA-256 без новых зависимостей): обход
  файлов пакета без `addon.toml` и мусора (`.git`, `.svn`, `.hg`, `target`, `Thumbs.db`,
  `.DS_Store`, `desktop.ini`, `*.pdb`, `*.sln`); файлы сортируются по `/`-пути (байтовый
  порядок); хеш-поток — `путь NUL размер_десятичный NUL sha256_hex(файл) LF` на файл, итог —
  SHA-256 потока в hex. API: `content_hash_dir`, `content_hash_files`, `collect_content_files`,
  `is_ignored_dir_name`, `is_ignored_file_name`, `HashError`.
* **`addon.lock`** (`schema = 1`, детерминированный TOML с LF, записи по возрастанию `rank`):
  ```toml
  schema = 1

  [[addon]]
  id = "content_a"
  version = "1.0.0"
  rank = 0
  content_hash = "<64 hex>"
  ```
  API: `Lock::from_resolution`, `Lock::to_toml_string`, `Lock::parse_str`/`load`/`write`,
  `Lock::verify(&Resolution) -> LockVerification` (`LockDiff::{Missing, Extra, Version, Rank,
  ContentHash}`), `write_lock(path, &Resolution)`, `verify_lock(path, &Resolution)`; ошибки
  `E_LOCK_SYNTAX`, `E_LOCK_SCHEMA`, `E_LOCK_INVALID`.
* **Целевая среда и `addon.lock` schema 2 (план 82, A2–A4):** модуль `target` — `Target { engine, api, side, os, arch, trust }`, `Os`/`Arch`, `AddonCheck`, `check_addon`, `plugin_library_path`, `native_variants`; проверки `engine`, `api_min` (включая `plugin.api_min`), `sides`, всех `lua.entry/modules/contexts`, слоёв контента, патчей и нативной библиотеки `native/<os>/<arch>/<name>.<ext>`; trust-политика: `Index`/`Untrusted` отключают нативный плагин, `optional` плагин даёт предупреждение `W_PLUGIN_LIBRARY_OPTIONAL` + `plugin_disabled`, `required` — ошибку. `resolve_for_target`/`validate_package_for_target` — резолвер не оставляет активным пакет с ошибками пакета/цели, провайдеры группируются по владельцу (`BTreeMap<name, BTreeMap<owner, tags>>`), поддержан тег зависимости `id@tag`, неоднозначность провайдера откладывается до исключения детерминированных отказов и решается по `[slots]` профиля (`DependencyConflict { winner, rule }`), `Resolution { target, slots, pack }`, `ResolvedAddon { plugin_library, plugin_disabled, lua_entry }`. Новые коды: `E_ADDON_ID_MISMATCH`, `E_TARGET_ENGINE_MISMATCH`, `E_TARGET_API_UNSUPPORTED`, `E_TARGET_SIDE_MISMATCH`, `E_PLUGIN_TRUST_DENIED`, `W_PLUGIN_TRUST_DISABLED`, `E_RESOLVE_TAG_MISMATCH`, `W_PROFILE_PACK_MISSING`. `extend_patch_layer` больше не суммирует `priority` в `Order` (ранг первичен, `order` — только внутри слоя одного аддона). `addon.lock` **`schema = 2`** (`LOCK_SCHEMA = 2`, `LEGACY_LOCK_SCHEMA = 1`): поля `manifest_hash`, `side`, `lua_entry`, `plugin_library`, `native_hash`, `[target]`, `[slots]`, `pack`; чтение schema 1 — только диагностика (`LegacySchema` → lock нужно пересоздать); новые `LockDiff` и `hash_file_hex`/`manifest_semantic_hash`. CLI `gwe_addon`: флаги `--engine-version/--api-version/--side/--os/--arch/--trust`, статус цели/«not checked», JSON-поля `target_checked`/`target`. **Совместимость:** lock schema 2 не читается старыми сборками; lock-файлы аддонов нужно пересоздать (`resolve`), schema 1 читается только для диагностики; `extend_patch_layer` — порядок слоёв теперь по `rank`, а не по сумме `priority`.
* **Валидация пакета** — `validate_package(dir, &ValidateOptions) -> PackageValidation
  { manifest, diagnostics, content_hash }`: манифест, несовпадение `[integrity] content_hash`
  (`E_CONTENT_HASH_MISMATCH`), предупреждения `W_LEGACY_LAYOUT` (`gamedata/`) и
  `W_WASM_EXCLUDED` (`wasm/`), слои `content/` (`W_CONTENT_MISSING`), `W_CASE_DUPLICATE`
  (файлы, отличающиеся только регистром в одном слое), Lua entry/modules
  (`E_LUA_ENTRY_MISSING`/`E_LUA_MODULE_MISSING`, `W_SCRIPTS_UNUSED`), нативная библиотека
  плагина под `native/**` (`E_PLUGIN_LIBRARY_MISSING`/`W_PLUGIN_LIBRARY_OPTIONAL`), патчи
  `patches/*.patch.toml`. `find_case_duplicates(root)` — публичный помощник.

### Декларативные data-патчи `patches/*.patch.toml`

`parse_patches(src)`, `parse_patch_file(path, source)`, `load_addon_patches(addon_dir)`
(файлы `patches/*.patch.toml` в детерминированном порядке), `extend_patch_layer(&mut
PatchLayer, &AddonId, rank, priority, &[PatchDef])`, `toml_to_value`. Владелец —
`Owner::addon(id)`, порядок — `Order::new(priority + order, rank, 0)` (`order` по умолчанию 0;
`seq` назначает `PatchLayer::push` по порядку добавления), условие — `condition` (строка,
проверяется хостом в `PatchLayer::apply_record`).

| TOML | Цель | `gwe_registry::PatchOp` |
|---|---|---|
| `set = 42` / `set = "x"` / `set.cost = 100` | запись/поле | `Set` |
| `set = { a = 1, b = 2 }` | запись (целиком) | `Merge` (устанавливает перечисленные поля, остальные сохраняет) |
| `set = { a = 1 }` | поле `.field` | `Set` (заменяет значение поля) |
| `replace = { ... }` | запись/поле | `Replace` (замена целиком) |
| `merge = { ... }` | запись/поле | `Merge` (рекурсивное слияние map) |
| `append = <значение>` | список/поле | `Append` |
| `prepend = <значение>` | список/поле | `Prepend` |
| `remove = true` | запись/поле | `Remove` |

Диагностики: `E_PATCH_SYNTAX`, `E_PATCH_TARGET`, `E_PATCH_OP` (нет операции или больше одной),
`E_PATCH_FIELD_TYPE`, `W_PATCH_UNKNOWN_KEY`, `E_PATCH_FILE_MISSING`.

### Конвертер `import-xray`

`import_xray(src_dir, out_dir, &ImportOptions { dry_run, force }) -> ImportReport`.
Legacy-макет: `addon.ltx` (необязательный метаманифест gw-site), `gamedata/**`, `bin/<os>/<arch>/`,
`slots/`, `merge/`. Результат — пакет schema 1, детерминированный (сортированный обход,
фиксированный порядок ключей, без таймстампов), с валидацией манифеста и пакета.

| Legacy | Пакет |
|---|---|
| `gamedata/configs/**/mod_<stem>_<suffix>.ltx` | `patches/configs/.../mod_*.ltx` (сохраняется как файл; DLTX-слой в API-1a не исполняется) |
| `gamedata/...` (остальное) | `content/...` (пути сохраняются; `gamedata/scripts/*.lua` → `content/scripts/...` с предупреждением о портировании API) |
| `bin/<os>/<arch>/<lib>` | `native/<os>/<arch>/<lib>` + секция `[plugin]` (`abi = 1`, `api_min = "1.0.0"`, `required = false`; имя из `[plugin] name` или из имени библиотеки) |
| `[lua] entry = "<id>_main"` + `gamedata/scripts/<entry>.lua` | `scripts/<entry>.lua` + `[lua] entry` |
| `[addon] type = location` | `[addon] pack = true` |
| `merge/`, `slots/`, корневые `textures/` и др. каталоги, `@alias`, `.db`/`.xdb` | пропускаются с предупреждениями `W_IMPORT_*` |

Генерируемый `addon.toml`: `schema = 1`, `[addon]` (`id` из `addon.ltx` или имени каталога,
`name`, `version`, `kind`, `engine = ">=0.1"`, `api_min = "1.0.0"`, при необходимости `pack`,
`description`, `authors`, `license`), `[dependencies]` (`required`, `conflicts`, `load_after`),
`[[content]] path = "content"` при наличии контента, `[lua]`, `[plugin]`.
`ImportReport { source_dir, out_dir, id, manifest_toml, files, warnings, limitations,
content_hash, written, dry_run, validation }`: `dry_run` планирует/валидирует/хеширует без
записи; существующий `out_dir/addon.toml` — `ImportError::OutputExists` без `force`;
`content_hash` совпадает с `content_hash_dir(out_dir)`; хеш и манифест стабильны между
запусками. Ошибки: `Io`, `NotALegacyAddon`, `OutputExists`, `InvalidOutput`.

Ограничения конвертера (перечислены в `report.limitations`):
* DLTX-патчи `mod_*.ltx` не исполняются (для data-патчей использовать `patches/*.patch.toml`);
* Lua-скрипты/UI XML/C++-плагины X-Ray и gw-site несовместимы с GWE — требуется ручной порт на
  `gwe.*`, `gwe.ui`, GWE Plugin ABI v1;
* таблицы локализации XML остаются в `content/configs/text/<lang>/`, `loc/<lang>.toml` не
  генерируется;
* `slots/`, `merge/`, `.db`/`.xdb` пропускаются.

### CLI `gwe-addon` (`crates/gwe-tools/src/bin/gwe_addon/`)

```
gwe-addon validate <dir> [--strict] [--json]
gwe-addon resolve <profile.toml> [--addon-dir <dir>]... [--out <addon.lock>] [--strict] [--json]
gwe-addon graph <profile.toml> [--addon-dir <dir>]... [--strict] [--dot] [--json]
gwe-addon verify-lock <profile.toml> <addon.lock> [--addon-dir <dir>]... [--strict] [--json]
gwe-addon hash <dir> [--json]
gwe-addon import-xray <legacy_dir> --out <dir> [--dry-run] [--force] [--json] [--report <file>]
```

Коды выхода: `0` — успех; `1` — ошибка валидации/резолва/проверки lock или операционная
ошибка (в т.ч. существующий выход `import-xray`, невалидный профиль/lock); `2` — ошибка
аргументов/использования, неизвестная команда/опция или I/O. `--json` даёт однострочный
детерминированный JSON (без внешних зависимостей), `--report <file>` у `import-xray`
дублирует JSON-отчёт в файл. `--strict` включает строгую валидацию манифеста.

### Фикстуры и тесты API-1a

Фикстуры: `crates/gwe-addon/tests/fixtures/api1/` — `addons/{content_a, content_b,
patch_balance, patch_balance_b, lib_base, lib_consumer, opt_consumer, dep_cycle_a, dep_cycle_b,
dep_missing, dep_absent, conflict_a, conflict_b}`, `dup_id/root{1,2}/same_addon`,
`profiles/{default, cycle, optional, failures, conflicts, disabled}.toml`,
`legacy_xray/` (`addon.ltx`, `gamedata/`, `bin/`, `merge/`, `slots/`, `.db`, `@alias`,
корневой `textures/`).

Тесты:
* `crates/gwe-addon/tests/api1_resolve.rs` — 16 тестов: порядок/ранги, зависимости раньше
  зависимых, переопределение порядка профилем, конфликты, optional/missing/version mismatch,
  циклы, дубликаты id, disabled-зависимость, сканирование `--addon-dir`, детерминизм, разбор
  профиля и round-trip, относительные пути, запись/детерминизм/проверка `addon.lock` и все
  виды `LockDiff`, ошибки разбора lock.
* `crates/gwe-addon/tests/api1_patches.rs` — 7 тестов: разбор фикстур и все операции TOML,
  диагностики парсера, `extend_patch_layer` (порядок/ранги/трасса/конфликт), `order`-смещение,
  `Replace`/`Remove`/откат при ошибке, интеграция результата с `Registry`/`ListRegistry`
  (трасса владельцев, конфликт при втором владельце, откат при ошибке `Registry::patch`).
* `crates/gwe-addon/tests/api1_package_import.rs` — 9 тестов: валидация валидных фикстур,
  отсутствие каталога/манифеста, `gamedata`/`wasm` уведомления, `[integrity] content_hash`,
  Lua entry/modules/scripts, нативные библиотеки плагина, патчи и case-дубликаты, dry-run
  `import-xray` (макет, предупреждения, манифест), запись/хеш/`--force`/детерминизм, отказ на
  не-legacy и генерация манифеста без `addon.ltx`/для `location`/сломанного Lua entry.
* `crates/gwe-tools/tests/gwe_addon_cli.rs` — 6 тестов на бинарь `gwe-addon` (help/коды
  выхода, `validate` текст/JSON/`--strict`, `resolve`+lock, `graph` текст/DOT/JSON,
  `verify-lock` ok/подмена, `hash`+`import-xray` dry-run/запись/force/ошибки).
* `crates/gwe-assets/tests/vfs_layers.rs` — 12 тестов (см. выше).

## Как запускать тесты

```
# свои target-каталоги, офлайн; крейты не пересекаются с другими агентами
$env:CARGO_TARGET_DIR = 'D:\Games\gwe-targets\agent-api1'
cargo test --offline -p gwe-assets -p gwe-registry -p gwe-addon -p gwe-tools
```

* `gwe-assets`: `tests/{ltx_vfs,vfs_layers}.rs` (5 + 12 тестов).
* `gwe-registry`: интеграционные тесты `tests/{ids_order,registry,list_slot,patches,events,hooks,scope_hub,thread_safety}.rs`.
* `gwe-addon`: юнит-тесты версий и SHA-256 + `tests/{valid_fixtures,invalid_fixtures,schema_json,
api1_resolve,api1_patches,api1_package_import}.rs`.
* `gwe-tools`: `tests/gwe_addon_cli.rs` (запускает собранный бинарь `gwe-addon`).
* `gwe-plugin-sdk` (API-0): `tests/{layout,header,c_abi,sdk}.rs`; для C-проверки нужен `gcc` в
  `PATH` либо в `GWE_GCC` (локально — `C:\Strawberry\c\bin\gcc.exe`).

Регенерация заголовка после правки `abi.rs`:

```
cargo run --offline -p gwe-plugin-sdk --bin gwe-plugin-sdk-gen
```

## API-1b: что осталось из этапа API-1 (интеграция)

API-1a реализует ядро (VFS, discovery/резолвер, профиль/`addon.lock`, data-патчи,
`import-xray`, CLI), но **не** подключает его к приложению. На API-1b (после освобождения
файлов `gwe-app`/`gwe-headless` и др.) остаётся:

* интеграция `Vfs` в `gwe-app`, `gwe-headless`, `gwe-configs`, `gwe-render` (шейдеры) и
  `gwe-ui-xray`: замена прямых чтений `AssetRoot` на `Vfs`/его корни, монтирование `content/`
  активных аддонов по `rank`, инвалидизация кэшей по `Vfs::generation`;
* `AddonHost`/`AddonScope`: жизненный цикл фаз загрузки, обнаружение/монтирование, откат при
  ошибке, `addon_reload`/`addon_enable`/`addon_disable`, горячая перезагрузка;
* `addons_report.json` и диагностические команды (`addon_list`, `vfs_*`), консольные команды
  управления аддонами;
* Lua-модули `gwe.addon`/`gwe.registry`/`gwe.events`/`gwe.hooks` (API-3), `addons.*`-совместимость;
* выбор провайдеров слотов (`[slots]` профиля) и применение `conflicts` профиля к реестрам;
* применение data-патчей `patches/*.patch.toml` к реальным доменным реестрам при загрузке и
  горячей перезагрузке (сейчас проверено на `PatchLayer`/`Value`-фикстурах);
* выполнение/совместимость legacy DLTX `mod_*.ltx` (сейчас только сохраняются конвертером);
* правка `gwe-addon pack`/`new`/`lint`/`doc` — вне API-1a/1b (API-6), базовые `validate`,
  `resolve`, `graph`, `verify-lock`, `hash`, `import-xray` уже есть.

## API-2a: доменные реестры (итерация 1, без интеграции в приложение)

Внедрён `gwe-registry` (`Registry<K, T>`, `ListRegistry`, `ProviderSlot`,
`PatchLayer`, `RegistryHub`, `Owner`/`Order`/`Scope`) в доменные крейты
итерации 1 (§4.2–4.4, §4.9–4.12). Существующие публичные API крейтов не
менялись — реестры аддитивны (новые модули `*_registry.rs` / `registry.rs`).

Общие правила: ключи — lower-case имена (секции/идентификаторы), встроенные
записи регистрируются через `Ctx::builtin("<крейт>")` тем же путём
`register`/`register_ordered`/`push`, что и аддоны (dogfooding §7.5), владелец
`Owner::Builtin(...)`; `remove_owner(&scope.owner())` снимает всё, что добавил
аддон (переопределённая чужая запись по семантике `gwe-registry` переходит
новому владельцу); `into_hub(&hub)` кладёт набор в `RegistryHub`
(`gwe-<крейт>.*`); проекция записи `*_value(...) -> Value` позволяет применять
`PatchLayer`/`Registry::patch` с откатом при ошибке.

| Крейт | Реестр (модуль) | Тип записи | Встроенные записи (источник) | Регистрация / патч | Тесты |
|---|---|---|---|---|---|
| `gwe-core` | `CVarRegistry` (`cvar_registry.rs`) | `CVarDef` (+ change hooks) | все определения `register_engine_cvars` (≈85), через `CVars::names`/`CVars::def` | `register`, `register_builtins`, `on_change`/`notify_change`, `remove_hook`, `cvar_value` | 7 unit (кол-во = `CVars::len`, порядок, override/Deny, хуки, scope, `PatchLayer`+`Registry::patch`, Send+Sync/hub) |
| `gwe-items` | `ItemRegistries` (`entry_registry.rs`) | `Registry<String, ItemDef>` (items) + `Registry<String, WeaponStats>` (weapons) | `ItemRegistry::load` (порядок загрузки; оружие — из `ItemDef::weapon`) | `register_item`, `register_weapon`, `lookup`, `weapon`, `item_value`/`weapon_value` | 5 integration (`tests/registry.rs`: синтетический корень 4 предмета/2 оружия + реальный `D:\Games\GlobalWarRust` при наличии; override/Deny, scope, патч/откат, Send+Sync/hub) |
| `gwe-configs` | `ConfigRegistries` (`registry.rs`) | `CreatureDef`, `ZoneDef`, `TradeDef`, `TradeProfileDef`, `DiscountDef`, `UpgradeDef`, `UpgradeGroupDef`, `UpgradeEffectDef`, `UpgradeInfoDef` | типизированные представления `ConfigDb` (`from_config`, порядок БД) | `register_creature/zone/trade/upgrade`, `creature/zone/trade/…`, `counts`, `creature_value` | 5 integration (`tests/registry.rs`: синтетический LTX-фикстур 2/1/1/3/1/1/1/1/1, реальные конфиги при наличии, override/Deny, scope, патч/откат, Send+Sync/hub) |
| `gwe-classes` | `ClassRegistries` (`registry.rs`) | `ClassDef` (classes) + `String` (aliases) | `ClassRegistry::builtin()` — 69 классов `CSE_*` (порядок «родители раньше»), алиасы — тексты CLSID (`W_KNIFE ` → `cse_alife_item_weapon`) | `register`, `register_alias`, `lookup`, `resolve_alias`, `lookup_alias`, `class_value` | 6 unit (69 записей и порядок, алиасы, add/remove scope, override/Deny, патч/откат, Send+Sync/hub) |
| `gwe-dialogs` | `DialogRegistries` (`registry.rs`) | `Dialog` (dialogs) + `InfoPortionDef` (info_portions) | `DialogDb::parse_str`/`load_*` (диалоги + информационные порции из `has_info`/`dont_has_info`/`give_info`/`disable_info` и `actor_*_info`) | `register`, `register_info`, `lookup`, `info`, `dialog_value`/`info_value` | 6 unit (диалоги/порции из XML, порядок БД, add/remove scope, override/Deny, патч/откат диалога и порции, Send+Sync/hub) |
| `gwe-input` | `InputRegistries` (`registry.rs`) | `ActionDef`, `ContextDef`, `InputGroupDef` | 24 действия `ActionId::ALL` (вкл. `quick_save`/`quick_load`), 2 контекста (`gameplay`/`menu`), 5 групп; дефолтные биндинги из `BindingMap::defaults()` | `register_action/context/group`, открытое множество контекстов, `action_value` | 5 unit (24/2/5, группы покрывают 24 действия, новый контекст+действие и scope, override/Deny, патч/откат, Send+Sync/hub) |
| `gwe-sound` | `SoundRegistries` (`registry.rs`) | `SoundEntry` (sound_banks), `SoundRule` (sound_rules), `MusicStateDef` (music_states) | 4 роли банка (`footstep_a`, `footstep_b`, `shot`, `ambient` + файлы-кандидаты), 3 правила (`footstep`/`shot`/`ambient`), 2 состояния музыки (`silent`/`ambient`); громкости/приоритеты из `DirectorConfig::default()` и `PRIORITY_*` | `register_bank/rule/state`, `bank`/`candidates_for`/`rule`/`state`, `bank_entry_value` | 5 unit (4/3/2, роли правил существуют в банке, add/remove scope, override/Deny, патч/откат, Send+Sync/hub) |
| `gwe-ui` | `UiRegistries` (`registry.rs`) | `WidgetDef` (widgets), `ScreenDef` (screens), `Theme` (ProviderSlot `ui.theme`), `HudWidgetDef` (ListRegistry `ui_hud_widgets`) | 12 видов виджетов (`NodeKind`), 7 экранов (`hud`, `inventory`, `dialog`, `console`, `log_window`, `save_menu`, `stats_overlay`), тема `default` (`Theme::default()`), 8 HUD-виджетов (порядок отрисовки = порядок списка) | `register_widget/screen/theme/hud_widget`, `widget`/`screen`/`theme`/`active_theme`, `select` слота темы, `widget_value` | 5 unit (12/7/1/8, порядок, слот темы и выбор провайдера, add/remove scope, override/Deny, патч/откат, Send+Sync/hub) |
| `gwe-audio` | — (без изменений) | — | — | контракт аудио; реестры голосов/банков — API-2b | существующие 35 тестов зелёные |

Тесты (до/после, `cargo test --offline` по перечисленным крейтам):
`gwe-core` 45→52 (+2 doc), `gwe-items` 24→29, `gwe-configs` 14→19,
`gwe-classes` 20→26 (+2 doc), `gwe-dialogs` 41→47 (+1 doc),
`gwe-input` 29→34, `gwe-sound` 8→13, `gwe-audio` 35→35, `gwe-ui` 85→90,
`gwe-registry` 119→119.

Запуск:

```
$env:CARGO_TARGET_DIR = 'D:\Games\gwe-targets\agent-api2a'
cargo test --offline -p gwe-core -p gwe-items -p gwe-configs -p gwe-classes -p gwe-dialogs -p gwe-input -p gwe-sound -p gwe-audio -p gwe-ui -p gwe-registry
```

### API-2b: что осталось из этапа API-2

* интеграция в приложение: `gwe-app`/`gwe-headless`/`gwe-render` создают
  наборы реестров, кладут их в `RegistryHub`, передают слоты/провайдеры и
  применяют `patches/*.patch.toml` к доменным реестрам через `*_value`/`PatchLayer`;
* консольные команды `registry_list` / `registry_owner` (сейчас
  `CommandRegistry` живёт в `gwe-app`, `gwe-core` его не содержит);
* Lua API: модуль `gwe.registry`, `gwe.cvars.register/on_change`,
  `gwe.input.register_action/group`, `gwe.ui.hud.register_widget`,
  `gwe.dialogs.register_*`, `gwe.classes.register` поверх реестров;
  существующие `gwe.*`-функции не ломаются;
* оставшиеся подсистемы: рендер (материалы/шейдеры/пассы/погода/вода/FX/камера),
  сеть (сообщения/RPC/события), сохранения (секции/хуки), RNG-потоки,
  мир/спавн/луты, ALife (смарты/отряды/работы), ИИ/GOAP (домены/действия/цели/
  эвалуаторы/селекторы), навигация, физика, ECS-фазы/системы, провайдеры-слоты
  профиля (`[slots]`), режимы игры/правила/фракции, инструменты SDK;
* перевод оставшихся захардкоженных списков и лимитов на реестры/бюджеты §9.3.

Проверено: `cargo test --offline` по 10 крейтам зелёный (0 предупреждений),
существующие тесты приложения не запускались — `gwe-app`/`gwe-headless`/
`gwe-render` в этой итерации не менялись.

## TODO: следующие этапы (§11.2)

* **API-1b. Интеграция контента/загрузчика в приложение** (см. список выше).
* **API-2. Реестры подсистем:** провести `Registry`/`ListRegistry`/`ProviderSlot` через доменные
  крейты (§4.2–4.14), встроенные провайдеры регистрируют базу через `RegistryHub`, лимиты §9.3.
* **API-3. События/хуки/жизненный цикл + Lua API аддонов:** `AddonHost`/`AddonScope`/откат фаз,
  подключение `EventBus`/`HookRegistry` к движку, Lua-модули `gwe.addon/registry/hooks/events/...`,
  sandbox `Standard`/`Strict` (Q5), `addon_reload`/`addon_enable`/`addon_disable`, `--addon-strict`.
* **API-4. Нативный ABI + SDK:** крейт `gwe-plugin` (libloading, теневые копии, хеш/trust,
  проверка `GwePluginDesc`, диспетчер `GweEngineApi`, падение/выгрузка/перезапуск), расширение
  таблицы `GweEngineApi` остальными группами §7.2, макрос `#[gwe_plugin]`, примеры и шаблоны
  сборки C/Rust-плагинов, контрактные тесты ABI.
* **API-5. Сейвы + сеть + детерминизм:** `SaveSectionRegistry`/миграции, секции `addon.<id>.*`
  в `GWESAVE\0` v1 (Q6/Q7), `RngStreamRegistry`, `ContentManifest`/`content_hash` в handshake
  (протокол v5 после волны 23), политики required/optional в MP.
* **API-6. Экосистема:** `gwe-addon` CLI (`new/lint/pack/doc`), опциональный адаптер `addons.*`
  (Q8), рендер-пассы/пост-эффекты и доп. хуки, адаптер каталога, генерация справочника API,
  `addon_perf`/аудит лимитов, шаблоны и примеры, обновление вики.

Открытые вопросы: формат `profile.toml`/`addon.lock` закрыт в API-1a (документирован выше);
сигнатуры остальных групп `GweEngineApi` и семантика shadow-копий на Unix (API-4); лимиты
реестров (4096 записей/вид/аддон, 64 КБ на запись — §9.3) в `gwe-registry`/`gwe-addon` (API-2).

## API-2b: доменные реестры (итерация 2, сделано 2026-12-26)

Аддитивные модули `registry.rs` (плюс подмодули значений/свойств) на `gwe-registry`;
существующие API/форматы/протокол/рендер-кадр не менялись. Те же правила: ключи lower-case,
builtins через `Ctx::builtin("<крейт>")`/`Owner::Builtin`, owner/override/Deny, scope и
`remove_owner`, проекции `*_value -> Value` для `PatchLayer`/`Registry::patch` с откатом,
`validate()`, `into_hub("<ns>")`, `Send+Sync`.

| Крейт | Реестры (модуль) | Записи и встроенные данные | Тесты |
|---|---|---|---|
| `gwe-alife` | `AlifeRegistries`: `alife.smart_terrains`, `alife.squad_templates`, `alife.job_types`, `alife.job_providers`, `alife.story_objects`, `alife.spawn_sections`, `alife.levels`, `alife.terrain_purposes` (`registry.rs`) | 5 работ `SquadJob::ALL` (dwell 1.0/1.0/0.25/2.0/1.5), 4 назначения `TerrainPurpose`, провайдер `sim_board`, секции спавна `smart_terrain`/`graph_point`; террейны/отряды/уровни — из `LevelDataset`/`from_dataset` | 5 integration |
| `gwe-ai` | `AiRegistries`: `ai.schemes`, `ai.selectors`, `ai.evaluators`, `ai.binders`, `ai.perception`, `ai.memory` (`registry.rs`) | 8 схем `Scheme::ALL` из `LogicDb::builtin` (10 секций/15 правил), 8 legacy-селекторов, 8 legacy-эвалуаторов, 8 каналов `SelectorInput`, 2 окна памяти (90/120 тиков); биндеры без builtins | 5 integration |
| `gwe-goap` | `GoapRegistries`: `goap.domains`, `goap.actions`, `goap.goals`, `goap.evaluators`, `goap.planners`, `goap.world_properties` (`registry.rs` + `properties.rs`, `values.rs`) | 3 домена (`npc` 8/3, `synthetic` 28/8, `stalker` 9/4) = 45 действий/15 целей, эвалуаторы по `CostDef::Dynamic`/`PriorityDef::Dynamic`, 43 свойства (11/22/10), планировщик `default` (4096/64/1.0) | 5 integration |
| `gwe-nav` | `NavRegistries`: `nav.filters`, `nav.links`, `nav.area_costs` (`registry.rs`) | 2 профиля (`default`: 0.8 м/45°, 100000 расширений, snap 3.0; `no_steep`), 2 вида связей `flat`/`steep`, 1 область `default` (×1.0) | 5 integration |
| `gwe-world` | `WorldRegistries`: `world.sim_phases`, `world.components`, `world.systems` (`registry.rs`) | 3 фазы `SimSet` `movement→ai→regen`, 5 компонент + 3 ресурса, 3 системы с реальными `reads`/`writes`; валидация ссылок система→фаза/компонента | 5 integration |
| `gwe-render` | `RenderRegistries`: `render_materials` (6), `render_shaders` (36 файлов `shaders/gwe/*.wgsl`, 9 HDR), `render_passes` (11 стадий `ViewPass`), `render_postfx` (3: `weather_visual`, `cutaway`, `tonemap`), `render_weather_profiles` (4 веса `DEFAULT_GRAPH_WEIGHTS`), `render_cloud_layers` (7 `CloudProfiles`), `render_water_presets` (2: `xray`/`high`), `render_fx` (6: tracer/muzzle/dust/sparks/lightning/flare), `render_views` (3: primary/scope_lens/rear_view) — `*_registry.rs` | 78 builtin-записей; `validate` проверяет граф пассов, ссылки шейдеров материалов/постэффектов/FX, веса погоды; `renderer.rs`, шейдеры и кадр не менялись | +25 unit, +6 integration |
| `gwe-net` | `NetRegistries`: `net_messages`, `net_rpcs`, `net_events`, `rng_streams` (`registry.rs`) | 17 тегов сообщений (1–15 v4 + 16/17 `resume_hello`/`session_token`) с каналами/направлениями/схемами; RPC-инфраструктура (свободные имена, `RpcDef`), 5 видов `GameEventKind`, потоки `world`/`level` (SplitMix64) | 6 integration |
| `gwe-save` | `SaveRegistries`: `save_sections`, `save_hooks` (`registry.rs`) | секция `Lua` (v1, order 2000, `MAX_SECTION_BYTES`), хуки `lua.on_save`/`lua.on_load`; валидация имён секций (`addon.<id>.<name>`), миграций/лимитов | 6 integration |
| `gwe-audio` | `AudioRegistries`: `audio_voice_limits`, `audio_sources`, `audio_reverb_zones`, `audio_subtitles` (`registry.rs`) | `default` лимит голосов 32 (`MixerConfig::default()`), зона реверба `default` (`none`), источники/субтитры — пустые инфраструктуры; музыкальные состояния не дублируются (`gwe-sound`) | 6 integration |
| `gwe-physics` | `PhysicsRegistries`: `collision_layers`, `collision_rules`, `physics_materials`, `character_controllers` (`registry.rs`) | документированные дефолты: слои `world`/`character`/`dynamic`/`sensor` (биты 1/2/4/8), 6 правил, материал `default` (0.5/0.0 из `BodyDesc::base`), контроллеры `human`/`human_fast` | 6 integration |

Тесты API-2b по группам: AI/ALife/Nav/World 168→**193** (+25), Render 225→**256** (+31:
25 unit + 6 integration), Runtime — `gwe-net` 95, `gwe-save` 26, `gwe-audio` 41,
`gwe-physics` 20 (+6 integration в каждом). Интеграция в приложение/`gwe-headless`
(создание наборов в `RegistryHub`, применение `patches/*.patch.toml` через `*_value`/`PatchLayer`,
консольные `registry_list`/`registry_owner`), Lua-модули `gwe.registry` и регистрация через
`gwe.*`, реальная интеграция пассов/постэффектов/сети/сейвов — оставшаяся часть API-2b/API-3.
Ограничения по группам: `gwe-alife` без `AreaRegistry`/`LevelLinkRegistry` (нет типов зон/переходов),
`gwe-ai` без имён Lua-модулей схем, `gwe-nav` не проверяет связи против `NavGraph`,
`gwe-world` `net_mask=0`/`snapshot=false` (в крейте нет пер-компонентных флагов),
`gwe-render` `RenderPassRegistry`/`PostFxRegistry` — только дескрипторы (без вставки в `FrameGraph`),
`DetailLayerRegistry`/`CameraModifierRegistry` не создавались; `gwe-net` без именованных RPC и
`Xoshiro256StarStar` (не реализован); `gwe-save` только секция `Lua`; `gwe-audio` источники/субтитры
пусты; `gwe-physics` builtins — документированные дефолты, бэкенды их пока не читают.

## Интеграция API-2b в приложение (сделано)

Наборы реестров API-2a/API-2b собраны в один `RegistryHub` при старте
`gwe` и `gwe-headless`. Кадровый путь реестры не трогает: создание — один раз
на старте (несколько сотен встроенных записей, доли миллисекунды, замер в
тесте `registry_app::tests::building_the_catalog_is_cheap`), дальше хабы
читает только консоль.

Общий механизм — `crates/gwe-headless/src/registry_hub.rs` (публичный модуль
`gwe_headless::registry_hub`, добавлена зависимость `gwe-headless` →
`gwe-registry`; `gwe-app` новых зависимостей не получил):

* `RegistryCatalog` — `RegistryHub` + диагностические «виды» (`RegistryView`)
  по каждому подреестру: имя набора, имя подреестра (берётся из самого
  реестра, `Registry::name`) и снимок `() -> Vec<RegistryRow>` (ключ + метка
  владельца `base`/`builtin:<id>`/`addon:<id>`/`unknown`). Типизированный
  `RegistryHub` (`TypeId` → `Arc<RwLock<T>>`) сам перечислить записи не может,
  поэтому виды строятся вместе с наборами;
* `insert_set` (ошибка хаба — в `issues`, не паника), `add_issues`,
  `view_registry`/`view_list`/`view_slot`;
* `summary()`, `summary_line()`, `list_lines(prefix)`, `owner_line(registry, key)`;
* `validate()` каждого набора, у которого он есть (`gwe-render`, `gwe-world`,
  `gwe-save`, `gwe-net`, `gwe-physics`, `gwe-alife`, `gwe-ai`, `gwe-goap`,
  `gwe-nav`, `gwe-audio`), вызывается при сборке; встроенные дефолты дают
  `0 issue(s)`. Ошибки уходят в `log::warn!` и в стартовую сводку, не паника.

Наборы и где создаются:

| Крейт | Набор | Hub-имя | Где |
|---|---|---|---|
| `gwe-core` | `CVarRegistry::with_engine_cvars` | `gwe-core.cvars` | headless + app |
| `gwe-items` | `ItemRegistries` | `gwe-items.registries` | headless (`empty`), app (`from_items` из уже загруженного `ItemRegistry`, конфиги предметов не читаются повторно) |
| `gwe-render` | `RenderRegistries::builtin` (9 подреестров) | `gwe-render.registries` | headless + app |
| `gwe-world` | `WorldRegistries::with_builtins` | `gwe-world.registries` | headless + app |
| `gwe-save` | `SaveRegistries::builtin` | `gwe-save.registries` | headless + app |
| `gwe-net` | `NetRegistries::builtin` | `gwe-net.registries` | headless + app |
| `gwe-physics` | `PhysicsRegistries::builtin` | `gwe-physics.registries` | headless + app |
| `gwe-alife` | `AlifeRegistries::with_builtins` / `from_dataset` | `gwe-alife.registries` | headless + app |
| `gwe-ai` | `AiRegistries::with_builtins` | `gwe-ai.registries` | headless + app |
| `gwe-goap` | `GoapRegistries::with_builtins` | `gwe-goap.registries` | headless + app |
| `gwe-nav` | `NavRegistries::with_builtins` | `gwe-nav.registries` | headless + app |
| `gwe-ui` | `UiRegistries::builtin` (widgets/screens/слот `ui.theme`/HUD-список) | `gwe-ui.registries` | только app (`crates/gwe-app/src/registry_app.rs`) |
| `gwe-input` | `InputRegistries::builtin` | `gwe-input.actions` | только app |
| `gwe-sound` | `SoundRegistries::builtin` | `gwe-sound.registries` | только app |
| `gwe-audio` | `AudioRegistries::builtin` | `gwe-audio.registries` | только app |

Итого 15 наборов в `gwe` (11 из `gwe-headless` + 4 набора приложения), 11 —
в `gwe-headless`. **Не создаются:** `ConfigRegistries` (`gwe-configs`),
`ClassRegistries` (`gwe-classes`), `DialogRegistries` (`gwe-dialogs`) — этих
крейтов нет в зависимостях `gwe-app`/`gwe-headless` (их данные грузит
игровой слой, а не приложение).

Старт: `gwe` печатает и пишет в лог строку
`registries: 15 set(s), N registry(ies), K record(s), 0 issue(s) | built in X.XX ms`
перед `--exec` (после загрузки предметов), `gwe-headless` — только
`log::info!` со сводкой и `log::warn!` на каждую проблему валидации
(stdout/CLI не меняется). Уровень `warn` по умолчанию сводную строку скрывает.

Консоль (`gwe-app/src/console_commands.rs` + `console_host.rs`):
`registry_list [prefix]` и `registry_owner <registry> [key]` — внешние
команды (`ConsoleHost::execute_external`), видны в `help` и автодополнении
`Tab`; в `gwe-headless` те же две команды добавлены в минимальный `--exec`
(`exec_line`, справка `help`). Формат вывода и ошибки — `docs/console.md` §5/§7.

Смена уровня: `RegistryHub` держит один экземпляр на тип реестра, поэтому
каталог пересобирается целиком — `RegistryApp::for_level(items, dataset)`
(в headless — `RegistryCatalog::for_level`): набор ALife берётся из
`LevelDataset` (`AlifeRegistries::from_dataset`), без датасета — builtins.
Старый каталог (хаб, наборы, виды) освобождается вместе с заменой, утечек
нет (проверено счётчиком сильных ссылок в тесте). Сейчас `gwe-app`/
`gwe-headless` сами `LevelDataset` не загружают (`gwe-sim::alife_bridge`
читает и сразу отпускает его внутри), поэтому старт идёт с builtins, а хук
готов для пути смены уровня.

Ограничения (следующие волны):

* **Data-патчи `patches/*.patch.toml` не применяются.** Загрузчика патчей в
  `gwe-app`/`gwe-headless` нет (`gwe-addon`/`AddonHost` — этап API-1b), а
  обратная запись `Value` в типизированную запись реестра (`*_value` — только
  проекция запись→`Value`) потребовала бы правок самих реестров API-2a/2b.
  Полу-костыль (патч в `Value` без применения к реестру) сознательно не
  делался: `PatchLayer`/`*_value` по-прежнему проверяются фикстурными тестами
  в крейтах-владельцах;
* Lua-модуль `gwe.registry` и регистрация через `gwe.*` (`gwe.cvars.register`,
  `gwe.ui.hud.register_widget`, ...) — отдельная волна; реестры пока
  read-only для Lua;
* реестры `gwe-configs`/`gwe-classes`/`gwe-dialogs` не подняты (нет в
  зависимостях приложения);
* выбор провайдеров слотов профилем (`[slots]`), `conflicts` профиля и
  горячая перезагрузка наборов не реализованы.

Тесты: `gwe-headless` — `registry_hub` (7 unit: состав набора, имена/владельцы/
записи, `registry_list`/`registry_owner` + ошибки, ошибка `insert_set`,
`for_level`, Send+Sync) и проверки команд в `minimal_executor_...`;
`gwe-app` — `registry_app` (6 unit: 15 наборов, встроенные записи приложения,
вывод команд, ошибки, стоимость сборки, пересборка) и два теста
`console_host` (`registry_commands_list_and_report_owners`,
`registry_commands_report_a_missing_hub`).

Запуск:

```
$env:CARGO_TARGET_DIR = 'D:\Games\gwe-targets\agent-api2b-app'
cargo test --offline -p gwe-app -p gwe-headless
```
