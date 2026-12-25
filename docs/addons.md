# Аддоны и плагины GWE: этап API-0 (фундамент)

Спека: `plans/45-addon-plugin-api.md` (этап **API-0** из §11.2). Этот документ — скелет
документации этапа API-0: что уже есть в коде, как это проверяется и что делается дальше
(API-1…API-6). Поведение существующих крейтов и приложения в API-0 **не менялось**: новых
зависимостей у `gwe-app`/`gwe-sim`/`gwe-lua-api` и т.д. нет, загрузчика аддонов ещё нет.

## Состав API-0

| Крейт | Что даёт | Зависимости |
|---|---|---|
| `crates/gwe-registry` | `Owner`, `Order`, `Registry<K,T>`, `ListRegistry<T>`, `ProviderSlot<T>`, `PatchOp`/`PatchLayer`/`AtomTrace`, `EventBus`, `HookRegistry`, `Scope`/`ScopeHandle`, `RegistryHub`/`RegistryRef` | только `std` |
| `crates/gwe-addon` | `AddonId` (реэкспорт из `gwe-registry`), модель манифеста `addon.toml` schema 1, парсер + валидатор с диагностиками, JSON-схема | `gwe-registry`, `toml` |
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

### `gwe-addon` (только манифест)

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

Фикстуры: `crates/gwe-addon/tests/fixtures/valid/` (6 шт., включая полный пример Приложения A
`demo_addon.toml`) и `tests/fixtures/invalid/` (21 шт. с ожидаемыми кодами ошибок в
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

## Как запускать тесты

```
# свои target-каталоги, офлайн; крейты не пересекаются с другими агентами
$env:CARGO_TARGET_DIR = 'D:\Games\gwe-targets\agent-api0'
cargo test --offline -p gwe-registry -p gwe-addon -p gwe-plugin-sdk
```

* `gwe-registry`: интеграционные тесты `tests/{ids_order,registry,list_slot,patches,events,hooks,scope_hub,thread_safety}.rs`.
* `gwe-addon`: юнит-тесты версий + `tests/{valid_fixtures,invalid_fixtures,schema_json}.rs`.
* `gwe-plugin-sdk`: `tests/{layout,header,c_abi,sdk}.rs`; для C-проверки нужен `gcc` в `PATH`
  либо в `GWE_GCC` (локально — `C:\Strawberry\c\bin\gcc.exe`).

Регенерация заголовка после правки `abi.rs`:

```
cargo run --offline -p gwe-plugin-sdk --bin gwe-plugin-sdk-gen
```

## TODO: следующие этапы (§11.2)

* **API-1. VFS-слои + загрузчик контента:** `Vfs` в `gwe-assets` (слои/индекс/private/алиасы/
  scoped-корни `$addon$`/`$addon_data$`/`$profile$`/`generation`), discovery (`--addon-dir`,
  профиль, `addon.lock`), semver-резолвер зависимостей (`required/provides/load_after/conflicts`),
  монтирование `content/`, декларативные data-патчи `patches/*.patch.toml` поверх `PatchLayer`,
  `addons_report.json`, конвертер `import-xray`, команды `addon_list`/`vfs_*`.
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
* **API-6. Экосистема:** `gwe-addon` CLI (`new/validate/lint/resolve/graph/pack/hash/doc`),
  опциональный адаптер `addons.*` (Q8), рендер-пассы/пост-эффекты и доп. хуки, адаптер каталога,
  генерация справочника API, `addon_perf`/аудит лимитов, шаблоны и примеры, обновление вики.

Открытые вопросы для API-1/API-4: формат `profile.toml`/`addon.lock` (API-1); сигнатуры
остальных групп `GweEngineApi` и семантика shadow-копий на Unix (API-4); лимиты реестров
(4096 записей/вид/аддон, 64 КБ на запись — §9.3) в `gwe-registry`/`gwe-addon` (API-2).
