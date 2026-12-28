# 45. API аддонов и плагинов GWE — полная спецификация

> **Статус на 28.12.2026 — Частично реализовано** · [Сводка](README.md#status) · `becdfb2`
>
> API-0/1a/2a/2b включают `RegistryApp`, реестры, VFS, разрешение зависимостей, lock-файл, импорт и SDK ABI v1.
>
> **Осталось**
>
> По 82 завершить `AddonHost` в игре и dedicated, жизненный цикл и изоляцию Lua, загрузчик нативных библиотек, совместимость в сети и сейвах, адаптер `addons.*`.
>
> Проверено по [`app/registry_app.rs:49`](../crates/gwe-app/src/registry_app.rs#L49), [`addon/resolve_order.rs`](../crates/gwe-addon/src/resolve_order.rs).

**Исходный статус документа:** проект (спека, без реализации; код движка не менялся).
**Дата:** 2026-12-25. **Репозиторий:** `gwe` (`plans/45-addon-plugin-api.md`).
**Связанные документы:** [`README.md`](README.md) (очередь), [`08-scripting.md`](08-scripting.md) (скрипты),
[`23-roadmap-waves13-16.md`](23-roadmap-waves13-16.md) / [`24-roadmap-waves17-20.md`](24-roadmap-waves17-20.md)
(подсистемы геймплея), [`25-network-mp.md`](25-network-mp.md) (D26/D27, сеть),
[`31-sdk-editors.md`](31-sdk-editors.md) (SDK/редакторы), [`38-clouds-and-weather.md`](38-clouds-and-weather.md),
[`39-cutaway-occlusion.md`](39-cutaway-occlusion.md), [`40-console-cvars.md`](40-console-cvars.md),
[`41-level-details.md`](41-level-details.md), [`42-external-shaders.md`](42-external-shaders.md),
[`44-full-saves-lua-hooks.md`](44-full-saves-lua-hooks.md) (сейвы).
**Изучено (только чтение, без правок):** вики мода xray-16 `gw-site/src/content/docs/wiki/addons/**` и
`plugins/**`; исходники `xray-16` (`xrAddonHost`, `xrCore/ContentPatches.*`, `xrCore/LocatorAPI.*`,
`xrGame/addon_*`, `xrScriptEngine`, `gw_plugins/events_meta.json`); история проектирования
`plans/addons_api_support/**`, `plans/addon_api_ideas/gaps_{lua,engine,plugin}.md`, `catalog/**`,
`addons_gwd`/`addons_users`; текущее состояние GWE — `gwe/README.md`, `gwe/docs/**`, `gwe/plans/**`,
`gwe/crates/**`, `gwe/samples/mods/**`.

**Обозначения статусов** (во всех таблицах ниже):

| Метка | Значение |
|---|---|
| **есть** | реально работает в GWE сейчас (проверено по коду/докам; указан файл/крейт) |
| **частично** | ядро/примитив есть, но не подключено к приложению или не покрывает спек |
| **надо** | надо добавить (в GWE этого нет) |
| **рефакторинг** | существующее надо перестроить под новый контракт |
| **не переносим** | сознательно не тащим из xray-16/gw-site (причина указана) |

Уровни этапов: `API-0 … API-6` (§11). Идентификаторы решений — `D45-1 … D45-14` (сводка в §12).

---

## 0. Кратко (TL;DR)

1. **Цель:** аддоны и плагины GWE — не «портированный Addons API xray-16», а **полноценная платформа
   расширения движка**: реестры и типизированные точки расширения во **всех** подсистемах, слоистая ФС с
   патчами/слиянием, шина событий и хуков с владельцами и откатом, обширный Lua API, стабильный
   версионируемый C ABI для нативных плагинов, встроенные подсистемы и игры на том же API
   (dogfooding), сохранения/сеть/детерминизм по умолчанию, нулевые накладные расходы без аддонов.
2. **Сейчас в GWE** есть только «кирпичи»: `AssetRoot` (один корень `gamedata`, без слоёв),
   read-only `ConfigDb`, `CVars`, контракт `gwe-script` (VM на своём потоке, батчи событий, sandbox
   `Trusted/Standard/Strict`, `VmLimits`, hot-reload с откатом), `LuaApi` с модулями `gwe.*`
   (`input/items/inventory/actor/events/classes/logic/ai/alife/trade/dialogs/cvars/save/ui/net`),
   ядро сейвов `GWESAVE\0` v1, сеть `gwe-net` (протокол v4, 15 сообщений), рендер (WGSL из
   `gamedata/shaders/gwe` + кэш), UI (`gwe-ui` retained + XML legacy), аудио, ввод.
   **Нет:** манифестов/загрузчика аддонов, VFS-слоёв и патчей, реестров/Owner-модели, шины событий
   движка, хуков движка, нативного ABI плагинов, Lua-модулей `gwe.addon/registry/hooks/events/fs/...`,
   подключения `gwe.save.*` к приложению, сериализации аддонов в сейвы/сеть.
3. **Эталон для сравнения:** gw-site (`addons/*`, `plugins/*`) + xray-16 — это зрелая, но
   **закрытая по точкам расширения** система: VFS-слои поверх готовой X-Ray ФС, DLTX/XMLOverride и
   слияние текстовых замен, ~233 функции Lua-фасада `addons.*`, 422-функциональный C ABI
   `GwpEngineApi`, 206 событий шины, жёстко перечисленные реестры с константными лимитами, ручные
   правки C++ на каждую новую точку, один общий Lua-стейт без профилей доверия и лимитов.
4. **GWE снимает ограничения** (полный список — §2.5): обобщённые типизированные реестры (`Registry<T>`,
   `ExtensionPoint`) вместо захардкоженных `addons.register_*`; данные-как-конфигурация (schema) +
   рантайм-регистрация на равных; владение и автоматическая отмена (scope аддона); libloading-плагины с
   кроссплатформенным C ABI v1; Wasm как sandbox-вариант; лимиты/бюджеты Lua на все вызовы; сейвы и
   сеть с аддон-секциями/манифестом контента; детерминированные RNG-потоки; hot reload с журналом
   отката; ноль накладных расходов без аддонов.
5. **Этапы:** API-0 (фундамент: реестры, манифест, ABI-заголовок) → API-1 (VFS-слои + загрузчик
   контент-аддонов) → API-2 (реестры всех подсистем + патчи данных) → API-3 (события/хуки/жизненный
   цикл + Lua API аддонов + sandbox) → API-4 (нативный ABI + SDK) → API-5 (сейвы + сеть + детерминизм)
   → API-6 (инструменты, каталог, конвертер, перф-аудит). Оценка — §11.5.
6. **Требуют решения владельца** (§12): формат манифеста (`addon.toml` TOML vs LTX), раскладка пакета,
   приоритет C ABI vs Wasm, модель доверия по умолчанию, нужен ли совместимый слой `addons.*`,
   очерёдность этапов относительно 23/44/SDK 31.

---

## 1. Цели, не-цели и принципы

### 1.1. Цели

| # | Цель | Критерий приёмки (высокоуровневый) |
|---|---|---|
| G1 | **Максимальная обширность**: через мод можно реализовать «почти всё» | для каждой подсистемы из §4 есть ≥1 точка расширения (декларативная и/или рантайм); сводная матрица §4 не содержит «нет» без объяснения |
| G2 | **Гибкость и открытость**: сторонний аддон расширяет точки расширения без правки движка | новый тип контента/события/хука/опции/экрана регистрируется из манифеста или кода; ключи не из закрытых enum; ни один список в движке не захардкожен там, где ожидается расширение |
| G3 | **Обратная совместимость API** с версионированием | аддон, собранный под `api_min = X`, продолжает работать на всех `X` того же «мажора»; ломающие изменения только со сменой мажора (правило semver как в Plugin API 0.1, §7.6) |
| G4 | **Детерминизм и мультиплеер** | фиксированный тик 60 Гц, RNG-потоки на аддона, порядок событий/хуков/реестров детерминирован; серверная авторитетность контента и интентов; аддоны делятся на required/optional в сетевой сессии |
| G5 | **Ноль накладных расходов без аддонов** | без аддонов горячие пути совпадают с текущими (нет аллокаций/ветвлений сверх одного `is_empty`/`Option`), замеры не деградируют (§9.5) |
| G6 | **Кроссплатформенность** (Windows/Linux/macOS) | весь контракт аддонов/плагинов не зависит от ОС/компилятора: C ABI v1 + `libloading` + каталог `native/<os>/<arch>/`; Lua/сеть/сейвы — общие |
| G7 | **Безопасность и уровни доверия** | trust-модель (`builtin/first_party/signed/local/untrusted`), capability-манифест, sandbox Lua/Wasm, безопасные пути (без `..`/выхода из корня), лимиты инструкций/времени/памяти, изоляция ошибок и падений |
| G8 | **Dogfooding** | база игры и встроенные игры (в т.ч. RTS-режим) сами регистрируют контент/правила/экраны/режимы через те же реестры; никаких приватных «серых» путей только для базы |
| G9 | **Пригодность для других жанров** | реестры уровней/спавнов/правил/режимов/камер/рендер-пассов не завязаны на STALKER-лексику (ALife); RTS/стратегия собирается как «игра-плагин/набор аддонов» |
| G10 | **Инструменты и экосистема** | `gwe-addon` CLI (new/validate/lint/pack/graph/convert), консольные диагностические команды, `samples/mods` с манифестами, генерация справочника API, совместимость с `catalog/` |

### 1.2. Не-цели (v1)

- **Не** переносим формат сохранений X-Ray (`.scoc`/`.scop`) и L2-контент X-Ray (Lua-скрипты
  xray-16, HLSL `.s`, `.xr`-шейдеры, UI-разметка X-Ray как нативная) — это уже решение GWE
  (`README.md` R7: L0+L1, L2 — нет). Для Lua-кода xray-16 допускается только **адаптер
  совместимости** ограниченного объёма (опционально, §6.6).
- **Не** делаем «горячую замену C++ кода движка» и патчинг бинаря; нативные плагины — только через
  C ABI v1.
- **Не** строим в этом плане полноценный **каталог/маркет/лаунчер** и **SDK/редакторы** — они
  ссылаются (план 31, `catalog/`); здесь только их контракт с аддонами.
- **Не** гарантируем безопасность нативных плагинов в процессе (они исполняются с правами
  пользователя): sandbox — только для Lua и Wasm-плагинов (§9.1).
- **Не** вводим скриптовый язык на каждый жанр: LuaJIT остаётся основным; Wasm/ELK/др. — отдельным
  вопросом (Q5).
- **Не** делаем «универсальный формат всего» (свой ECS-сериализатор и т.п.) — опираемся на
  существующие `gwe-world::snapshot`, `gwe-save`, `gwe-net`.

### 1.3. Принципы

| # | Принцип | Следствие для API |
|---|---|---|
| P1 | **Контракты превыше реализаций (R10)** | точки расширения объявляются в контрактных крейтах (`gwe-registry`, `gwe-addon`, `gwe-script`), адаптеры (`gwe-script-lua`, `gwe-render`, `gwe-rhi-wgpu`) — подключаются приложением |
| P2 | **Данные и код на равных** | декларативные записи (`[[content]]`, `[settings]`, `[[rules]]` в манифесте/данных) и рантайм-регистрация (`gwe.registry.*`, `api->register_*`) попадают в одни и те же реестры с одной моделью владения |
| P3 | **Владелец и scope** | каждая регистрация принадлежит `AddonId` (или `Builtin(ModuleId)`); выгрузка аддона = снятие всех его записей/хуков/подписок/таймеров одной операцией (scope/journal), без ручного `unregister` |
| P4 | **Открытые ключи, типизированные идентификаторы** | реестры индексируются `Id` (интернированная строка `Sym`/новый тип через `define_id!`), а не `enum`; закрытые enum допустимы только для фиксированных протокольных полей (например, `GweResult`) |
| P5 | **Явный порядок и детерминизм** | реестры/события/хуки обходятся в детерминированном порядке: `order: i32` → ранг аддона в порядке загрузки → `seq` регистрации; «порядок подписчиков не гарантируется» — только там, где явно написано (и по возможности не допускается) |
| P6 | **Ошибка аддона не роняет игру** | защищённые вызовы Lua (`pcall`/`catch_unwind`) по умолчанию; безопасные значения по умолчанию; счётчики ошибок и rate-limit лога; `strict`-режим для разработки (`--addon-strict`) |
| P7 | **Обратимость** | загрузка/выгрузка/перезагрузка аддона — транзакция с журналом: при ошибке на `load` регистрации аддона откатываются (`failed`), при `reload` — откат на прежнюю версию, если возможно (для Lua-модулей — уже есть, §2.1) |
| P8 | **Zero-cost без аддонов** | пустой реестр = ветвь «нет записей»; события не эмитятся, если нет подписчиков (`has_subscribers`); база не платит за возможности модов |
| P9 | **Безопасные пути** | VFS-нормализация (`..`, NUL, диски запрещены — уже есть в `gwe_assets::AssetRoot::normalize`); scoped-корни аддона (`$addon$`, `$addon_data$`) не выходят за границы; запись — только в `appdata`-каталог аддона и профили |
| P10 | **Явные capability** | манифест декларирует опасные возможности (`fs.write`, `fs.outside`, `net`, `process`, `native`, `input`, `ui`, `ffi`); движок проверяет их на границе API и при загрузке |
| P11 | **Наблюдаемость** | всё, что зарегистрировано, видно: `addon_list`, `registry_list`, `event_list`, `hook_list`, `vfs_list`, `addon_perf`, отчёт `addons_report.json`, зоны профайлера `addon/*` |
| P12 | **Один API для всех хостов** | приложение (`gwe`), headless/dedicated (`gwe-headless`), SDK (`gwe-sdk`, план 31) и тесты используют один и тот же `AddonHost`/API; различаются только набор активных подсистем |

### 1.4. Термины

- **Аддон (addon)** — пакет расширения с манифестом (`addon.toml`), владелец контента/кода.
- **Пакет/пакет расширения (package)** — папка аддона или упакованный архив (zip); после установки
  разворачивается в ту же раскладку.
- **Слой (layer)** — источник файлов VFS (база игры, слой аддона, слой провайдера, слой пака).
- **Провайдер (provider)** — аддон, выбранный для слота (альтернативная реализация подсистемы:
  меню, погода, HUD-тема, …), см. §3.4.
- **Пак (location pack)** — аддон, заменяющий мир/уровни (аналог `type = location` в gw-site).
- **Модуль (script module)** — Lua-единица аддона; **нативный плагин (plugin)** — бинарная
  библиотека аддона (`.dll/.so/.dylib`); Wasm-плагины исключены решением Q4 (§7.7).
- **Встроенный провайдер (builtin)** — подсистема движка/игры, зарегистрированная через тот же API с
  владельцем `Builtin(...)`.
- **Реестр (registry)** — таблица именованных записей одного вида с владельцами и порядком.
- **Точка расширения (extension point)** — объявленное место, куда можно зарегистрировать запись
  или подписаться (реестр, событие, хук, провайдер, схема данных).
- **Scope аддона** — набор всех регистраций/подписок/хендлов, принадлежащих аддону; снимается при
  выгрузке/перезагрузке.
- **Событие (event)** — факт в движке (типизированное или именованное), наблюдаемый/расширяемый.
- **Хук (hook)** — перехват вызова точки расширения (`before/after/around/replace`).
- **Панель/предел (budget/limit)** — ограничения времени/инструкций/памяти/счётчиков.

---

## 2. Анализ текущей спеки gw-site и реализации xray-16

### 2.1. Аддоны без C++ (gw-site `addons/*`)

**Манифест `addon.ltx`** (упрощённый LTX, UTF-8; секции `[addon]`, `[plugin]`, `[lua]`, `[private]`,
`[slot.<слот>]`, `[slots_declare]`, `[location]`; зарезервирована `[capabilities]`):

| Секция | Поля (проверено по `plugins/manifest.md`) | Назначение |
|---|---|---|
| `[addon]` | `id` (`a-z0-9_`, ≤64), `version` (MAJOR.MINOR.PATCH), `type` (`content/graphics/audio/script/ui/localization/library/location/total_conversion`), `depends` (id + условия версии `>= > <= < =`), `load_after`, `patches`, `conflicts`, `game_version` (тег релиза игры для дельты слияния), `game` (релизы, где работает), `api_min` | описание аддона, зависимости, совместимость |
| `[plugin]` | `name`, `api_min`, `required` (bool) | нативная библиотека `bin/<ОС>/<арх>/<name>.<ext>`; `api_min` наследует `[addon] api_min` |
| `[lua]` | `entry` (модуль `gamedata\scripts\<entry>.script`) | точка входа Lua-части |
| `[private]` | маски путей без значения (`textures\item\item_food.dds`) | файлы аддона, скрытые из общей ФС; видны только через алиас `@<id>` |
| `[slot.<слот>]` | `name`, `description`, `preview`, `files` (по умолч. `slots/<слот>/`), `entry`, `panel` | аддон — провайдер слота (накладывается только когда выбран) |
| `[slots_declare]` | `<id>.<имя> = <id строки>[, save_bound][, restart][, live]` | собственные слоты аддона; `live` — смена без перезапуска Lua |
| `[location]` | `save_compat` (int>0), `name`, `description`, `preview` | паспорт пака локаций (`type = location` + `gamedata\spawns\all.spawn`) |

**Раскладка аддона:** `addon.ltx` (обязателен), `gamedata/` (общий контент — тот же путь, что в
`gamedata` игры), `slots/<слот>/gamedata/` (набор провайдера), `bin/<ОС>/<арх>/` (плагин),
`merge/gamedata/` + `merge/targets.ltx` (фрагменты и отпечатки патча совместимости),
`.gw_merge/delta.json` (дельта слияния от каталога), `.gw_addon.json` (маркер установки лаунчера).
Архивы `.db`/`.xdb` внутри аддона **не монтируются**. Папки в корне аддона (не в `gamedata/`) не
монтируются (подсказка в логе). Скрытые и служебные имена (`Thumbs.db`, `.svn`, `*.pdb` и т.п.)
пропускаются; папки с именем на `@` на любой глубине `gamedata/` пропускаются (заняты алиасами).

**Обнаружение и подключение:** `-addon_dir "<путь>"` (можно многократно; такие аддоны включены
всегда); `<папка игры>\addons\` (алиас `$game_addons$`), если есть `appdata\addons.ltx` — только
перечисленные и включённые в нём; глубина поиска `addon.ltx` — один уровень; папки с точкой в
начале имени пропускаются. Файл `appdata\addons.ltx` (UTF-8, упрощённый LTX): `[addons]` /
`[addon.<id>]` (порядок, `enabled`, `trust` = `first_party|index|local`, `plugin_sha256`,
`plugin_consent`, `path`), `[slots]` (`<слот> = <id провайдера>`), `[conflicts]` (правила игрока
`pair:`, `file:`, `atom:`); игра и лаунчер дописывают только свои строки через временный
`addons.ltx.<pid>.tmp`. `trust` не пишется в манифест (его назначает лаунчер).

**Порядок аддонов** один на всё (плагины, слои ФС, DLTX/XMLOverride/строки, `on_load`):
основа — порядок обнаружения (`-addon_dir` по порядку ключей/имён подпапок; затем секции
`appdata\addons.ltx`; без списка — подпапки `addons\` по имени) → `depends` (зависимость раньше) →
`load_after` (мягко; при цикле — предупреждение, аддон встаёт первым) → из готовых раньше берётся
тот, кто раньше в основе. **Внимание:** у слоёв ФС аддон **ниже** в списке лежит **выше** и
побеждает при одинаковом файле; у Lua-реестров при равном имени побеждает **первая** регистрация
(т.е. аддон **выше** в списке) — противоположные правила (задокументировано в gw-site).

**Состояния:** аддон `active|failed|skipped|disabled|discovered`; плагин `none|loaded|inactive`
(«по требованию» для пака/провайдера слота) `|unavailable|crashed`. `addon_list` печатает строки
`<id> <версия> <состояние> type= plugin= lua= trust= dir= [reason=]`.

**VFS и конфликты** (`addons/files.md`): слои монтируются в индекс ФС; одинаковый файл — побеждает
верхний слой. Правила: `pair:` (аддон поверх аддонов), `file:` (файл отдаёт аддон/`core`),
`atom:` (атом слитого файла отдаёт аддон/`core`). Диагностика: `addon_file_winner`, `addon_pair`,
`addon_atom_winner`, отчёт `addons_report.json`.

**Патчи** (`addons/patches.md`):
- **DLTX**: файл `mod_<stem>_*.ltx` в той же папке, что целевой (только `$game_config$`); синтаксис:
  `![секция]` — правка существующей секции; `>ключ` — дописать/заменить элемент списка; `<` —
  удалить; `!![секция]` — удалить секцию; наследование секций и `#include` в самом патче;
  несколько одноимённых патчей из разных слоёв применяются по порядку слоёв.
- **XMLOverride**: `mod_<name>_*.xml` рядом с XML (UI), правка узлов по пути/атрибутам, `override="add"`.
- **Таблицы строк** (`text/<lang>/*.xml`) и `ui\textures_descr\` — по слоям, атом = id строки/текстуры.
- **Атомы и конфликты**: атом = ключ LTX-секции, узел XML, id строки, id ui-текстуры. Два владельца
  (не `base`), изменившие один атом, — конфликт (побеждает применённый последним; список —
  `dltx_conflicts`).
- **Патч совместимости** (`[addon] patches = a, b`): аддон-фрагменты в `merge/gamedata/` +
  `merge/targets.ltx`, работает только пока активны все перечисленные аддоны, грузится после них.
- **Черновики/инструменты**: `gw_merge` (вне игры; `plan`, `suggest`, `version`, …).

**Слияние замен одного файла** (`addons/files.md`): если несколько аддонов заменили один и тот же
`.ltx`/`.xml`/`.script` целиком, движок пытается слить по атомам (функции Lua, `local` верхнего
уровня, ключи LTX, узлы XML, строки); конфликт атома → правило игрока или ошибка; при
некомпилируемом результате — откат на файл победителя (`fallback`); строгий режим `-addon_strict`;
дельта для старой версии игры (`game_version`, `.gw_merge/delta.json`, `stale_delta`). **Ограничение:**
код верхнего уровня Lua (вызовы, `if … end`) построчно не сливается — при двух правках в одном месте
остаётся код одного аддона; Lua-модули из `require` не выгружаются.

**Слоты** (`addons/slots.md`): каталог слотов базы (`ui.main_menu`, `ui.loading_screen`,
`world.weather`, …), провайдер (аддон с `[slot.<слот>]`), выбор в `appdata\addons.ltx [slots]`,
`addons.slot_select`, `addons.slot_active`, `addons.slot_conflicts()`. Флаги слота: `save_bound`
(выбор привязан к сейву), `restart` (смена с перезапуском Lua), `live` (живая смена, только файлы
`configs\ui\`, `textures\ui\`, `textures\map\`, без `entry` и плагина; событие
`ui_on_slot_live_applied`). У провайдера может быть панель (`[slot.*] panel`,
`appearance_panel(slot, provider)`).

**Паки локаций** (`addons/location_packs.md`): `type = location` + `all.spawn`; вся `gamedata/`
аддона — мир пака, накладывается только пока пак активен; `[location] save_compat` в сейвах;
смена пака перечитывает уровни/спавны/конфиги; консоль и Lua.

**Lua-часть аддона** (`addons/lua.md`): файлы `gamedata/scripts/<entry>.script`; `on_load(ctx)` в
каждом новом Lua-состоянии (до построения меню/опций/ПДА), `on_unload(ctx)`, `on_register_classes(ctx)`
(до `on_load`, только классы), `on_game_start()` модулей в корне `scripts/` (после модулей базы),
`on_slot_active(slot, provider)`; `require` модулей из подпапок (`scripts.<...>` / `<имя>` с `.script`
/`.lua`); Lua-состояние пересоздаётся на старт игры/загрузку сейва/смену контента/выход; ошибки
ловятся на каждом аддоне отдельно; **защищённые вызовы колбэков** (`_gw_internal.protected_call`):
ошибка в хуке/условии/эффекте/бинде/колбэке окна не роняет игру, даёт безопасное значение
(`false`/`nil`/ничего) и пишет в лог со стеком (первые 3 ошибки полностью, дальше rate-limit);
`opts.unsafe = true` отключает защиту (для горячих хуков); корутины через защищённый вызов не
уступают (`attempt to yield across C-call boundary`); `addon_reload <id>` (только dev: `trust=local`,
`-addon_dir`, нет списка или `-addon_debug`): перенос данных сейва (`save_state`/`load_state`),
`on_unload`, снятие всех регистраций аддона, выгрузка/загрузка moduleов и плагина, `on_load`,
`on_game_start`/`load_state`, перестроение меню. Не перезагружаются: конфиги/XML/строки/текстуры,
классы фабрики, уже созданные окна/биндеры; `data_bus`-ключи переживают перезагрузку (аддон чистит
сам в `on_unload`); `plugin_reload <id>` перегружает только плагин.

**Поверхность Lua `addons.*`** (по `addons/lua_api.md`; подсчитано по именам вызовов — **~233**
`addons.<...>` функций/полей, плюс глобальные таблицы движка: `event_bus`, `data_bus`, `timer_bus`,
`plugins`, `addon_perf`, `addon_lua`, `addon_slots`, `level_pack`, `alife_save`, `addons.ui.*`):
условия/эффекты/схемы/бинды/классы; кнопки меню и треки; вкладки ПДА; опции окна настроек
(`options.register/register_tab/patch/get/set/get_tabs/...`); игровые режимы новой игры и правила
режима; испытания (challenges); маршруты; раскладки уровня (`layout_*`: точки/зоны/смарты/патрули/
декор/контуры/`layout_bound_on_enter` и т.п.); вкладки редактора фракций; панели окна «Оформление»;
HUD-виджеты и `hud_window(xml)`; уведомления; меню предмета; меню напарников; энциклопедия ПДА;
меню/клики карты ПДА; порядок инвентаря; достижения (свои файлы `configs\gw_achievements\<id>.ltx`,
реестры `register_achievement*`); консольные команды (`register_command`); группы клавиш
(`register_key_group`); ImGui-инструменты (`register_imgui_tool`, доступность `imgui_available`);
UI-кит мода (`addons.ui.screen/button/toggle/...`, `ui.*` только внутри `draw(ui, tool)`);
спавнер (`register_spawner_*`); смарты в рантайме; задания (`register_task`, слоты, функторы,
`tasks.*`); диалоги аддонов (`register_dialog`, `unregister_dialog`, `addon_dialogs`);
`addons.squads.*`/`companions.*`/`trade.*`/`relations.*`/`surge.*`; таймеры `addons.timer.*`;
замеры `addons.profile_*`; сохранение аддона в сейве `addons.state([id])` (таблица с
`save_state`/`load_state` модулей, `marshal`); межаддонный API `addons.export/import/exports/list/get/
is_loaded/is_failed/api_version/lua_entries/loading_addon` и `plugins.call/has/version`; хуки
`addons.hook/hook_before/hook_after/unhook/unhook_owner/list_hooks` (см. §5.7 сравнение);
`addons.user_data(id)` (файлы в `appdata` игры); `addons.slots()/slot_*`; `merges/merge_summary`;
`addons.has_engine_event`; `addons.mode_panel()` и др.

**Сохранения аддонов** (`addons/saves.md`): объекты аддона в сейве (движок знает владельца секции);
при загрузке сейва без аддона объекты пропускаются (`on_save_objects_skipped`,
`alife_save.skipped_objects()`); данные аддонов — `addons.state(id)` (обработчики `save_state`/
`load_state`, ключи `m_data`); слоты/паки сохраняются; запуск сразу в уровень.

**Публикация/каталог** (`addons/publishing.md`, `catalog/README.md`): валидатор (schema/поля
манифеста, `api_min` для кода, `game`, `type`, capabilities `[capabilities]`), сборщик индекса,
релизы/пакеты, подпись/хеши (в каталоге), режим автора в лаунчере. `GlobalWar/utils/gw_addon_tool`.

### 2.2. Плагины (gw-site `plugins/*`, Plugin API 0.1.0)

**Определение:** плагин — нативная библиотека (`.dll`/`.so`/`.dylib`) в аддоне (секция `[plugin]`);
Plugin API — C ABI `gwp_api.h` (+ C++ обёртка `gwp.hpp`). Документация: `plugins/api/*`
(`plugin`, `entry_point`, `events`, `events_list`, `core`, `services`, `world`, `npc`, `character`,
`goap`, `alife`, `level`, `objects`, `object_ext`, `items`, `inventory`, `binders`, `console`,
`timers`, `threads`, `storage`, `save`, `script`, `data`, `effects`, `feedback`, `imgui`, `logger`,
`info`, `ini`, `user_data`, `versioning`, `conventions`, `types`, `callbacks`, `patrol`, `squads`,
`smart_cover`, `npc_*` и др.).

**Поверхность C ABI** (`xrAddonHost/include/gwp/gwp_api.h`, 279 КБ): таблица `GwpEngineApi` —
**422** указателя на функции (подсчитано по объявлениям в структуре) + `gwp.hpp` (122 КБ,
обёртки `gwp::Plugin`, `gwp::EventView`, `gwp::BinaryWriter/Reader`, `gwp::Logger`, `gwp::Binder`,
`gwp::ImGuiTool`, `gwp::Ui`) и **206** описанных событий шины (`gw_plugins/events_meta.json`,
20 секций: встроенные события движка + скриптовые из `axr_main.script` и др.).

Группы функций (по заголовку):

| Группа | Примеры (реальные имена) |
|---|---|
| Ядро/лог/аддон | `log`, `log_set_level`, `addon_id`, `addon_version`, `addon_dir`, `engine_build_id`, `is_main_thread`, `is_debug_log` |
| События/шина | `event_id`, `event_subscribe`, `event_subscribe_ex` (throttle/пачки/`GWP_SUBSCRIBE_OBJECT`), `event_unsubscribe`, `event_declare(_ex)`, `event_emit`, `event_schema`, `event_has_subscribers` |
| Шина данных | `data_set` (флаг `GWP_DATA_PERSISTENT`), `data_get`, `data_erase` (владение префиксом `<id>/`) |
| Таймеры/время | `timer_start` (`GWP_TIMER_REAL_TIME`, `GWP_TIMER_PERSISTENT`), `timer_stop`, `timer_remaining`, `game_time_ms`, `game_time_factor` |
| Конфиги/ini | `ini_system`, `ini_open`, `ini_close`, `ini_generation`, `ini_section`, `ini_line_exists`, `ini_read_string/number/bool/vec3`, `ini_line_count/at` |
| Консоль/CVars | `cvar_exists/get_int/get_float/get_string/register_int/register_float/register_string/set_*`, `console_execute(_deferred)`, `console_command_register/unregister` |
| Объекты/мир/уровень | `object_*` (exists/section/name/class_id/visual/position/direction/is_alive/hit/bone_position/parent/death_time/luminosity), `actor_id`, `level_*` (present/name/time_parts/object_count/objects/vertex_*/ray_pick(_ex)/material_name/high_cover/low_cover/objects_in_radius), `graph_vertex_*`, `level_name_by_id/level_id_by_name/level_current_id`, `actor_set_direction`, `actor_change_level(_to)`, `object_teleport`, `object_explode`, `object_set_tip_text` |
| ALife/отряды/смарты | `alife_present`, `alife_object_*`, `alife_objects`, `alife_create(_ammo)`, `alife_release`, `alife_teleport`, `alife_set_switch_online/offline`, `alife_object_squad`, `alife_squad_*`, `alife_smart_*`, `alife_field_get/set`, `alife_update_hook_register/unregister`, `alife_squads_state`, `squad_create/remove/assign_smart/set_target/teleport/community/...`, `smart_find`, `story_object_id`, `object_story_id` |
| Персонаж/NPC | `character_money/give_money/transfer_money/rank/reputation/name/goodwill/attitude/relation/...`, `community_*`, `creature_condition/set/change`, `npc_best_enemy/best_danger/memory_time/...`, `npc_see/visibility_of/wounded/critically_wounded/in_smart_cover/...`, `npc_set_movement_type/body_state/mental_state/path_type/target_*`, `npc_set_sight_*`, `npc_add_animation(_at)/clear_animations/...`, `npc_set_item/aim_time/use_smart_covers_only/...`, `npc_dest_smart_cover_*`, `npc_current_enemy`, `patrol_*`, `smart_cover`-часть, `object_luminosity`, `character_*_talk` |
| Инвентарь/предметы | `inventory_find/items/transfer/drop/active_slot/activate_slot`, `item_state/animation_slot/set_attachable/attachable_enabled/condition/set_condition/ammo_*/magazine_size/has_upgrade/upgrade_count/at/install_upgrade/params`, `inventory_item_in_slot`, `npc_weapon_strapped/unstrapped`, `npc_best_weapon` |
| Зоны/физика/эффекты | `zone_inside`, `object_in_zone`, `physics_apply_impulse`, `object_set_visual`, `sound_play_at/2d/attached/stop/is_playing`, `particles_play_at/attach/stop/is_playing`, `pp_effector_add/remove/set_factor`, `cam_effector_add/remove`, `weather_get/set/_lock/_unlock/_locked`, `weather_fx_start/stop/playing/time`, `weather_rain_factor` |
| Биндеры/хранилище/GOAP | `binder_register/unregister/object_count` (`GwpBinderVTable`: spawn/update/offline/destroy; `on_update` пачками, stride; `on_save` ≤ лимита), `storage_handle/valid/key_*/get/set` (зеркало `db.storage[id]`), `evaluator_register/unregister/set_mode/stats` (режимы lua/native/shadow, флаги), `action_register/unregister/set_mode/stats`, `planner_create/destroy/add_evaluator/add_action/set_goal/update/current_action/evaluate` |
| Колбэки решений | `enemy_filter_register`, `patrol_extrapolate_register`, `callback_unregister`, `npc_enemy_filter_reset` |
| Скрипты/экспорт | `script_call`, `script_export`, `task_parallel_for`, `task_async`, `task_worker_count` |
| Сервисы | `service_register/unregister/get` |
| Сохранения | `save_write` (лимит 64 МиБ/аддон), `save_read`, `game_save`, `game_on_before_save` |
| Файлы профиля | `user_data_dir/read/write/lock/unlock/remove/list` (атомарная запись, lock до 5 с по умолчанию, макс. таймаут) |
| Фидбек | `news_send`, `hud_message(_hide)`, `hud_text_set/clear`, `translate`, `map_spot_add/remove/has/set_hint` |
| ImGui | `imgui_tool_register/unregister/set_open/is_open` + таблица `GwpImGuiApi` (виджеты) |

**Загрузка плагина** (`plugins/loading.md`): аддон с `[plugin]` → проверка `api_min` (аддона/плагина,
«мажор» = первое число с 1.0 или пара `0.x` до 1.0) → `trust` (`index` — плагин не грузится) →
поиск `bin/<ос>/<арх>/<name>.<ext>` → **теневая копия** в `appdata/cache/plugins/<id>/<name>_<size>_<mtime>_<sha12>.<ext>`
(+ `.sha256`) → проверка `plugin_sha256` (обязательна, если задан) и `plugin_consent` (для
`trust=local`) → `LoadLibrary`/`dlopen` → чтение экспорта `gwp_plugin_api_built` до вызова кода →
`gwp_plugin_init(GwpEngineApi*, GwpPluginDesc*)` → проверка `GwpPluginDesc` (`size`, `abi_major`,
`api_min`, `api_built`, `reserved=0`) → `loaded`. `-addon_rehash` пересчитывает SHA-256. Любой отказ
→ `required=false`: аддон `active` без плагина; `required=true`: аддон `failed`. Шаги 1–9 одни и
те же при старте, «по требованию», `plugin_reload`, после падения.

**Падения и перезапуск:** вызовы плагина защищены (исключения C++ — всегда, Windows SEH — только
внутри библиотеки плагина); падение останавливает **весь плагин**: снимаются подписки/биндеры/хуки
ALife/экспорты, нативные эвалюаторы/экшены возвращаются Lua, `state=crashed`; библиотека
выгружается в начале следующего кадра; автоперезапуск ≤2 раз за запуск игры (при следующем старте
игры/загрузке сейва/новой игре), затем — вручную `plugin_reload`. PDB для стека берутся из папки
плагина.

**Версионирование ABI** (`plugins/api/versioning.md`): `GWP_API_VERSION` упакована в `u32` (10 бит
MAJOR, 10 MINOR, 12 PATCH); правила «только добавления» (функции в конец `GwpEngineApi`, поля в
конец структур с `uint32_t size`, константы/флаги/события); `reserved=0`/неизвестные биты=0
отклоняются; массивы структур передаются со **stride**; структуры с `size`/`abi_major` читаются по
`min(size, sizeof)`; статические `static_assert` на смещения и размеры (64/32-бит); слот функции не
бывает `NULL`; `GWP_API_HAS(api, field)` для функций новее движка; удаление — только в новом мажоре;
сравнение результата с `GWP_OK`; `GwpEngineApi` и `GwpPluginDesc` проверяются по версии заголовков
сборки и по `GwpPluginDesc::api_built`.

**Сборка** (`plugins/build.md`, `quick_start.md`): CMake-функция `gw_add_plugin` (читает `api_min` из
`addon.ltx`, кладёт DLL в `bin/<ОС>/<арх>/`), MSVC-солюшен (F5), Linux/macOS через zig
(кроссплатформенные сборки), CI релизов; зависимости линковать статически (теневая копия — одна
библиотека, рядом с копией ничего не грузится).

### 2.3. Механика xray-16 (исходники, только чтение)

| Узел | Что делает (файлы) |
|---|---|
| `xrAddonHost/include/gwp/{gwp_api.h,gwp.hpp}` | C ABI Plugin API (только заголовки в репозитории `src/xrAddonHost/include`) |
| `xrGame/addon_host.{h,cpp}` (212 КБ) | хост плагинов: поиск аддонов, манифест, проверки версий/хешей/согласия, теневые копии, `LoadLibrary`/`GetProcAddress`, вызовы, падения/перезапуск, `addon_list`, `plugin_reload`, `addon_reload` |
| `xrGame/addon_content.{h,cpp}` (48 КБ) | монтирование слоёв ФС, `[private]`, алиасы `@<id>`, наборы слотов, обнаружение аддонов, отчёт `addons_report.json` |
| `xrCore/LocatorAPI.{h,cpp}` + `LocatorAPI_auth.cpp` | ядро X-Ray ФС с добавленными **слоями** (`fs_layer`, `layer`, `virtual_root`, `alias_root`, `private_names`, `mount_layer`, `unmount_layer`, `writable_layer_name`, `r_open_under`, `physical_path`) |
| `xrCore/ContentPatches.{h,cpp}` | DLTX/XMLOverride/строки/`ui\textures_descr`: `FindModFiles`, `OpenModFile`, `FileOwner`/`FileLayer`, атомы (`RecordAtom`, `AtomOwners`, `CollectConflicts`, `PrintAtoms`) |
| `xrGame/addon_merge.{h,cpp}` (64 КБ) | слияние замен одного файла по атомам, дельты, патчи совместимости |
| `xrGame/addon_lua_entry.{h,cpp}`, `addon_lua_console.cpp` | `[lua] entry`, жизненный цикл `on_load/on_unload/on_register_classes/on_game_start/on_slot_active`, защищённые вызовы, консоль Lua |
| `xrGame/addon_event_bus.{h,cpp}` (130 КБ) | шина событий: 206 событий, схемы аргументов, результат события, подписки Lua/плагинов, `event_list`, `event_trace` |
| `xrGame/addon_data_bus.cpp`, `addon_timers.cpp`, `addon_perf.cpp`, `addon_slots.{h,cpp}`, `addon_user_data.cpp`, `addon_storage.cpp` | шина данных, таймеры, профайл аддонов, слоты, файлы в appdata, зеркало `db.storage` |
| `xrGame/addon_binders.cpp`, `addon_goap.{h,cpp}`, `addon_goap_planner.cpp`, `addon_callbacks.cpp`, `addon_alife_hooks.cpp`, `addon_api_*.{h,cpp}` | биндеры, нативные эвалюаторы/экшены/планировщики, колбэки решений, хуки ALife, ~20 файлов C-API по подсистемам |
| `xrGame/addon_imgui_*.cpp`, `xrGame/addon_api_imgui.cpp` | ImGui-инструменты аддонов (C ABI + Lua-биндинг) |
| Lua-фасад в моде (вне движка) | `GlobalWar/gamedata/scripts/addons.script` + внутренние `gw_hooks/gw_options/gw_registry/gw_slots/...` (в `GlobalWar`, не в `xray-16`) |
| `gw_plugins/events_meta.json`, `gen_events_list.py`, `gen_plugin_api_index.py`, `wiki_site.py` | метаданные 206 событий (20 секций) и генерация страниц вики |
| `xrScriptEngine/**` | Lua-движок xray-16 (LuaJIT, `script_engine`, `ScriptExporter`, `script_callback_ex`, профайлер, дебаггер) |
| `xrGame/` Lua-биндинги (luabind) | `gwe.*` в GWE заменяет; в xray-16 экспорт C++ в Lua через luabind (`script_engine`) |

### 2.4. Сводная карта возможностей (категория → как в gw-site/xray-16)

| Категория | В gw-site/xray-16 (факты) | Чем ограничено в xray-16 |
|---|---|---|
| Манифест/пакет | `addon.ltx` упрощённым парсером, 9 секций, поля `depends/load_after/conflicts/patches/game/api_min`; раскладка `gamedata/`, `slots/`, `bin/`, `merge/` | нет схемной валидации версии, нет TOML/JSON-schema, нет каналов/профилей, `type` почти не влияет (кроме `location` и провайдеров слота), `[capabilities]` не читается движком |
| Обнаружение/профили | `-addon_dir`, `<game>/addons/`, `appdata/addons.ltx`; `trust` в списке лаунчера; `enabled` | список один на всё (LAUNCHER-owned), нет серверных профилей, trust ставит лаунчер (в движке только чтение), нет подписи |
| Зависимости/порядок | `depends` с версиями, `load_after`, `patches`, циклы → `failed`; порядок один на всё | порядок слоёв ФС инвертирован относительно Lua-реестров (ниже в списке = выше слой, но первый выигрывает у реестров) — источник путаницы; нет `provides`/виртуальных пакетов |
| VFS/файлы | слои поверх X-Ray индекса, `-addon_dir`, `slots/<слот>/`; `.db`/`.xdb` внутри аддонов не монтируются; `[private]` + алиас `@<id>` | ядро ФС — X-Ray (`LocatorAPI`, 122 КБ) с `Virtual/External` типами, `gamedata`-корнями, `$game_*$` алиасами; нет копирования-по-требованию, нет ресурс-скоупа аддона кроме `@<id>` |
| Патчи/слияние | DLTX (`mod_<stem>_*.ltx`, `![sec]`, `>`, `<`, `!![sec]`), XMLOverride, строки, атомы/конфликты, `addons_report.json`; слияние замен одного файла (атомы), дельта по `game_version` | слияние — эвристика над текстом (Lua верхнего уровня не сливается), ручные правила `atom:`; однофайловые базы (`particles.xr`, `shaders.xr`, `gamemtl.xr`) — только замена целиком; нет общих data-патчей (ключ/список) на уровне движка |
| Слоты/паки | каталог слотов + провайдеры + `live`-смена; `type=location` + `all.spawn` | выбор в одном `appdata/addons.ltx`, провайдеров можно много; `live` только для узкого класса файлов; смена = пересоздание Lua-состояния |
| Lua-часть/жизненный цикл | `on_load/on_unload/on_register_classes/on_game_start/on_slot_active`; пересоздание Lua-состояния; `addon_reload` (dev) | один глобальный Lua-стейт на игру, нет per-addon окружения/`require` по имени аддона, нет лимитов, ошибки реестров/классов/схем не защищены («полуработающий» аддон) |
| Lua API `addons.*` | ~233 вызова + 6 глобальных таблиц движка (`event_bus`, `data_bus`, `timer_bus`, `plugins`, `addon_lua`, `addon_perf`) | плоский фасад, захардкоженные реестры с константными лимитами (128 условий/действий, 64 селектора, 256 правил, 4096 команд, …); каждый новый реестр = правка C++ + Lua-фасада; нет capabilities у Lua |
| Хуки | `addons.hook*` (around/before/after/replace) на функции Lua-модулей/классов/глобалов; порядок `order`; `replace` один; `unsafe`; `addons.NIL` | только Lua-функции (C++-методы не хукаются), хуки на «уже сохранённые ссылки» не работают, хук на C++ метод класса невозможен; у игры нет типизированных хуков движка |
| События | `event_bus` (declare/subscribe/emit/schema/has_subscribers/list), `RegisterScriptCallback` (5-слотовая упаковка `name/subject/int/number/text` + событие `timer`); 206 событий | таблица событий и схем живёт в движке/метаданных; позиции не в событии (обход через `WorldView`/`gwe.entity_pos` аналог), порядок подписчиков не гарантирован, один результат на событие, нет типизированных аргументов в Lua (5 слотов) |
| Шина данных/таймеры | `data_bus` (`get/set/erase/has/keys/info`, `persistent`, владение префиксом `<id>/`), `timer_bus` (`start/stop/remaining/list`, `REAL_TIME`, `PERSISTENT`, до 16 args), `addons.timer` | глобальные имена без структуры, ключи-строки; `data_bus` хранит только числа/строки/bool/объекты/массивы |
| UI | X-Ray XML UI + свой HUD/виджет XML (`register_hud_widget`), кнопки меню, вкладки ПДА, опции, ImGui-инструменты аддонов; UI-кит Lua (`addons.ui`) | UI-движок X-Ray (XML, FXML, фиксированные пропорции), нет retained/адаптивных единиц/тем/брейкпоинтов, нет общего виджет-реестра; ImGui — окно «Аддоны» лаунчера-хоста |
| Рендер/шейдеры | только через плагин C++ (нет API шейдеров/пассов/материалов); ресурсы X-Ray (D3D11 `.s`/`.xr`) | жёсткая привязка к D3D11/X-Ray RHI; однофайловые базы; нет WGSL/препроцессора/кэша компиляции; добавить пасс/материал модом нельзя |
| Звук/анимации | ресурсы/банки X-Ray; звук из плагина (`sound_play_*`), NPC-анимации (`npc_add_animation*`) | звуковой движок X-Ray; нет банков/тем/микшера для модов; анимации — только OMF/скриптовые вызовы |
| Ввод | ключи через движок (`input_key_down/action_down/action_key`), группы клавиш аддонов (`register_key_group`) | нет action-реестра для модов (новые действия требуют C++), ключи — X-Ray `DIK_*` |
| Консоль/cvars | `console` (`cvar_*`, `console_execute`, `console_command_register`), свои команды аддона; `addon_list`, `plugin_reload`, `addon_reload`, `dlltx_conflicts`, `event_list`, `data_list`, … | cvar'ы X-Ray (`float/int/string`), нет владельцев/неймспейсов и хуков изменения; своя реализация консоли |
| Сохранения | формат X-Ray; `addons.state(id)`, `save_write/read` плагина, `game_save/game_on_before_save`, `on_save_objects_skipped` | нет секций/версий/миграций, нет контракта «аддон удалён/добавлен», Lua-таблицы маршалятся целиком, нет транзакций сейва |
| Сеть | **нет** (xray-16 — синглплеерный движок; в gw-site API сети нет) | нет авторитетности, репликации, согласования контента |
| Детерминизм | фиксированный тик X-Ray; RNG общий (`math.random`), порядок хуков/подписчиков зависит от порядка Lua-регистраций/Lua-состояния | нет потоковых RNG, нет детерминированного порядка подписчиков, пересоздание Lua-состояния меняет порядок, hot-reload ломает состояние |
| Плагины | C ABI `gwp_api.h` 0.1.0 (422 функции), `gwp.hpp`, загрузка с теневыми копиями/хешами/согласием, падения/автоперезапуск, `required` | ручная версия ABI; C++/CRT линковка (статические зависимости), нативные сборки под платформы; плагины каталога (`trust=index`) **не загружаются**; sandbox нет; механизм «только добавления» хрупок без регенерации |
| Плагины: сервисы/потоки | `service_register/get`, `task_parallel_for`/`task_async` (пул движка, ≤N задач), `script_call` в Lua, `script_export` | рабочие потоки движка X-Ray; нет полноценного async с Future/очередями; `script_call` ограничен вложенностью |
| Каталог/инструменты | `catalog/` (валидатор, сборщик индекса, `gw_addon_tool`, `gw_merge`), лаунчер (режим автора, установка, конфликты) | каталог и лаунчер вне движка; нет встроенного SDK/редактора, нет `cargo`-подобного CLI для аддонов; ImGui-плагины — единственный UI разработчика |
| Кроссплатформенность | движок — Windows/MSVC (Exe), плагины — Linux/macOS через zig/CI | GWE по R8 кроссплатформенный; API должен это учитывать с самого начала |

### 2.5. Конкретные ограничения xray-16 (что GWE снимает)

1. **Нет обобщённых реестров.** Все реестры — отдельные ручные функции `addons.register_*` в C++
   (`gw_registry`) с захардкоженными лимитами и типами; каждый новый вид контента/расширения (новая
   вкладка, новый тип задания, новая боевая система) требует правки C++ и Lua-фасада. В GWE —
   `Registry<T>`/`ExtensionPoint` в `gwe-registry` (§4), доменные крейты объявляют свои реестры,
   аддон регистрирует запись любого типа из манифеста или кода; лимиты — настраиваемые бюджеты, а не
   константы в коде.
2. **Один Lua-стейт и глобальное пространство.** Все аддоны делят глобалы одного Lua-состояния;
   ошибка/некорректная регистрация одного аддона может оставить «полузарегистрированное» состояние
   (частично защищено в `on_load`/`on_register_classes`, но схемы/классы/поля опций — нет). В GWE —
   изолированные модульные пространства аддонов, `AddonScope` с журналом регистраций и откатом,
   защищённые вызовы всех точек с единым механизмом.
3. **Нет лимитов и sandbox для Lua.** Нет лимитов инструкций/времени/памяти; `pcall` в скриптах мода
   запрещён правилами; нет capabilities. В GWE — `SandboxLevel` (`Trusted/Standard/Strict`),
   `VmLimits` (инструкции/время на вызов; уже есть в контракте `gwe-script`), плюс бюджеты на тик и
   память, capability-манифест и проверка на границе API (§9).
4. **События плоские и не типизированы в Lua.** 5-слотовый payload (`name/subject/int/number/text`),
   позиции читаются из снимка; порядок подписчиков не гарантируется; нет типизированных схем у Lua.
   В GWE — типизированные события движка (`GweEvent`-подобные enum/POD) **и** именованные события с
   JSON-схемой/типами аргументов, батчи на тик, детерминированный порядок (§5).
5. **Хуки только на Lua-функции и хрупкие.** Нельзя перехватить C++ методы/пассы/шаги симуляции;
   хуки `around/replace` требуют ручных правил `next`/`NIL` и уступают по производительности
   (30–150 нс на вызов). В GWE — типизированные хуки движка (`before/after/around/replace`) на
   точки расширения в Rust, плюс динамические Lua-хуки для совместимости; цена нулевая без хуков.
6. **VFS: слой поверх X-Ray индекса, не свои форматы.** Нельзя иметь несколько корней/виртуальных
   деревьев, ресурс-скоуп задан только `@<id>` и приватными масками; архивы внутри аддонов не
   монтируются; слияние — текстовое и эвристическое. В GWE — собственный `Vfs` с явными слоями,
   `scope_paths`, data-патчами и патчами-операциями (set/add/remove/append) на уровне реестров, плюс
   файловые патчи для X-Ray-совместимости.
7. **Однофайловые базы X-Ray** (`shaders.xr`, `particles.xr`, `gamemtl.xr`) — только замена целиком.
   В GWE форматы читаются из `gamedata` по файлам; материалы/шейдеры — внешние WGSL; реестры
   материалов/эффектов — открытые (§4).
8. **Рендер закрыт.** Нет API добавления пасса/пост-эффекта/материала/шейдера/камеры; в xray-16
   плагин может только вызывать готовые функции. В GWE — реестры рендер-пассов/пост-обработок/
   материалов/шейдеров/погодных эффектов/камер (на базе `gwe-rhi` FrameGraph, `gwe-render`), внешние
   WGSL с препроцессором и кэшем (план 42) — доступно аддонам (§4.8).
9. **UI-движок X-Ray закрыт.** Моды ограничены XML/FXML и парой виджетов. В GWE — свой retained
   `gwe-ui` (taffy/parley/swash), Lua-экраны (`gwe.ui`), реестр виджетов/тем/экранов/HUD-элементов;
   ImGui остаётся для инструментов SDK (инструменты аддонов — через API `gwe.ui`/SDK, §4.11).
10. **Сеть отсутствует в xray-16.** GWE уже имеет `gwe-net` (протокол v4, репликация, предсказание
    игроков, интенты/RPC; `gwe-net-session`), и API аддонов обязан сразу проектироваться под
    клиент-сервер: контент-манифест, авторитетность, детерминизм (§8).
11. **Сохранения X-Ray без секций/миграций.** GWE `gwe-save` уже имеет контейнер с секциями/версиями/
    CRC32 и ограничениями — аддоны получают секции с владельцем, версией и миграциями (§8.1).
12. **ABI плагинов ручной и хрупкий.** `gwp_api.h` растёт на 279 КБ и проверяется вручную
    (`static_assert`, `GWP_API_HAS`); нет генерации, нет Rust-обёртки, нет sandbox/Wasm-варианта. В
    GWE — ABI v1 с генерируемым заголовком/таблицей из одного Rust-источника (`gwe-plugin-sdk`),
    контрактными тестами раскладки, опциональным Wasm-вариантом (§7).
13. **Правила загрузки неоднородны.** Слои ФС и Lua-реестры имеют противоположный приоритет при
    равенстве; `trust=index` запрещает плагины; порядок подписчиков не гарантируется; горячая
    перезагрузка ограничена (не перезагружаются конфиги/классы/окна). В GWE — единые правила
    порядка/приоритета/отката (§3.3, §5.3), журнал транзакций и явные уровни перезагрузки
    (контент/скрипты/плагин/сеть).
14. **Каталог и лаунчер вне движка.** В GWE контракт манифеста один для движка/инструментов/
    каталога; утилиты — часть репозитория (`gwe-tools`, `gwe-addon`), валидатор и генерация доков —
    из одного источника схемы (§10).

### 2.6. Матрица «возможность gw-site → в GWE»

Колонка «Вердикт»: **сохранить 1:1** — переносим семантику как есть (через новый API, совместимо по
духу); **расширить** — переносим и обобщаем; **заменить** — другой механизм в GWE; **добавить** —
новая возможность, которой в gw-site нет; **не переносить** — сознательно отказываемся (причина).

| Возможность gw-site/xray-16 | Вердикт | В GWE |
|---|---|---|
| `addon.ltx` + секции/поля (§2.1) | заменить/расширить | `addon.toml` (D45-1) с тем же смыслом + версия схемы, стороны client/server, capabilities, схемы настроек, локализация-манифест; импорт из `addon.ltx` конвертером |
| `[plugin] name/api_min/required`, `bin/<ОС>/<арх>/` | сохранить 1:1 | те же поля/раскладка в `addon.toml`; `required`; расширение: `abi`, `api_min`, `entry`, `signature`, `capabilities` |
| `[lua] entry`, `on_load/on_unload/on_register_classes/on_game_start/on_slot_active` | расширить | то же + `on_enable/on_disable/on_reload/on_net_join/on_save/on_load_save`; фазы §5.1 |
| `depends`/`load_after`/`patches`/`conflicts`/`game`/`game_version` | расширить | те же (semver-диапазоны, `optional`, `provides`, `load_before`?), плюс `[dependencies] optional/enabled_by`, `content_hash`; `game_version` не нужен (нет дельт к базе: база версионируется через `engine` range) |
| `type` (9 значений) | расширить | `kind` (content/graphics/audio/script/ui/localization/library/location/total_conversion/custom) + теги каталога; `location` = `pack` |
| VFS-слои, `[private]`, алиас `@<id>`, `$game_*$` | расширить | `Vfs` со слоями, приватные маски, `@<id>`, scoped-корни `$addon$/<id>/`, `$addon_data$` (appdata), `$profile$`; без X-Ray `LocatorAPI` |
| `appdata/addons.ltx` (список, trust, slots, conflicts) | заменить | профиль `addons.toml`/`addon.lock` (D45-5) + выбор провайдеров слотов; совместимость чтения старого списка — конвертер |
| DLTX | расширить | два уровня: **data-патчи реестров** (set/add/remove/append) и **текстовые LTX-патчи** (совместимость с X-Ray-контентом: `mod_<stem>_*.ltx`) — §3.5 |
| XMLOverride | расширить | файловые XML-патчи (совместимость) + реестры UI-узлов/экранов (родной путь) |
| Патчи строк/`ui/textures_descr` | расширить | `LocRegistry` (строки/ключи/локали) с владельцами и патчами; `TextId` |
| Слияние замен файла по атомам, дельты, `gw_merge` | расширить/заменить | данные — data-патчи (без слияния текста); для legacy-контента — упрощённое файловое слияние по атомам (как опциональный слой совместимости) |
| Слоты и провайдеры, `live` | расширить | `SlotRegistry`/`ProviderRegistry<T>`; выбор в профиле; `live` как свойство точки расширения (без перезапуска) и `restart`-флаг |
| Паки локаций (`type=location`) | расширить | пак = аддон-слой с `pack`-секцией; реестры миров/уровней/спавнов/правил; сейв-совместимость `save_compat`; смена с перестройкой подсистем |
| Условия/эффекты/схемы/бинды (Lua) | расширить | реестры `ConditionRegistry`, `EffectRegistry`, `SchemeRegistry`, `KeybindRegistry`, `ClassRegistry`; декларативные записи + runtime; без лимитов-констант |
| Опции окна настроек (`addons.options`, `register_tab`) | расширить | `SettingsRegistry`/`SettingsSchema` (манифест `[settings]` + `gwe.settings.*`), вкладки/строки/колбэки, патч чужих опций (`patch`), хранение в профиле |
| Вкладки ПДА, кнопки меню, треки меню | расширить | реестры `PdaTabRegistry`, `MenuItemRegistry`, `MusicTrackRegistry` (декларативно/рантайм), без привязки к X-Ray UI |
| Игровые режимы новой игры и правила режима | расширить | `GameModeRegistry` + `RulesetRegistry` (типизированные правила, `game_mode_rule`-аналог), пригодно для RTS |
| Испытания (challenges) | расширить | `ChallengeRegistry` (свой/общий с режимами) |
| Маршруты/раскладки уровня (`route_*`, `layout_*`) | расширить | реестры данных уровня: точки/зоны/смарты/патрули/декор/контуры; мировые триггеры — `AreaRegistry`/`TriggerRegistry` |
| Вкладки редактора фракций, панели «Оформление» | расширить | `EditorPanelRegistry` (SDK), `AppearancePanelRegistry`; в GWE — общий `UiPanelRegistry` для экранов/панелей редакторов |
| HUD-виджеты, уведомления, энциклопедия, метки ПДА, меню предмета/напарников, меню/клики карты, порядок инвентаря | расширить | реестры `HudWidgetRegistry`, `NotificationRegistry`, `CodexRegistry`, `MapSpotRegistry`/`MapLayerRegistry`, `ContextMenuRegistry` (обобщённый для предметов/напарников/карты), `InventorySorterRegistry` |
| Достижения (свои файлы/реестры) | расширить | `AchievementRegistry` (условия/счётчики/источники событий); хранение в профиле/сейве |
| Задания (`register_task`, слоты, функторы, `tasks.*`) | расширить | `QuestRegistry`/`TaskRegistry` с типизированными целями/наградами/статусами (см. §4.5) |
| Диалоги аддонов | расширить | `DialogRegistry` + `DialogActionRegistry`/`DialogPredicateRegistry` (сейчас в GWE есть предикаты/действия, лимиты 128 — заменить реестром) |
| Спавнер, смарты в рантайме | расширить | `SpawnerActionRegistry`, реестры смартов/джобов (обобщённые `SpawnPoint`, `JobProvider`) |
| Напарники/отряды/торговля/отношения/выброс | расширить | реестры `CompanionRegistry`, `SquadRegistry`, `TradeRuleRegistry`, `RelationRegistry`, `SurgeRegistry` (или события) |
| Хуки `addons.hook*` | сохранить 1:1 (Lua) + расширить (движок) | Lua-хуки как совместимый механизм на Lua-функциях; типизированные хуки движка (`HookRegistry`) на точках расширения всех подсистем |
| Защищённые вызовы колбэков, `unsafe` | сохранить 1:1 | `protected` по умолчанию + `unsafe` опция (для горячих/корутин); плюс `catch_unwind` для Rust/ABI |
| `event_bus` (declare/subscribe/emit/schema) | расширить | `EventBus` движка: типизированные + именованные события, схемы, приоритеты, фильтры, батчи, throttle, owner; Lua-фасад `gwe.events.*` |
| `data_bus` | заменить/расширить | ключ-значение `DataBus` с неймспейсами (`<addon>/...`), типами, persistent, версиями; или `gwe.storage` |
| `timer_bus`, `addons.timer` | расширить | `TimerRegistry`: game/real/level time, persistent, owner, пауза, бюджет; `gwe.timer.*` |
| `plugins.call/has/version`, `script_export` | сохранить/расширить | `PluginRegistry` экспортов с типизированными сигнатурами/схемой; `gwe.addon.call(id, fn, ...)` |
| Lua API `addons.*` (~233) | расширить | модули `gwe.addon/registry/hooks/events/fs/cfg/timer/rng/save/net/ui/...` (§6); совместимый фасад `addons.*` — опциональный слой (§6.6) |
| `addons.user_data(id)` (файлы в appdata) | сохранить/расширить | `$addon_data$/<id>/` с скоупом, атомарной записью, лимитами; `gwe.storage.files.*` |
| `addons.state(id)`, `save_state/load_state` | расширить | секции сейва `addon.<id>.<name>` с версией/миграциями (§8.1) |
| `addon_reload`, `plugin_reload`, теневые копии, SHA-256/consent | расширить | `gwe-addon` загрузчик + `--addon-debug`, hot-reload с журналом отката; хеши/подписи — манифест/профиль (§3.7) |
| Plugin API: события/cvars/консоль/ini/объекты/уровень/ALife/NPC/инвентарь/персонаж/биндеры/хранилище/GOAP/эффекты/фидбек/потоки/сервисы/save/user_data/ImGui | сохранить по смыслу + расширить | ABI v1 `gwe_plugin_api.h` (+ Rust SDK) с теми же категориями, но типизированными/скоупными и без ручных лимитов; новые категории: VFS-слои/контент, реестры/расширения, рендер-пассы/материалы, ввод/действия, сеть/авторитетность, задачи/асинхронность, детерминированные RNG |
| `plugins.call` из Lua, `script_call` из плагина | сохранить | двусторонний вызов Lua↔плагин с проверкой типов/ошибок |
| Threads: `task_parallel_for`, `task_async` | расширить | `gwe.jobs`/`TaskGraph` + API `task_spawn` (work-stealing, результат на main-thread), бюджеты/лимиты |
| ImGui-инструменты аддонов (плагин) | заменить (частично) | сначала `gwe.ui`/SDK-оверлей (план 31); ImGui-инструменты аддонов в релизном `gwe` не тащим (SDK-бинарь) — исключение: dev-сборка/SDK |
| UI-кит Lua `addons.ui` | сохранить/расширить | `gwe.ui` (уже есть) + `gwe.ui.register_widget/screen/theme` |
| Каталог/валидатор/`gw_addon_tool`/`gw_merge` | заменить | `gwe-addon` CLI + JSON-schema манифеста; `gw_merge` не нужен (нет слияния текста как основного пути) |
| Доверие `trust` (first_party/index/local) + `plugin_sha256`/`plugin_consent` | расширить | уровни `builtin/first_party/signed/local/untrusted`; хеши/подписи в профиле/каталоге; consent-модель переносится |
| `[capabilities]` (не читалось) | расширить | читается и **проверяется** (§9.2) |
| X-Ray Lua-скрипты мода (`addons.*`, `RegisterScriptCallback`, `utils`, `xr_*`) | не переносить как натив | опциональный адаптер совместимости `gwe-compat-xray-addons` для части `addons.*`/`RegisterScriptCallback` (ограниченный список, §6.6) |
| X-Ray сохранения `.scoc/.scop`, `.db/.xdb` архивы, D3D-шейдеры `.s`, `.xr`-форматы | не переносить | своя ФС/сейвы/WGSL; только импорт контента утилитами (не в этом плане) |

---

## 3. Модель аддона (пакет, манифест, слои, жизненный цикл)

### 3.1. Пакет и манифест

**D45-1 (предложение, Q1):** манифест — `addon.toml` (TOML 1.0, UTF-8), один файл в корне папки
аддона; строгая схема с полем `schema = 1`; опубликованная JSON-Schema (`schemas/addon.schema.json`)
— единый источник для валидатора, `gwe-addon`, IDE и генерации документации. Причина: TOML
читается человеком, стандартен для Rust-экосистемы, не требует собственного парсера и позволяет
вложенные таблицы/массивы таблиц (у LTX их нет). `addon.ltx` xray-16 **не** грузится напрямую:
конвертер `gwe-addon import-xray` (§10.4) переводит его в `addon.toml` + раскладку.

**D45-2 (предложение, Q2):** раскладка пакета:

```text
<id>/                              папка аддона; имя папки не обязано совпадать с id
  addon.toml                       манифест (обязателен)
  content/                         слой контента: виртуальный корень = корень gamedata игры
    configs/  textures/  meshes/  sounds/  scripts/  ui/  levels/  spawns/  ...
  patches/                         data-патчи реестров (*.patch.toml) — §3.5
  scripts/                         Lua-модули аддона: <модуль>.lua (namespace <id>/<модуль>)
  native/<os>/<arch>/<name>.<ext>  нативный плагин (windows|x64 -> .dll, linux -> .so, macos -> .dylib)
  loc/<lang>.toml                  строки локализации аддона (или в content/configs/text/<lang>/)
  docs/README.md                   описание для каталога/мастера установки
```

- Слой контента — `content/` (а не `gamedata/`): корень виртуальной ФС игры — `gamedata`; то же
  соответствие, что `gamedata/` аддона в gw-site, но без коллизии с `gamedata` внутри `gamedata/`.
  Для обратной совместимости загрузчик **не** монтирует `gamedata/` в новом формате (конвертер
  перекладывает в `content/`).
- Имена файлов/папок: регистр сохраняется; сопоставление в VFS — без учёта регистра (как
  `gwe-assets::AssetRoot::find`), поэтому два файла, различающиеся только регистром, — ошибка
  манифеста/контента (предупреждение + победитель по порядку).
- Архивы: zip-пакет разворачивается установщиком; `.db/.xdb` (X-Ray) не поддерживаются; допускается
  собственный `content.zip` (опционально, этап API-6, Q2).

**Поля `addon.toml`** (полный набор; статус «надо» — всё, кроме идей из §2):

| Секция/поле | Тип | Обязательно | Смысл |
|---|---|---|---|
| `schema` | int = 1 | да | версия схемы манифеста |
| `[addon] id` | string `[a-z0-9_]{1,64}` | да | уникальный id (namespace реестров, конфигов, ключей, модулей) |
| `[addon] name` | string или loc-id | да | отображаемое имя (в каталоге/списке; локализуется через `loc/<lang>.toml`) |
| `[addon] version` | semver `MAJOR.MINOR.PATCH` | да | версия аддона (для зависимостей/сейвов/каталога) |
| `[addon] kind` | enum + `custom` строкой | да | `content|graphics|audio|script|ui|localization|library|location|total_conversion|<custom>` (как `type` gw-site; поведение зависит только от секций, не от `kind`) |
| `[addon] description` | string | нет | описание (допускается loc-id) |
| `[addon] authors` | array<string> | нет | авторы |
| `[addon] license` | string (SPDX) | нет | лицензия |
| `[addon] api_min` | semver | да для кода | минимальная версия Addon API (Lua/реестры), правило «мажора» §7.6 |
| `[addon] engine` | semver range | да | совместимые версии движка GWE (`>=0.1 <1`, `^0.2`, …) |
| `[addon] sides` | `shared|client|server` (по умолч. `shared`) | нет | где грузится: `client` — только клиент/сингл, `server` — только хост/выделенный сервер, `shared` — везде |
| `[addon] priority` | i32 (0) | нет | приоритет при равном порядке загрузки (больше — позже/выше; см. §3.3) |
| `[addon] save_compat` | u32 (1) | нет | версия формата данных аддона в сейве (несовместимые изменения → инкремент; §8.1) |
| `[addon] pack` | bool / `[pack]` | нет | аддон — «пак» мира/локаций (аналог `type=location`): слой монтируется только когда пак активен; `[pack] name/description/preview` |
| `[dependencies] required` | array<string> | нет | `id`, `id >=1.2.0`, `id >=2 <3` (semver-диапазоны) |
| `[dependencies] optional` | array<string> | нет | если установлен — порядок/фичи; отсутствие не ошибка |
| `[dependencies] conflicts` | array<string> | нет | несовместимые (игрок/лаунчер не ставит пару; движок грузит и предупреждает) |
| `[dependencies] load_after` | array<string> | нет | мягкий порядок (после перечисленных, если активны) |
| `[dependencies] load_before` | array<string> | нет | мягкий порядок до перечисленных (новое, симметрично `load_after`) |
| `[dependencies] provides` | array<string> | нет | виртуальные пакеты/возможности (`ai.scheme.api@1`) для зависимостей без жёсткого id |
| `[[content]] path` | string (относительный) | нет | каталог слоя (по умолчанию `content/`); можно несколько (`content/`, `content_hd/`) с `priority` |
| `[[content]] priority` | i32 (0) | нет | порядок внутри одного аддона (по умолчанию порядок объявления) |
| `[[content]] private` | array<string> масок | нет | приватные файлы (скрыты из общей ФС, видны через `@<id>`/scope аддона) |
| `[[content]] exclude` | array<string> масок | нет | исключить из слоя (перекрытие для base-контента) |
| `[lua] entry` | string (`<id>_main`) | нет | точка входа Lua-части (модуль `scripts/<entry>.lua`); правила имени: начинается с `<id>_` или равно id |
| `[lua] modules` | array<string> | нет | дополнительные модули, автозагружаемые после `entry` (иначе — `require`) |
| `[[lua.context]]` | таблица | нет | отдельные entry на стороны (`client`/`server`), если `sides = shared` |
| `[plugin] name` | string | нет | имя библиотеки (без расширения) в `native/<os>/<arch>/` |
| `[plugin] abi` | int (1) | нет | версия нативного ABI |
| `[plugin] api_min` | semver | нет | минимальная версия Plugin API (по умолч. `[addon] api_min`) |
| `[plugin] required` | bool (false) | нет | `true` — без плагина аддон `failed` |
| `[plugin] entry` | string (`gwe_plugin_init`) | нет | имя экспорта точки входа (по умолч. стандарт) |
| `[capabilities]` | таблица bool/array | нет | декларация опасных возможностей (§9.2): `fs_write`, `fs_outside`, `net`, `process`, `ffi`, `input`, `ui`, `native`, `console`, `save`, `threads` |
| `[settings]` | array таблиц | нет | схема настроек опций окна (`id, type, default, min, max, enum, label, description, scope, order, requires`) — §4.11 |
| `[save] sections` | array<string> | нет | имена секций сейва аддона (версии/миграции; §8.1) |
| `[config]` | таблица | нет | переопределения/схемы конфигов (`patches`/`schema`), §3.5 |
| `[locales]` | array<string> | нет | поддерживаемые языки (`rus`, `eng`, …) и файлы в `loc/` |
| `[catalog]` | таблица | нет | метаданные каталога: `tags`, `homepage`, `preview`, `changelog`, `released`, `game` (релизы игры GW при экспорте в каталог) — §10.4 |
| `[integrity]` | таблица | нет | `content_hash` (алгоритм+значение), `signature` (ed25519, будущее), `signed_by` |

Валидация манифеста: ошибки схемы → аддон `failed` с причиной в логе (`! [addon:<id>] manifest: ...`) и
в отчёте; неизвестные ключи — ошибка в `strict` и предупреждение в `relaxed` (по умолчанию —
предупреждение, чтобы новые поля не ломали старые движки; поле `schema` выше поддерживаемой —
`failed`). Поля `trust` в манифесте **нет** (доверие назначает установщик/профиль, §9.1).

### 3.2. Идентичность, версии, пространства имён

- `AddonId` — интернированный id (≤64 ASCII, `a-z0-9_`), сравнение по строке без учёта регистра;
  в реестрах id записей аддона рекомендуется с префиксом `<id>_` / `<id>.`; движок предупреждает о
  «безымянных»/чужих префиксах (как `addons.*` rule), но не запрещает.
- Версии — semver: `addon.version` (свой), `api_min`/`engine` (диапазоны). «Мажор» для `api_min`
  определяется так же, как в Plugin API 0.1: для `1.x.y`+ — первое число, для `0.x.y` — пара `0.x`.
- Пространства имён, принадлежащие аддону (защищаются): id записей реестров (по умолчанию
  `<id>_...`), имена cvar'ов (`<id>_*`), модули Lua (`<id>/<module>`), события (`<id>.<name>`),
  ключи данных (`<id>/...`), файлы профиля (`$addon_data$/<id>/...`), экспорты плагина
  (`<id>.<fn>`), секции сейва (`addon.<id>.<name>`).
- Одинаковый `id` у двух найденных аддонов: первый по порядку обнаружения, второй `skipped`
  (`duplicate id`), как в gw-site.

### 3.3. Граф зависимостей и порядок загрузки

**Алгоритм (детерминированный, «как gw-site, но с едиными правилами»):**

1. Собрать кандидатов: `--addon-dir` (порядок ключей, внутри — порядок имён подпапок с `addon.toml`),
   затем установленные в профиле (`profile.toml`: порядок записи, `enabled`, `trust`, `path`).
   Папки с точкой в начале имени пропускаются (кроме явного `path`).
2. Проверить манифесты (`schema`, поля, имена файлов) → ошибки: `failed`.
3. Разрешить `dependencies.required`: отсутствие/выключенный/упавший/неподходящая версия/цикл →
   `failed` с точной причиной (`missing dependency 'x'`, `dependency 'x' is version 1.1.0, needed >=1.2.0`,
   `dependency cycle among: a, b`). Зависимые от `failed` — тоже `failed` (транзитивно).
4. `provides` даёт виртуальные пакеты: зависимость по имени виртуального пакета разрешается в
   единственного/нескольких провайдеров (если несколько — конфликт `ambiguous provider`; для
   провайдеров объявляется `order`/`load_after`). **Отличие от gw-site:** нет неявных зависимостей.
5. Топологическая сортировка с детерминированным тай-брейком:
   `depends` (жёстко раньше) → `load_after`/`load_before` (мягко; при цикле — предупреждение,
   «первый из ожидающих») → `priority` (больше — позже) → порядок обнаружения (раньше — раньше).
   Итоговый **ранг загрузки `rank = 0..N-1`**: **ранг больше — аддон выше** (побеждает в слоях ФС,
   его регистрация в реестре при равном `order` имеет приоритет **позже** регистрации более
   низкого ранга; см. правило единого порядка ниже).
6. Отдельно — **порядок регистраций Lua/реестров** при равном `order`: `rank` (больше — выше) →
   `seq` (позже — выше). То есть **один и тот же аддон** «выше в списке» побеждает и в файлах, и в
   реестрах. Это осознанное исправление противоречия gw-site (там слои ФС «ниже = выше», а реестры —
   «первый побеждает»); для совместимости с адаптером `addons.*` предусмотрена настройка инверсии
   (§6.6).
7. Ошибка в любом шаге: аддон получает состояние `failed` и не участвует в слоях/реестрах; его
   регистрации в чужом `scope` не остаются (откат журнала).

**Состояния аддона:** `discovered` → `validated` → `active` | `failed` | `skipped` | `disabled`
(+ производные для фронтенда: `reloading`). Плагин: `none|loaded|unavailable|crashed|pending`.

**Профили/наборы (D45-5):** «профиль аддонов» — файл (`<root>/addons/profile.toml` или
пользовательский `--addon-profile <file>`), перечисляющий установленные аддоны в порядке,
`enabled`, `trust`, `path` (для папок разработки), выбор провайдеров слотов
(`[slots] <slot> = <provider-id>`), правила конфликтов (`[conflicts] pair/file/atom = winner`),
активный пак (`pack = <id>` или в `[slots] world = <id>`). `<root>/addons/addon.lock` (генерируется
установщиком/`gwe-addon resolve`) фиксирует граф, версии и `content_hash` для воспроизводимости и
сетевого согласования (§8.4). Для сервера профиль обязателен (сеть: required/optional).

### 3.4. VFS: слои, приватные файлы, aliases, scoped-пути

**Сейчас:** `gwe-assets::AssetRoot` — один корень `gamedata` (`read/read_text/find/exists/list_dir/
normalize`; `..`/NUL/диск-префикс отклоняются; регистр — без учёта). Слоёв, монтирования, алиасов нет.

**Надо (рефакторинг `gwe-assets`):** `Vfs` — упорядоченный стек слоёв + индекс.

```rust
pub struct Vfs { layers: Vec<Layer>, index: RwLock<VfsIndex>, generation: u64 }
pub struct Layer {
    pub id: LayerId,                 // Base | Addon(AddonId) | Provider { addon, slot } | Pack(AddonId)
    pub owner: Owner,                // Builtin(..) | Addon(..)
    pub rank: u32,                   // порядок загрузки; больше — выше
    pub order_in_addon: u32,
    pub root: PathBuf,               // content/ | слот | ...
    pub virtual_prefix: String,      // обычно "" (корень gamedata)
    pub writable: bool,              // только appdata-слой профиля (не аддон)
    pub private_masks: Vec<Mask>,    // [private]/[[content]].private
    pub alias: Option<String>,       // "addon:<id>" -> $addon$/<id>
}
pub trait VfsView {                  // read-only handle, дешёвая копия
    fn open(&self, vpath: &str) -> Result<VfsFile, VfsError>;
    fn stat(&self, vpath: &str) -> Option<VfsMeta>;      // owner, layer, size, hash?
    fn list(&self, vdir: &str) -> Result<Vec<VfsEntry>, VfsError>;
    fn resolve_opt(&self, vpath: &str) -> Option<Winner>;// кто отдаёт файл и почему
    fn generation(&self) -> u64;
}
```

**Семантика:**
- Виртуальные пути — `/` (принимается `\`), относительные от корня `gamedata`; нормализация —
  строгая (как `AssetRoot::normalize`); выход за корень невозможен.
- Побеждает файл слоя с **наибольшим** `(rank, order_in_addon)`; при равенстве — более поздний
  слой; для `base` — обычный файл `gamedata` (слой 0). Победитель и проигравшие фиксируются в
  индексе (`VfsIndex`), доступны через `vfs_list`/`vfs_owner` и `addons_report.json`.
- **Приватные файлы** (`private_masks`): не видны в общем виртуальном пространстве; видны только
  через сам слой аддона и алиас `$addon$/<id>/...` (для аддонов — `@<id>`-совместимый префикс) и
  `$addon$/<id>/@private/...` внутри кода аддона. Ссылки моделей OGF→текстуры: при загрузке модели
  аддона имена текстур, попавшие в его `private`, разрешаются в слой аддона (аналог алиаса `@<id>`
  из gw-site §2.1/14 планов) — реализуется в загрузчике моделей `gwe-assets-xray`/`gwe-anim`
  (рефакторинг ресолвера ресурсов: `ResourceResolver` с текущим слоем загрузчика).
- **Scoped-корни для кода аддона:** `$addon$/<id>/<path>` (слой аддона, чтение), `$addon_data$` —
  запись/чтение `appdata/addons/<id>/` (создаётся лениво, изолирована, лимиты), `$profile$` —
  `appdata/` игры (доступ по capability). Пути других аддонов запрещены (кроме явного
  `$addon$/<other>` по capability `fs.outside`).
- **Изменяемый слой профиля** (`writable`): запись идёт только в `appdata/`-оверлей (не в исходные
  папки аддонов); используется для конфигов/сохранений настроек, если подсистема пишет через VFS.
- **Архивы**: опциональный `content.zip` (если включено) читается как слой; `.db/.xdb` не
  поддерживаются.
- **Кэш индекса**: при изменении набора слоёв/файлов `generation++`; производные кэши (списки
  каталогов, ресолв шейдеров/моделей, `ConfigDb`) зависят от `generation` и сбрасываются.
- **Конфликты**: `addons_report.json` (JSON-схема: `schema`, `engine`, `addons[] { id, version, state,
  rank, kind, sides, trust, plugin{state,reason}, lua{entry,state}, deps[], load_after[], conflicts[],
  files{owner,winner}, content_hash }`, `vfs{conflicts[] {path, winner, losers[]}}`). Правила
  профиля/[conflicts] переопределяют победителя (`pair/file/atom`), изменения применяются при
  пересборке набора (в меню/на старте; live — только без затрагивания Lua-состояния).

### 3.5. Патчи и слияние: данные и тексты

В GWE **основной** способ изменения чужих данных — **data-патчи реестров** (типизированные, с
владельцами, применимые к рантайм-изменениям и к перезагрузке), а **файловые патчи** — слой
совместимости с X-Ray/LTX/XML-контентом.

**A. Data-патчи (надо).** Единый тип операции (в `gwe-registry::patch`):

```rust
pub enum PatchOp {
    Set(Value),                 // заменить значение/запись целиком (или поле)
    Merge(Value),               // рекурсивно слить таблицы (set/append полей)
    Append(Value),              // добавить элемент в список
    Prepend(Value),
    Remove,                     // удалить запись/поле/элемент (по id/ключу/значению)
    Replace(Value),             // алиас Set для не-табличных
}
pub struct Patch {
    pub target: RegistryKey,     // напр. "items.section:wpn_ak74" или "registry:items" + id
    pub op: PatchOp,
    pub owner: Owner,
    pub order: PatchOrder,       // ранг + seq
    pub condition: Option<Predicate>, // напр. "if addon x active", "if cvar ..."
}
```

- Патчи могут лежать в `patches/*.patch.toml` (декларативно: `[[patch]] target = "items:wpn_ak74"
  set.cost = 15000`) и регистрироваться в коде (`gwe.registry.patch(...)`, `api->registry_patch`).
- Цель патча — **запись реестра** (`<registry>:<id>`), а не «секция файла»: аддон может патчить
  данные базы и других аддонов, не зная, из какого файла они пришли (это же снимает проблему
  «однофайловых баз» xray-16). Запись имеет `owner`; цепочка изменений атома (`field`) хранится в
  метаданных (`AtomTrace { registry, id, field, owners[] }`) — для диагностики конфликтов и
  правил `atom:`/`field:`.
- Порядок применения: `rank` аддона → `seq` патча; для записей-списков с `order`/`priority` —
  сортировка. Конфликт (≥2 владельца изменили одно поле, все `!= base`) — не ошибка: побеждает
  последний, но фиксируется в `conflicts[]`; `--addon-strict` / профиль может запретить конфликт.
- Патчи применяются к «сырому» слою данных (до построения типизированных реестров) и/или к
  рантайм-записям (после) — семантика: **реестр = слой данных (файлы) → patch-слой (по порядку) →
  типизированное представление**; при перезагрузке набора реестры пересобираются из источников.
- Для структур с `Merge` важно иметь схему (schema) записи: неизвестные поля сохраняются
  («open data»), но не типизируются, пока подсистема их не прочитает (ошибка конфигурации —
  предупреждение).

**B. Файловые LTX-патчи (X-Ray-совместимость, надо).** Для legacy-контента, мигрированного
конвертером, и для текстовых конфигов, которые подсистема читает как текст: поддерживается
упрощённый диалект `mod_<stem>_*.ltx` из gw-site (DLTX: `![секция]`, `![секция]:base`, `>ключ`,
`<ключ`, `!![секция]`, `override="add"` для XML) на уровне **слоя патчей** VFS: файлы `*.patch.ltx`
и `mod_*.ltx` в `patches/<та же папка>/`. Патч применяется к целевому файлу после сборки слоёв,
результат виден в `Vfs` (виртуальный файл «патченый»), с `AtomTrace` (ключ/узел XML/id строки) и
конфликтами как в gw-site. Слияние замен **целых файлов** (эвристический merge текстов) в GWE
**не** является основным путём: конвертер переводит заменённые `.ltx` в DLTX/`[[patch]]`, а
заменённые Lua-модули — в модули аддона с хуками/событиями; если файл реально заменяется целиком —
он просто побеждает в слое и виден как конфликт файла (это прозрачно). Опциональный «merge по
атомам» для Lua-скриптов — только в адаптере совместимости (§6.6), не в ядре.

**C. Строки/локализация.** `LocRegistry` (`StringId -> { owner, lang -> text, sources[] }`):
строки из `content/configs/text/<lang>/` слоёв + `loc/<lang>.toml` аддонов; патчи строк —
`[[patch]] target = "loc:st_..."`. Приоритет: выше `rank`; в рамках одного аддона — явный.
Ключи строк чужих аддонов разрешено переопределять (как в gw-site), с записью владельца.

### 3.6. Hot enable/disable/reload и откат

- **Уровни перезагрузки** (снизу вверх): `L0` Lua-модули (уже есть в `gwe-script`: `reload_module`
  с откатом), `L1` плагин (выгрузка библиотеки + новая загрузка), `L2` аддон (Lua+плагин+его
  регистрации), `L3` набор аддонов/слот/пак (пересборка реестров/VFS/Lua-состояния; как смена
  контента в главном меню в gw-site), `L4` полный перезапуск процесса.
- `addon_reload <id>` = `L2` в dev-режиме (или для `trust in {local, unverified}`): журнал
  `AddonScope` фиксирует все регистрации/подписки/хуки/таймеры/хендлы аддона; выгрузка =
  `scope.release()` (детерминированный порядок — обратный регистрации); при ошибке нового `on_load`
  — повторная попытка отката на прежние модули (если старые ещё живы) или состояние `failed` с
  отчётом (в gw-site отката кода нет — старые регистрации просто снимаются). Перенос данных между
  перезагрузками: секция `addon.<id>.*` сейва (в памяти) + plugin `save_write/read`.
- `addon_enable/disable <id>` (в рантайме, вне активной партии/в меню): `disable` снимает слой и
  регистрации; `enable` монтирует и загружает (эквивалент смены набора `L3`). В партии — запрещено
  для аддонов с сейв-секциями (нужна загрузка сейва) или для `sides=shared` в MP (сервер решает).
- **Откат контента**: выгрузка слоя аддона из `Vfs` немедленно возвращает предыдущих победителей
  (индекс перестраивается); кэши, зависящие от `generation`, инвалидируются (шейдеры/модели/текстуры
  догружаются лениво при следующем обращении; горячие GPU-ресурсы освобождаются в конце кадра —
  `deferred destroy`).
- **Запреты**: нельзя перезагрузить аддон, чьи объекты сейчас в мире (если не объявлен перенос —
  например `on_reload` + сериализация), во время загрузки уровня, записи сейва, активного сетевого
  обмена (сервер) — причины в лог/`addons_report.json`.

### 3.7. Кэши и индексы

| Кэш | Где | Инвалидация |
|---|---|---|
| Индекс VFS (`VfsIndex`) | память | смена слоёв/файлов (`generation`) |
| `ConfigDb` (типизированные реестры) | память | `generation`/смена патчей |
| Хэш контента аддона (`content_hash`, Blake3/SHA-256 от отсортированного списка путей+размеров+хешей файлов) | `addon.lock`/отчёт/сеть | пересчёт при изменении файлов (mtime/размер; опционально `--rehash`) |
| Теневые копии плагинов | `appdata/cache/plugins/<id>/<name>_<size>_<mtime>_<sha12>.<ext>` + `.sha256` | как в gw-site; безопасная загрузка открытого дескриптора (Windows: без записи; Linux/macOS: хеш через fd) |
| Кэш шейдеров | `appdata/shaders_cache/gwe/` (SPIR-V + pipeline cache) | ключ включает путь/слой/хеш WGSL (план 42) + `generation` |
| Отчёты (`addons_report.json`, `addon_perf.json`) | `appdata/logs/` | на старте/по команде |

---

## 4. Реестры и точки расширения всех подсистем

### 4.1. Обобщённые механизмы (`gwe-registry`, **надо**)

Ни один список в движке не остаётся «ручным», если его может расширить аддон. Единый набор
абстракций (контрактный крейт `gwe-registry`, зависимости только `gwe-core`):

```rust
// Владелец записи; Builtin(...) — подсистема/игра, Addon(id) — аддон. Владелец присваивается
// при регистрации из активного scope; определить чужого владельца нельзя.
#[derive(Clone, PartialEq, Eq, Hash, Debug)]
pub enum Owner { Builtin(BuiltinId), Addon(AddonId), Base, Unknown }

// Порядок: меньше = раньше (как order в хуках/реестрах gw-site); при равенстве — ранг/seq.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Order { pub order: i32, pub rank: u16, pub seq: u64 }

// Типизированный реестр записей T с ключом K (K: RegistryKey — newtype над &'static str/Sym/…).
pub struct Registry<K: RegistryKey, T> { /* entries: IndexMap<K, Entry<T>>, version: u64, ... */ }
pub struct Entry<T> { pub id: K, pub value: T, pub owner: Owner, pub order: Order, pub state: EntryState }

impl<K: RegistryKey, T> Registry<K, T> {
    pub fn register(&mut self, id: K, value: T, ctx: &mut Ctx) -> Result<(), RegistryError>;
    pub fn patch(&mut self, id: K, patch: PatchOp, ctx: &mut Ctx) -> Result<(), RegistryError>;
    pub fn remove(&mut self, id: K, ctx: &mut Ctx) -> Result<Option<Entry<T>>, RegistryError>;
    pub fn get(&self, id: &K) -> Option<&T>;
    pub fn iter(&self) -> impl Iterator<Item = (&K, &Entry<T>)>; // порядок: (order, rank, seq)
    pub fn is_empty(&self) -> bool;                          // fast path для P8
    pub fn version(&self) -> u64;                            // для кэшей подсистем
    pub fn snapshot_sorted(&self) -> Vec<(K, Entry<T>)>;      // для сейва/сети/детерминизма
}
```

**Виды точек расширения (шаблоны, из которых собираются все подсистемы §4.2–4.16):**

| Вид | Назначение | Пример |
|---|---|---|
| `Registry<K, Def>` | именованные определения (данные-описания): предметы, классы, оружие, диалоги, задания, реестры UI, погода, материалы, аудио-банки | `items.section:wpn_ak74` |
| `ListRegistry<T>` | упорядоченные вклады (без ключа, с `order`): вкладки ПДА, кнопки меню, HUD-виджеты, рендер-пассы, инспекторы | `PdaTabRegistry` |
| `ProviderSlot<T>` | выбор одного из провайдеров подсистемы (слот): меню, HUD-тема, погода, пак | `slots.world.weather = weather_alt` |
| `TableRegistry<K, V>` | ключ-значение (cvar'ы, настройки, локальные правила, материалы-параметры) | `CVars`, `LocRegistry` |
| `ExtensionPoint<T>` + `Hook` | типизированная точка перехвата вызовов подсистемы | `on_damage_calc`, `on_trade_price` |
| `EventBus` | события (типизированные и именованные, схемы) | `item_picked`, `actor_on_before_hit` |
| `DataBus`/`Storage` | общее хранилище ключ→значение (персистентное/сессионное) | `gwe.storage.*` |
| `Schema<T>` | схема записи (валидация, поля по умолчанию, UI-редактор, патчи) | схема предмета, режима |
| `PatchLayer` | слой патчей реестров (по `AtomTrace`) | data-патчи §3.5 |

**Правила для всех реестров (dogfooding):**
1. Любая перечисленная в коде возможность подсистемы (виды урона, режимы погоды, типы заданий,
   экраны меню, кнопки, виджеты, типы AI-действий и т.п.) — запись реестра, зарегистрированная
   **встроенным провайдером** при старте. Никаких `match` по закрытым enum в местах расширения.
2. `Registry::register` при дубликате id: если владелец тот же — замена (и версия++); если другой —
   поведение задаёт `ConflictPolicy` реестра (`Deny`/`Override`/`WarnAndKeepFirst`/`WarnAndReplace`,
   по умолчанию — `Override` как «позже/выше» с записью конфликта; совместимый адаптер может
   инвертировать). Никогда не паника.
3. Все записи создают `AtomTrace` при изменении чужой записи (патчем) — диагностика и профиль.
4. Каждый реестр имеет `extension_point()` (тип) и участвует в `registry_list` (консоль) и
   `addons_report.json`: количество записей по владельцам, версия.
5. Декларативные данные из файлов и рантайм-записи попадают в один реестр; декларации имеют
   `owner = Addon(id)` и тот же `Order` (по `rank`).
6. Реестры не зависят от конкретных подсистем: доменный крейт владеет своим типом реестра и сам
   регистрирует его в `RegistryHub` (`insert::<T>(id)`), остальные обращаются через типизированный
   хендл `RegistryRef<K,T>` (без `Any` в горячем пути).

### 4.2. Данные, ресурсы, конфиги (assets/VFS/configs/classes)

| Что расширяется | Сейчас в GWE | Что добавить (реестр/точка) | Декларативно | Runtime |
|---|---|---|---|---|
| Файлы/слои | `AssetRoot` (1 корень), `normalize` | `Vfs` + `Layer` + `ResourceResolver` (§3.4), `Vfs::generation` | `[[content]]`, `[private]` | `gwe.fs.*`, `api->fs_*` |
| Чтение/запись профиля | нет API (только appdata напрямую в Rust) | scoped `$addon_data$`, атомарная запись, lock | — | `gwe.storage.files.*`, `api->user_data_*` |
| Конфиги LTX | `gwe-configs::ConfigDb` (read-only, `#include`, наследование) | `ConfigDb` поверх `Vfs`; слой патчей; типизированные реестры (`CreatureDef`, `ZoneDef`, `TradeDef`, `UpgradeDef`, …) как `Registry` с `owner` | `[[patch]]`, DLTX-совместимость | `gwe.cfg.*` (scoped read), `gwe.registry.patch` |
| Строки/локали | `gwe-lua-api` читает `configs/text/<lang>/*.xml` (`gwe.loc`) | `LocRegistry` (+ `loc/<lang>.toml`), приоритет по рангу, `TextId` | `loc/`, `[[patch]] target="loc:..."` | `gwe.loc.register/override` |
| Классы `CSE_*` | `gwe-classes::ClassRegistry` (69), `register`, `is_a`, CLSID; `gwe.classes.register` | оставить API, добавить владельца/скоуп, патчи полей класса; фабрика объектов — точка `ObjectFactory` | `classes/*.toml`/LTX | `gwe.classes.*` |
| Форматы ресурсов | `gwe-assets-xray` (DDS/OGF/OMF/THM/level/details/порталы) | загрузчики как реестр `AssetLoader` (по расширению/магии) — опционально для аддонов-плагинов | `[loaders]` (API-6) | `api->asset_register_loader` (native) |
| Текстуры/материалы | `gwe-render` читает DDS/THM, `ResourceResolver` внутри | реестр `MaterialRegistry`, `TextureOverrideRegistry`, `ThmPatch` — §4.8 | content + `patches` | `gwe.render.material.*` |

### 4.3. Предметы, оружие, патроны, экипировка, апгрейды, торговля

| Что | Сейчас в GWE | Что добавить | Декларативно | Runtime |
|---|---|---|---|---|
| Предметы | `gwe-items::ItemRegistry::load` (LTX) + `gwe.items.*` (только чтение) | `ItemRegistry` как `Registry<SectionId, ItemDef>` + `Schema<ItemDef>`; открытые поля, владелец; hot-patch | `content/configs/...ltx` + `[[patch]] target="items:<sec>"` | `gwe.registry.items.*` (register/override/patch), `gwe.items.*` (совместимо) |
| Оружие/патроны | поля `weapon` в `ItemDef`; часть конфигов | `WeaponDef`/`AmmoDef` реестры; точки `on_weapon_fire`, `on_ammo_use` (hooks) | LTX/TOML | `gwe.items.register` + `gwe.hooks.on` |
| Аутфиты/слоты/статы | `EquipmentState`, `EquipmentDb`, `gwe.actor.equip*` | `EquipmentRegistry` (слоты, правила совместимости, формулы статов — `StatFormulaRegistry`), патчи | LTX + `[[patch]]` | `gwe.actor.*` + `gwe.registry.equipment.*` |
| Апгрейды | `UpgradeCatalog`, `gwe.actor.apply_upgrade*` | `UpgradeRegistry` (узлы/группы/эффекты), `UpgradeEffectRegistry` (типы эффектов, формулы) | LTX + `patches` | `gwe.registry.upgrades.*`, hooks `on_upgrade_apply` |
| Торговля | `TradeDb`/`TradeMarket`, `gwe.trade.*`, `register_trader` (только синтетический торговец) | `TraderRegistry`, `TradeProfileRegistry`, `PricePolicyRegistry` (хук `on_trade_price`), `TradeRuleRegistry` (ассортимент/вайтлисты/скидки); лимиты — настройки, не константы | LTX + `[[patch]]` | `gwe.trade.register_trader/profile/rule`, `gwe.hooks` |
| Спавн-предметы уровня | `items_from_spawn`, `WorldItem` | `LootTableRegistry`, `SpawnItemRegistry` (детерминированные таблицы лута, §4.5) | TOML/LTX | `gwe.registry.loot.*` |

### 4.4. Диалоги, задания, достижения

| Что | Сейчас в GWE | Что добавить | Декларативно | Runtime |
|---|---|---|---|---|
| Диалоги | `gwe-dialogs::DialogDb`/`DialogSession`/`DialogHost`; Lua: `gwe.dialogs.*`, предикаты/действия с лимитом 128 | `DialogRegistry` (база как записи), `DialogPredicateRegistry`, `DialogActionRegistry` (лимит → бюджет), `DialogNodeRegistry` (свои диалоги/ветки из Lua/плагина), `DialogInterceptor` (hooks на доступность/выбор) | `content/configs/gameplay/dialogs*.xml` (совместимо) + `dialogs/*.toml` | `gwe.dialogs.register_predicate/action/dialog`, `gwe.registry.dialogs.*` |
| Инфопоршни | в `DialogHost`/`pstor`? (проверено по `dialogs`: условия `has_info`) | `InfoPortionRegistry` (объявление, владелец, persistent) | TOML | `gwe.dialogs.set_info` + `gwe.registry.info` |
| Задания/квесты | системы квестов нет (есть только Lua-таблицы модулей) | `QuestRegistry`/`TaskRegistry` (типизированные цели/этапы/награды/условия провала/таймеры/статусы), `TaskObjectiveRegistry` (типы целей: `reach`, `kill`, `fetch`, `use`, `smarts`, `custom`), `QuestRewardRegistry`, `TaskSlotRegistry`, `TaskFunctorRegistry`; активные задания — состояние мира (сейв/сеть) | `quests/*.toml` + Lua-таблицы | `gwe.quests.*` (register/give/status/complete/…), hooks `on_quest_*` |
| Достижения | нет | `AchievementRegistry` (условия/счётчики/категории/источники событий), хранилище в профиле/сейве | `achievements/*.toml` | `gwe.achievements.*` |
| Статистика профиля | нет | `ProfileStatRegistry` (ключи статистики, инкремент/максимум) | TOML | `gwe.profile.stats` |
| Диалоговые сцены/катсцены (опц.) | нет | `SceneRegistry` (последовательности действий/камер) — API-6/31 | TOML | `gwe.cutscene.*` |

### 4.5. Уровни, спавны, луты, миры/паки

| Что | Сейчас в GWE | Что добавить | Декларативно | Runtime |
|---|---|---|---|---|
| Уровни | `gwe-app/level.rs` читает `level.geom/cform/ltx/ai/etc`, список уровней из `level.ltx`/`levels` | `LevelRegistry` (метаданные уровня, загрузчики, переходы), `LevelPack` (пак = наборы уровней/спавнов/конфигов, §3.1) | `content/levels/<name>/…`, `[pack]` | `gwe.world.level.*`, `api->level_*` |
| Спавн (all.spawn/level.spawn) | `gwe-alife::spawn` (парсер), `gwe-app/statics.rs` | `SpawnRegistry`: типы секций спавна → фабрика (класс/сущность); `SpawnTemplateRegistry` (шаблоны объектов/групп), `SpawnPointRegistry` (точки/смарты/переходы), `SpawnerActionRegistry` (команды отладочного спавнера — как gw-site) | `spawns/*.spawn` (совместимо), `spawns/*.toml` | `gwe.world.spawn.*`, `gwe.alife.*`, `gwe.registry.spawn.*` |
| Смарт-террейны/джобы ALife | `gwe-alife`: `smart`, `squad`, `AlifeWorld`, jobs (idle/guard/patrol/sleep/trade) | `AlifeRegistry`: `SmartTerrainRegistry`, `SquadTemplateRegistry`, `JobTypeRegistry`, `JobProviderRegistry`, `StoryObjectRegistry`, `SpawnPointProvider` | `configs/scripts/<level>/smart/*.ltx`, `misc/squad_descr.ltx` (совместимо) + TOML | `gwe.alife.*` (squads/smart/job), `api->alife_*` (аналог gw-site) |
| Миры/паки | нет | `PackRegistry` (активный пак/слот), переключение с пересборкой подсистем | `[pack]` + профиль | `gwe.addon.pack.*` |
| Триггеры/зоны/арены | `gwe-alife` зоны, `cutaway`, Lua `layout_*` (аналога нет) | `AreaRegistry`/`TriggerRegistry` (объёмы/события входа/выхода/использования, `layout_*`-совместимость), `PointOfInterestRegistry` | TOML/LTX | `gwe.world.areas.*`, `gwe.hooks` |
| Переходы/путешествия | `level_links`? (не реализовано в GWE; в gw-site `location_packs` `level_links.ltx`) | `LevelLinkRegistry` (переходы актора/групп, точки перехода) | `level_links.toml` | `gwe.world.level.travel` |

### 4.6. ИИ: схемы, селекторы, GOAP, ALife

| Что | Сейчас в GWE | Что добавить | Декларативно | Runtime |
|---|---|---|---|---|
| Схемы поведения NPC | `gwe-ai::scheme`, `gwe-lua-api::logic` (`gwe.logic.*`, `gwe.ai.register_selector` (64), `bind_selector` (256)) | `SchemeRegistry` (схема = модуль + секции + параметры), `SelectorRegistry`, `TransitionRuleRegistry` (без константных лимитов — бюджет), `SchemeHookPoint` (`on_enter/on_leave/on_tick`) | `configs/scripts/**` (совместимо), `logic/*.toml` | `gwe.logic.*`, `gwe.ai.*` (расширить до реестров), native: `evaluator_register` | 
| GOAP: домены/действия/цели | `gwe-goap`: `WorldState`, `Domain`, `ActionId`, `GoalId`, `plan_batch`; `gwe-ai::AgentBrain`; `Tier` | `GoapDomainRegistry` (свой домен/свойства/действия/стоимость/эффекты), `GoapActionRegistry`, `GoapGoalRegistry`, `GoapEvaluatorRegistry`, `GoapPlannerRegistry` (свой планировщик), `WorldPropertyRegistry` (типы свойств), режимы `lua|native|shadow` | `goap/*.toml` | `gwe.goap.*`, `gwe.ai.*`, native: `evaluator_*`, `action_*`, `planner_*` |
| Эвалуаторы схем (legacy) | `gwe-lua-api::logic` | `EvaluatorRegistry` (типизированные: bool/число/enum, кэш по тику) | — | `gwe.ai.register_evaluator` |
| ALife: отряды/смарты/офлайн | `gwe-alife` (GameGraph, squad, smart, AlifeWorld) | `AlifeUpdateHookRegistry` (офлайн-апдейт отрядов/смартов плагином, режим native/lua/shadow), `SquadRegistry`, `SmartRegistry`, `AlifeEventRegistry` | — | `gwe.alife.*`, native `alife_*`, `binder_*` |
| Биндеры объектов | нет (объекты — ECS/симуляция) | `BinderRegistry` (класс/маска секции → колбэки spawn/update/offline/destroy/save) | — | `api->binder_register`, `gwe.world.binders.*` |
| Восприятие/память | `gwe-ai`, `gwe-app/npc.rs` (частично) | `SightRegistry`/`PerceptionRegistry`, `MemoryRegistry` | — | `gwe.ai.perception.*` |
| Колбэки решений | нет | `DecisionCallbackRegistry` (`enemy_filter`, `patrol_extrapolate`, …) | — | `api->enemy_filter_register`, hooks |
| Работы/планировщик задач | `gwe-ai`/`gwe-jobs` | `PlannerRegistry`, `TaskBudgetRegistry` | — | native `planner_*` |
| RTS-масштаб | нет | `OrderRegistry`, `FormationRegistry`, `GroupAI` — §4.14 (расширяемость ИИ не завязана на NPC) | TOML | `gwe.rts.*` (API-6, опц.) |

### 4.7. WorldSim/ECS, физика, навигация, детерминизм

| Что | Сейчас в GWE | Что добавить | Декларативно | Runtime |
|---|---|---|---|---|
| ECS-мир | `gwe-world` (`bevy_ecs`), `GameWorld`, `Schedule Simulation`, `SimClock`, компоненты (`Agent`, `Position`, …) | `SimPhaseRegistry` (фазы тика с порядком/зависимостями, вставка систем между фазами), `ComponentRegistry` (типы компонент с сериализацией/сетевой репликацией: `NetFieldMask`-аналог), `SystemRegistry` | `sim/*.toml`? | `gwe.world.register_phase/system` (Lua — через команды/handler-ы), native `world_*` |
| Снапшоты/детерминизм | `gwe-world::snapshot` (`GWESNAP\0` v1), `ObjectTable`, `ReplicationRegistry` | `SnapshotRegistry` (секции снапшота от подсистем/аддонов с версией), `RngStreamRegistry` (§8.5) | `[save]` | `gwe.save.section`, `gwe.rng.*` |
| Физика | контракт `gwe-physics`, адаптеры Rapier/Jolt | `PhysicsMaterialRegistry`, `CollisionLayerRegistry`, `CollisionRuleRegistry` (кто с кем сталкивается), `CharacterControllerRegistry` | TOML | native `physics_*`, `gwe.physics.*` (команды) |
| Навигация | `gwe-nav` (A*, фильтры: двери/порталы/этажи/steep/компоненты), `level.ai` | `NavFilterRegistry` (свои проходимости/стоимости), `NavLinkRegistry` (динамические связи/двери), `AreaCostRegistry` | TOML | `gwe.nav.*`, native `level_*` |
| Порядок/детерминизм | фиксированный 60 Гц, `SimClock`; RNG общий/локальный в тестах | Явный `SimDeterminism` контракт: порядок фаз, сортировка по `EntityId`/`ObjectId`, RNG-потоки на аддона (§8.5), запрет wall-clock/недетерминированных API в shared-коде (диагностика), `determinism_check` (снапшот-сравнение) | — | `gwe.rng.*`, `gwe.world.*` |

### 4.8. Рендер: материалы, шейдеры, пассы, погода, вода, эффекты, камера

| Что | Сейчас в GWE | Что добавить | Декларативно | Runtime |
|---|---|---|---|---|
| Материалы/THM | `gwe-render` читает THM/`level` материалы; пресеты `--rpreset/--rspec` | `MaterialRegistry` (`MaterialDef`: shader-ключи, blend, текстуры, параметры, tags), `ThmPatchRegistry`, `ShaderKeyRegistry` (классификатор blender-имён) | `shaders/`/`materials/*.toml`, `patches` | `gwe.render.materials.*`, native `render_*` |
| Шейдеры/WGSL | `shader_files` (`gamedata/shaders/gwe`, поиск, `#include`/`#if hdr`/`{{name}}`), `shader_cache` (SPIR-V/pipeline) | `ShaderSourceRegistry` (виртуальные шейдеры/оверрайды по слоям VFS, приоритет по рангу), расширенный препроцессор (`#define`, `#ifdef`, версии) — совместимо с планом 42; `ShaderModuleRegistry` | файлы в `content/shaders/gwe/` + `[[patch]]` | `gwe.render.shaders.*` (register source/override), native `shader_register` |
| Рендер-пассы/FrameGraph | `gwe-render` FrameGraph, виды `Primary/ScopeLens/RearView`, forward/deferred-lite | `RenderPassRegistry` (объявить пасс: ресурсы/входы-выходы/стадия, вставка до/после существующих), `PostFxRegistry` (пост-обработки: параметры+шейдер), `RenderViewRegistry` (камеры/виды) | `render/passes.toml` | `gwe.render.register_pass/post_fx`, native `render_pass_register` |
| Погода/небо/облака/вода/дождь/туман/мокрость/молнии/флейры | `gwe-render`: `sky.rs`, `weather_*`, облака-деки, вода (`xray`/`high`, `water_field`), дождь (2 слоя), `weather_fx` (план 38/36) | `WeatherRegistry` (профили/секции/переходы), `WeatherFxFegistry` (молнии/флейры/эффекты: параметры+поведение), `CloudLayerRegistry` (типы облаков/деки), `WaterPresetRegistry`, `FogRegistry`, `WetnessRuleRegistry` (материал→мокрость) | `weathers/*.ltx` (совместимо), `weather/*.toml` | `gwe.weather.*` (set/transition/override), `gwe.render.weather.*` |
| Детали/трава/LOD | `details.rs` (`level.details`), `trample.rs`, LOD-окна `level.poll` | `DetailLayerRegistry` (слои деталей, радиус/плотность/шейдер), `LodPolicyRegistry` (правила LOD/куллинга/дистанций) | TOML | `gwe.render.details.*` |
| Cutaway-окклюзия | `cutaway_app.rs`, `docs/render.md` §14 | `CutawayPolicyRegistry` (правила выбора/скрытия), хук `on_cutaway_select` | cvar/TOML | `gwe.cutaway.*` (план 39), `api->render_*` |
| Пули/трассеры/попадания | рендер-ядро (трассеры/вспышки/импакты, волна 22) | `ProjectileVisualRegistry` (тип→визуал/звук/декаль), `DecalRegistry`, `ImpactFxRegistry` | `fx/*.toml` | `gwe.render.fx.*`, native `particles_*` |
| Камера | `player`, `free_cam`, виды рендера; камерные эффекторы — нет | `CameraModifierRegistry` (эффекторы/тряска/пост-камера), `CameraModeRegistry` | TOML | `gwe.camera.*`, native `cam_effector_add/remove` |
| RHI-расширения | `gwe-rhi` (контракт), `gwe-rhi-wgpu` | публичные расширения — только через `RenderPassRegistry`/шейдеры; прямой доступ к устройству — плагинам с capability `native` через `*_RHI`-хендлы API (по необходимости, API-6) | — | native `rhi_*` |
| Метрики/отладка | `frame-metrics`, `--report-shaders`, `gwe-profiler` | `RenderDebugRegistry` (оверлеи/инспекторы), зоны профайлера `addon/<id>/render` | — | `gwe.prof.*`, `api->profile_*` |

### 4.9. UI: экраны, виджеты, темы, HUD, меню, консоль, оверлеи, инструменты

| Что | Сейчас в GWE | Что добавить | Декларативно | Runtime |
|---|---|---|---|---|
| Экраны/деревья | `gwe-ui` (retained: tree→taffy→parley/swash→`UiDrawList`), `gwe.ui` Lua (screen/build/сеттеры/темы/hot reload), 12 `NodeKind` | `ScreenRegistry` (экраны: id, слой, build-колбэк/данные), `WidgetRegistry` (новые виды виджетов: фабрика + layout + draw + события), `OverlayRegistry` (порядок/слой/модальность) | `ui/screens/*.toml` (или Lua) | `gwe.ui.screen/register_widget/overlay`, native `ui_*` |
| Темы/токены | `gwe-ui` темы/токены; Lua `gwe.ui.theme` | `ThemeRegistry` (темы/токены по слоям VFS + аддон), `StyleRuleRegistry` | `ui/themes/*.toml` | `gwe.ui.theme.*` |
| SDF/шрифты/атлас | `gwe-ui` (SDF-режим `MODE_SDF`, шрифты `gamedata/fonts`) | `FontRegistry` (свои шрифты/глифы), `FontFallbackRegistry` | `fonts/…` | `gwe.ui.fonts.*` |
| HUD/инвентарь/диалог/консоль/лог/статистика | Rust-хосты `hud_app.rs`, `ui_app.rs`, `dialog_app.rs`, `console_app.rs`, `overlays_ui.rs`; в Lua — только через `gwe.ui` | `HudWidgetRegistry` (декларативные HUD-виджеты: привязка к данным/событиям, якорь, размер, видимость, `z`), `HudAnchor`; `InventoryViewRegistry` (колонки/сортировки/фильтры — аналог `inventory_arranger`), `DialogViewRegistry`, `ConsoleCommandRegistry` (§4.11), `OverlayRegistry` | `ui/hud/*.toml` + Lua | `gwe.ui.hud.register_widget`, `gwe.ui.dialog.*`, `gwe.ui.inventory.*` |
| Меню/кнопки/треки | нет меню игры в GWE (Rust-экраны); Lua `gwe.ui` | `MenuItemRegistry` (кнопки главного меню/паузы), `MusicTrackRegistry`, `SlotRegistry` (провайдеры UI-тем/экранов) | TOML | `gwe.ui.menu.*`, `gwe.ui.slots.*` |
| ПДА/энциклопедия/метки карты | нет ПДА в GWE | `PdaTabRegistry`, `CodexRegistry`, `MapMarkerRegistry`/`MapLayerRegistry`, `MapClickRegistry` (как gw-site `register_pda_tab/map_menu/...`) — когда появится ПДА (SDK/геймплей) | TOML | `gwe.ui.pda.*`, `gwe.ui.map.*` |
| Уведомления/тосты | нет | `NotificationRegistry` (типы, шаблоны, очередь), API `gwe.feedback.notify` | TOML | `gwe.feedback.*` |
| Контекстные меню (предмет/напарник/карта) | нет | `ContextMenuRegistry` (обобщённый: место, условие, действие) | TOML | `gwe.ui.menu.add` |
| Настройки/опции окна | Rust-окно опций отсутствует (cvar'ы+консоль); `gwe.cvars.*` | `SettingsRegistry`/`SettingsSchema` (вкладки, строки, типы, колбэки, `patch` чужой опции, хранение в профиле), рендер окна через `gwe-ui` | `[settings]` манифеста/TOML | `gwe.settings.*` / `gwe.options.*` |
| Инструменты (ImGui) | нет в релизном `gwe`; план 31 — ImGui-оверлей SDK | `ToolRegistry` (инструменты редакторов/SDK, только в `gwe-sdk`), доступность `gwe.tools.available()`; в релизе — `gwe.ui`-панели | — | `gwe.tools.register`, native `imgui_tool_*` (SDK) |
| Legacy X-Ray UI | `gwe-ui-xray` (XML/строки/шрифты) | оставить для совместимости; аддонам — не расширять | — | — |

### 4.10. Ввод: действия, контексты, привязки, группы клавиш

| Что | Сейчас в GWE | Что добавить | Декларативно | Runtime |
|---|---|---|---|---|
| Действия/контексты | `gwe-input`: 22 действия, контексты `gameplay`/`menu`, слоты+приоритеты, `controls.ltx`; `gwe.input.*` (actions/bindings/entries/rebind/unbind/reset/conflicts/capture_key/...) | `ActionRegistry` (регистрация новых действий аддоном: имя, контекст(ы), тип (button/axis), группа, подпись-loc, default-бинды), расширяемые `Context` (не только gameplay/menu: `inventory`, `pda`, `rts`), `InputGroupRegistry` (группы клавиш в «Управлении», аналог `register_key_group`), `InputCaptureStack` (приоритетные захваты) | `input/actions.toml`, `controls` профиля | `gwe.input.register_action/group`, `gwe.input.*` (существующее) |
| Биндинги | `BindingMap` (`controls.ltx`) | лимит действия/слота — бюджет; сохранение раскладки — в профиль; конфликты — реестр приоритетов | `controls.ltx` (совместимо) | `gwe.input.rebind/...` |
| Ввод платформы | `gwe-platform`/`winit` | без изменений; для Lua доступ — `gwe.input.capture_key` + capability `input` | — | native `input_key_down/input_action_*` |

### 4.11. Настройки (CVars), консоль, команды

| Что | Сейчас в GWE | Что добавить | Декларативно | Runtime |
|---|---|---|---|---|
| CVars | `gwe-core::CVars`: `CVarDef`, `CVarKind`, `CVarFlags`, `register/get/set/toggle/reset/revision`, архив `appdata/gwe_settings.ltx`, ~85 cvar'ов, CLI→cvar | `CVarRegistry` = `TableRegistry` с владельцем: неймспейс `<id>_*` (проверка), `flags` (archive/runtime/readonly/latent), `on_change`-хуки, `Scope` для временных (per-addon) значений; снимок/диагностика | `[settings]` + `cvar_defs` | `gwe.cvars.register/get/set/on_change` (расширить текущее), native `cvar_register_*` |
| Консольные команды | `CommandRegistry` (`console_commands.rs`), builtins (`help/cvars/get/set/toggle/reset/save/echo/clear/quit/exit/lua/exec`), external (`stats/profile/cam/weather/time/clouds/water/net/cutaway`) | `ConsoleCommandRegistry` с владельцем, подсказками (usage/args/complete), категориями; `gwe.cons.register`; вывод в консоль/лог; `--exec` может вызывать команды аддонов; `console_command` в ABI | — | `gwe.cons.register`, native `console_command_register` |
| Автодополнение | `console_suggest.rs` | берёт из реестров (cvar'ы/команды/значения enum) автоматически | — | — |
| Каркас диагностики | `console_host.rs` | команды: `addon_list`, `addon_reload`, `addon_enable/disable`, `addon_report`, `plugin_reload`, `vfs_list`, `vfs_owner`, `registry_list`, `event_list`, `hook_list`, `data_list`, `timer_list`, `slot_list`, `addon_perf`, `net_addons`, `save_sections`, `cfg_owner` | — | — |

### 4.12. Аудио и музыка

| Что | Сейчас в GWE | Что добавить | Декларативно | Runtime |
|---|---|---|---|---|
| Контракт/адаптер | `gwe-audio` (контракт, микшер, `NullAudioEngine`), `gwe-audio-cpal` (cpal+symphonia), `gwe-sound` (`SoundDirector`: шаги/выстрелы/эмбиент, 32 голоса), `audio_app.rs` | `SoundBankRegistry` (банки/звуки: файл, громкость, питч, вариации), `SoundRuleRegistry` (событие→звук: поверхности/шаги/выстрелы/эмбиент), `VoiceLimitRegistry` (бюджеты голосов), `MusicStateRegistry` (состояния/переходы музыки), `ReverbZoneRegistry` | `sounds/*.toml`, `audio/*.toml` | `gwe.audio.play/stop/bank/rule`, native `sound_play_*`, `character_*_talk` |
| 3D-звук/атрибуты | `SoundDirector` (частично) | `AudioSourceRegistry` (позиционные источники, привязка к объектам/сокетам) | TOML | `gwe.audio.*`, `sound_play_attached` |
| Субтитры/реплики | нет | `VoiceRegistry`/`SubtitleRegistry` (связка с диалогами/сценами) | TOML | `gwe.audio.voice` |

### 4.13. Сохранения и сеть (точки расширения)

| Что | Сейчас в GWE | Что добавить | Декларативно | Runtime |
|---|---|---|---|---|
| Секции сейва | `gwe-save`: контейнер `GWESAVE\0` v1 (`SaveFile`, `Section { name, version, flags, len, offset }`, `SECTION_FLAG_REQUIRED`, max 64 секции/64 МиБ/256 МиБ), `SlotManager`, `LuaSection` (`LuaBlock`, `BLOCK_FORMAT_VERSION`); `LuaSave` (`collect_save_sections`/`invoke_load_hooks`) — **не подключён** к `gwe-app`/`gwe-headless` (44A/44D/44E) | `SaveSectionRegistry` (имя `addon.<id>.<name>`, версия, миграции `from->to`, `required`, порядок, лимиты) в `gwe-save`; `SaveHookRegistry` (pre_save/post_load/pre_apply); контейнер v2 (опционально) с `addon_manifest_digest`; правила удалённых/добавленных аддонов (§8.1) | `[save] sections` | `gwe.save.section(name, version, fn)`, `gwe.save.on_save/on_load`, native `save_write/read`, `game_save/game_on_before_save` |
| Сеть | `gwe-net` протокол v4 (15 сообщений), `ClientHello` (level/configs/geom/cform hash), `SnapshotDelta`, `InterestSet`, `intents` (Intent/GameEvent/IntentReject, RPC), RPC-очереди, `SplitMix64`; `gwe-net-session`/`net_app.rs` (host/client, prediction 22B, intents 22C) | `NetMessageRegistry` (типизированные аддон-сообщения: tag в диапазоне аддонов, схема, канал, валидатор, authority), `NetRpcRegistry` (`<id>.<name>`, схема аргументов), `NetEventRegistry` (серверные события с фильтром получателей), `ContentManifest` (addon set hash) в handshake (§8.4) | `[net] messages` | `gwe.net.rpc/on_rpc/emit/register_message`, native события/`net_*` |
| Детерминизм/RNG | `gwe-net::rng::SplitMix64`; в sim — детерминированные снапшоты; Lua `math.random` (глобальный) | `RngStreamRegistry` (потоки `world`, `level`, `addon:<id>/<stream>`; splitmix/xoshiro; состояние в сейве/снапшоте) | `[rng]` опц. | `gwe.rng.stream(name).next()/range/int`, `gwe.rng.seed` |
| Lua-события/глобальные таблицы | `gwe.events` (named, `on/off/emit/handlers`), `gwe.on/off` (адаптер) | `EventSchemaRegistry` (объявленные события, типы аргументов), `gwe.events.declare` | `[events]`? | `gwe.events.*`, `api->event_*` |
| Профили/статистика/настройки | нет | см. §4.4/4.9/4.11 | — | — |
| Инструменты/SDK | `gwe-tools` (2 бинаря), `gwe-profiler`, `samples/mods` | `ToolRegistry`, `EditorExtensionRegistry` (панели/команды редакторов SDK), `DocsRegistry` (генерация справки из реестров) | `tools/*.toml`? | `gwe.tools.*`, `api->profile_*` |

### 4.14. Игровые режимы, правила, другие жанры (RTS и не только)

| Что | Сейчас в GWE | Что добавить | Декларативно | Runtime |
|---|---|---|---|---|
| Режимы игры | нет (только `--play/--free-cam/--sim/--headless`) | `GameModeRegistry` (режим: параметры старта, наборы правил, UI-поток, победные условия), `GameModeRuleRegistry` (типизированные правила по id с геттерами/дефолтами, аналог `game_mode_rule`), `MatchmakingRules` | `modes/*.toml` | `gwe.game.mode.*`, native `game_mode_*` |
| Правила/баланс | `gwe-configs` (данные), `gwe-app` (хардкод значений: скорость, урон и т.п.) | вынести «настраиваемые константы игры» в `RulesetRegistry` (ключ→значение, валидация, дефолты базы, профиль игрока сервер запрещает менять в MP) | `rules/*.toml` | `gwe.rules.get/set`, `gwe.cvars` (экспорт) |
| Победные условия/счёт | нет | `WinConditionRegistry`, `ScoreRegistry` | TOML | `gwe.game.win.*` |
| RTS-сущности (опционально, API-6) | нет | `OrderRegistry` (приказы: move/attack/patrol/build/…), `FormationRegistry`, `ProductionRegistry` (очереди/строительство), `TechTreeRegistry`, `FogOfWarRules`, `SelectionRules`; та же модель реестров/событий/сети | TOML | `gwe.rts.*` |
| Страны/фракции/дипломатия | `gwe-alife` (отряды/группировки — нет реестра) | `FactionRegistry` (id, отношения, цвета, локализация), `RelationPolicyRegistry` | TOML/LTX | `gwe.factions.*`, `gwe.relations.*` |

### 4.15. Инструменты/редакторы (SDK 31) и каталог

| Что | Сейчас в GWE | Что добавить | Декларативно | Runtime |
|---|---|---|---|---|
| Редакторы/SDK | план 31 (`gwe-sdk`, ImGui-оверлей через RHI; Level Editor и др.) | `EditorExtensionRegistry` (вкладки/панели/команды редакторов), `AssetImporterRegistry`, `ValidatorRuleRegistry` (правила `gwe-addon validate`) | `tools/*.toml` | `gwe.sdk.*` (только в SDK-сборке) |
| Генерация документации | нет | из схем реестров/ABC/экспортов генерировать `docs/addons_api.md` и индексы (как `gen_plugin_api_index.py` в xray-16, но из одного источника — Rust) | — | `gwe-addon doc` |
| Каталог | `catalog/` (GlobalWar: валидатор/сборщик индекса, K1–K3+) | адаптер экспорта/импорта `catalog`-формата: `addon.toml [catalog]` ↔ запись индекса, `content_hash`, `game`, `capabilities`; `gwe-addon catalog export`/`check-index` | `[catalog]` | — |

---

## 5. Хуки, события и жизненный цикл

### 5.1. Фазы жизненного цикла

Единый `AddonHost` (в `gwe-addon`) ведёт фазы; аддон видит только те, что ему разрешены (Lua:
`on_<phase>` в точке входа; плагин: колбэк в `GwePluginDesc`/события шины; Rust-встроенные:
`Plugin` trait).

| Фаза | Когда | Кто/что | Примечание |
|---|---|---|---|
| `discover` | старт | хост | поиск `addon.toml`, профиль |
| `manifest_validated` | до загрузки | хост | валидация схемы/полей |
| `deps_resolved` | до загрузки | хост | граф, порядок, `failed/skipped` |
| `content_mounted` | после сборки VFS | хост | слои/патчи; регистры данных пересобраны |
| `load` (`on_load(ctx)`) | при активном наборе, до `world_init` | Lua entry/плагины/встроенные | в этой фазе — только регистрации (регистрации до `sim_start` живут до выгрузки) |
| `plugin_init` | при загрузке библиотеки | плагин | `gwe_plugin_init`; в нём регистрации и ранние подписки |
| `world_init` | создание мира/уровня | хост → подсистемы | мир ещё пуст (без сущностей) |
| `sim_start` / `on_game_start` | старт новой игры/загрузка сейва | Lua `on_game_start`, плагин `on_game_start`, встроенные | порядок: база → аддоны по рангу; события `sim_started` |
| `level_load` | загрузка уровня | хост | объекты/спавны/навигация; событие `level_on_start` |
| `sim_tick_pre` / `sim_tick_post` | каждый тик 60 Гц | хост | детерминированный порядок фаз; наблюдение/хуки |
| `frame_pre` / `frame_post` | каждый кадр | хост | рендер/UI; Lua-вызовы не в кадровом пути (команды/события) |
| `pre_save` / `on_save` | запись сейва | Lua `on_save(writer)`/`gwe.save`, плагин `on_save`, секции реестра | `pre_save` — можно отменить/дополнить; ошибки не ломают сейв (сбор ошибок) |
| `save_written` | после записи файла | хост | событие |
| `pre_load` / `on_load` (сейва) | загрузка | Lua `on_load(reader)`, плагин `on_load`, секции/миграции | до `sim_start` |
| `post_load` | после применения | хост | событие |
| `net_join` / `net_leave` | сетевые события | хост | серверная авторитетность; аддоны получают сводку контента |
| `net_negotiated` | успешный handshake | хост | список required/optional, manifest hash |
| `addon_enable` / `addon_disable` | вкл/выкл в рантайме | хост | `L3` |
| `reload_begin` / `reload_end` | `addon_reload`/`plugin_reload` | хост | журнал отката |
| `level_unload`, `sim_stop`, `shutdown` | завершение | хост | обратный порядок рангов |
| `unload` (`on_unload(ctx)`) | выгрузка аддона/конца сессии | Lua/плагин/встроенные | снятие scope; мир может быть уже недоступен (как в gw-site) |

**Точки Lua (`[lua] entry`):** `on_load(ctx)`, `on_unload(ctx)`, `on_reload(ctx)` (опц.),
`on_game_start()`, `on_save/writer`, `on_load/reader` (через `gwe.save`-хуки), `on_net_join/leave`,
`on_enable/on_disable`. `ctx = { id, version, kind, path, entry, side, api_version }`. Регистрации,
сделанные в `on_load`, живут в `AddonScope`; их не нужно снимать вручную (но `unregister` есть).
Ошибка в `on_load` → все регистрации аддона откатываются, аддон `failed`, остальные грузятся;
ошибка в `on_unload` — логируется, выгрузка продолжается; ошибка в `on_game_start`/колбэках —
rate-limited лог, аддон остаётся `active` (как в gw-site) с пометкой `last_error` в отчёте.

### 5.2. События: типизированные и именованные

**Два вида, одна шина (`EventBus` в `gwe-registry`/`gwe-core`, надо):**

1. **Типизированные события движка** — Rust `enum`/struct (`GweEvent` уже есть для Lua-моста:
   `GoalReached`, `EntityMoved`, `Damage`, `SimTick`; список расширяется). Быстрый путь: подписка
   на вариант/тип, аргументы передаются по значению/ссылке без сериализации; для Lua/плагинов —
   конвертация в таблицу/`GweValue` только если есть внешние подписчики.
2. **Именованные события** (`EventName = <namespace>.<name>`, например `actor.on_before_hit`,
   `addon:<id>.<event>`) с **схемой аргументов** (типы: `bool/i64/f64/str/entity/object/vec3/
   table/any`) и `EventFlags` (`HAS_RESULT`, `BATCH`, `CRITICAL`). Схема объявляется встроенным
   кодом или аддоном (`declare`), проверяется при `emit` (в dev), публикуется в `event_list` и
   документации. Результат (`EventResult`): `Continue(value)` / `Cancel` / `Replace(value)` — для
   событий с `HAS_RESULT` (один общий результат, как в gw-site, но типизированный).

**Свойства подписки:** `priority: i32` (больше — раньше; по умолчанию 0), `filter` (по объекту/
компоненту/тегу/`where`-предикату), `throttle_ms` (не чаще), `batch: bool` (собирать вызовы за
тик в один вызов — пачки с stride/массивом, как `GwpEventBatchHandler`), `once`, `side`
(`client|server|both`), `owner` (из scope). Порядок вызова: `priority` ↓ → `rank` ранга аддона ↓ →
`seq` регистрации ↑; для встроенных подписчиков базы — `Builtin` с собственным приоритетом. В MP
событие с `side=server` не доставляется на клиент (и наоборот); `Emit` из клиента для
authoritative-событий запрещён (ошибка/игнор с логом).

**Доставка:** синхронная (`emit` — вызов подписчиков в порядке), но **никогда из горячего цикла
симуляции напрямую в Lua**: события копятся в `EventBatch` и доставляются в фазе `dispatch` (как
сейчас `LuaApi::emit_batch`/`tick`/`DrainBudget`). Для Rust-подписчиков допустим синхронный вызов
(если это не Lua/ABI). Вложенный `emit` из обработчика разрешён (очередь FIFO; защита от
рекурсии — лимит глубины 8 → ошибка `event recursion limit`). `emit` без подписчиков — быстрый
`is_empty`-выход, ничего не выделяется (P8).

### 5.3. Хуки

**Типизированные хуки движка (`HookPoint` + `HookRegistry`, надо):** объявляются в коде как
`HookPoint<Args, Ret>` с фиксированной сигнатурой (аргументы — ссылки/значения; возврат —
`HookOutcome<Ret>`), например:

```rust
hook_point!(OnDamageCalc: (target: EntityId, source: EntityId, amount: &mut f32) -> f32);
hook_point!(OnTradePrice: (trader: &TraderId, item: &SectionId, side: TradeSide, price: &mut i32) -> i32);
hook_point!(OnNpcSchemeSwitch: (npc: EntityId, from: &str, to: &str) -> bool /* cancel */);
```

Виды хуков: `Before` (наблюдение/мутация переданных `&mut`/таблиц), `After` (преобразовать
результат), `Around` (обёртка с `next(...)`; можно не вызвать), `Replace` (замена реализации;
действует один — с наибольшим приоритетом, остальные в конфликте). Цепочка: приоритет ↓ → ранг ↓
→ seq ↑. Ошибка (паника Rust/ошибка Lua/код возврата плагина) — безопасное значение по умолчанию
для этого хука (`Before/After`: как без хука; `Around`: вызвать `next` с исходными аргументами;
`Replace`: вызвать исходную функцию), лог `[addon:<id>] hook '<point>' failed`, rate-limit,
аддон не помечается `failed`. `unsafe`-флаг: хук вызывается без защиты (для горячих точек и
корутин Lua — как в gw-site); по умолчанию защита включена. Цена: без хуков — одна проверка
`is_empty()`/предвычисленный флаг на точку (0 нс в горячем цикле).

**Динамические Lua-хуки (`gwe.hooks.*`, совместимость `addons.hook*`):**
- Цель — путь от глобалов `mod.func`, `mod.tbl.func`, `mod.Class.method`, `func`/`_G.func` (как в
  gw-site), **плюс** возможность хукать точки движка по имени (`"engine:on_damage_calc"`, что
  мапится на `HookPoint` и вызывает Lua-функцию с таблицей аргументов/результатом).
- Виды/семантика: `around(fn(next, ...))`, `before(fn(...))`, `after(fn(result, ...))`, `replace`
  (через `hook(..., { replace = true })`), `order`, `unsafe`, `addons.NIL`-аналог `gwe.hooks.NIL`.
- Для Lua-функций реализация — как в xray-16 (`gw_hooks`), включая встраивание в Lua-функции
  (перезапись поля таблицы/глобала) и защиту через `pcall`; встраивание в C-функции/юзердату
  невозможно — отказ с предупреждением (как в gw-site). Для Lua-модулей, загруженных через
  `gwe.addon`/`require`, перезагрузка модуля перепривязывает хуки (как `addons` при `addon_reload`).

### 5.4. Ошибки, изоляция, логирование

- **Lua:** каждый внешний вызов в аддон (фазы, колбэки, хуки, события, таймеры, UI-колбэки,
  реестры) — через `pcall` (или `lua_pcallk`), ошибка → лог `! [addon:<id>] <что> failed:` со
  стеком (3 полных стека на колбэк/вид, потом счётчик/10^N), безопасное значение по умолчанию,
  счётчик `errors` в `AddonScope`/отчёте. `--addon-strict`/`-fatal` для разработки: ошибка →
  немедленный `failed` аддона или остановка (по флагу).
- **Rust (встроенные/hook-и):** `catch_unwind` на границе встроенного провайдера; паника не
  выходит наружу.
- **Нативные плагины:** границы вызова обёрнуты в `catch_unwind` (Rust panic) + обработка сигналов
  SEH только на Windows внутри библиотеки (как в gw-site); на Linux/macOS — сигнал-обработчик для
  фатальных сигналов не восстанавливает состояние, поэтому падение плагина = падение процесса
  (документируется; рекомендуется изолировать небезопасные операции). В v1 — рекомендация
  «плагины — доверенный код»; опция Wasm — sandbox (§7.7).
- **Ошибка в реестре/патче:** `RegistryError` возвращается вызывающему (Lua `false, err`; плагин
  `GweResult`), лог с владельцем; необработанная ошибка в фазе `load` откатывает scope аддона.
- **Личный лог аддона:** `gwe.log(level, fmt, ...)`/`utils.debug`-совместимость; тег
  `[addon:<id>]`; уровень `--log-level`; `--addon-debug` включает отладочные строки.

### 5.5. Авто-отписка, scope, откат

- Каждый реестр/шина хранит `owner`; `AddonScope` (в `gwe-addon`) содержит журнал хендлов:
  `ScopeHandle(Box<dyn ScopeItem>)` с `release()`. Хост при выгрузке аддона вызывает
  `scope.release()` до `on_unload` (или после — по контракту: `on_unload` ещё может пользоваться
  своими регистрациями; затем релиз). Рекомендация: `on_unload` — последний шанс снять/сохранить.
- Для Lua: регистрации, сделанные из модулей аддона (по текущему `AddonScope` в потоке VM),
  автоматически привязываются к аддону; регистрации вне фазы загрузки без явного `owner` получают
  `Unknown` (как в gw-site) и не снимаются автоматически — предупреждение.
- `gwe.registry.unregister`, `gwe.hooks.unhook`, `gwe.events.off`, `gwe.timer.cancel` — явные
  операции (аналог `unhook`/`unregister_*`/`off` gw-site); хендлы идемпотентны.
- При откате `on_load`/`reload`: журнал проигрывается в обратном порядке; ошибки отката
  логируются, аддон `failed`.

### 5.6. Контексты скриптов: client / server / shared

- `sides = shared|client|server` в манифесте; `shared` грузится на обеих сторонах (для клиента и
  сервера одна и та же логика; авторитетные операции проверяют `gwe.net.is_server()`).
- **Сервер (хост/выделенный):** владеет симуляцией, реестрами контента (обязательные аддоны),
  сейвами, RNG-потоками мира; `server`-аддоны на клиенте не загружаются и не видны (их события не
  приходят; клиент не может их запросить).
- **Клиент:** локальная симуляция предсказания + визуал/UI; `client`-аддоны (UI/камера/шейдеры)
  не грузятся на выделенном сервере (и наоборот). В синглплеере роль = `server+client` (оба набора).
- **События/хуки** имеют `side`; кросс-сторонние события (например, `net_*`) приходят только
  через сетевой слой (§8.4). Lua-таблица `gwe.net.role()`/`gwe.addon.side()`.

### 5.7. Sandbox, лимиты, диагностика (сводно к §9)

- Lua: `SandboxLevel` из профиля доверия (`Trusted` — только `builtin`/`first_party`; `Standard`
  по умолчанию — без `io/package/os.execute/dofile/loadfile/ffi`; `Strict` — минимальный набор),
  `VmLimits` (инструкции/время на **вызов** — уже в `gwe-script`; добавить **на тик** и
  **на аддон/сессию**), memory limit (allocator hook LuaJIT/`mlua`), запрет `ffi`/`debug` для
  не-доверенных; `gwe.fs.*` — только scoped-корни; capability-проверки на границе.
- Плагины: capabilities в манифесте; без cap — доступ к хендлу запрещён (`GWE_ERROR_ACCESS_DENIED`);
  нативные плагины с `capabilities.native` — вне sandbox (честно в доках).
- Диагностика: `addon_list` (строки состояний/причины, как в gw-site), `addons_report.json`,
  `addon_perf` (время обработчиков по аддонам, зоны `gwe-profiler`), `registry_list`/`event_list`/
  `hook_list` (кто владелец, приоритет, protected), `vfs_owner`, `--addon-debug`, `--addon-strict`.

### 5.8. Сравнение с gw-site (хуки/события/жизненный цикл)

| Аспект | gw-site/xray-16 | GWE (проект) |
|---|---|---|
| Хуки на Lua-функции | `addons.hook*`, `order`, `replace`, `unsafe`, `NIL`, защищённые вызовы 30–150 нс | сохраняется 1:1 в `gwe.hooks.*` (совместимый адаптер), плюс `protected` по умолчанию |
| Хуки на движок | нет (C++-методы классов не хукаются) | `HookPoint`/`HookRegistry`: типизированные хуки на все точки расширения (урон, цена, выбор схемы, …) |
| События | 206 именованных, 5-слотовый payload, один результат, порядок подписчиков не гарантирован | типизированные события + именованные со схемой, фильтры/приоритеты/батчи, детерминированный порядок, результаты |
| Жизненный цикл | Lua-состояние пересоздаётся; `addon_reload` в dev; `on_load/on_unload/on_game_start/on_register_classes/on_slot_active` | явные фазы (§5.1), транзакционная загрузка/выгрузка/перезагрузка с журналом и откатом, `enable/disable` |
| Ошибки | защищённые колбэки (`pcall` в C++), первые 3 стека, rate-limit; схемы/классы/поля — без защиты | единая защита всех внешних вызовов, те же правила логов, `strict`-режим |
| Контексты | один Lua-стейт | `client/server/shared`, отдельные scope/VM по сторонам, capability |
| Лимиты | константы в коде (128/64/256/4096); нет инструкций/времени | бюджеты в конфиге профиля/движка (с дефолтами-предупреждениями), `VmLimits`, память, watchdog |
| Данные | `data_bus` (ключи-строки) | `DataBus`/`Storage` с неймспейсами/типами/версиями, персистентность в сейв |
| Таймеры | `timer_bus`/`addons.timer` (game/level, persistent) | `gwe.timer.*` (game/real/level, persistent, owner, пауза, бюджеты) |
| Профилирование | `addon_perf`, `profile_zone` | `gwe-profiler` зоны `addon/<id>/*`, `addon_perf.json`, пороги бюджета |

---

## 6. Lua API аддонов

### 6.1. Что уже есть в GWE (проверено по коду)

- Контракт `gwe-script` (VM на отдельном потоке, `EventBatch`/`SymbolTable`, `DrainBudget`,
  `SandboxLevel`, `VmLimits`, `ReloadReport`, `ScriptCapabilities`), адаптер `gwe-script-lua` (LuaJIT
  2.1 через `mlua`), `LuaApi` (`gwe-lua-api`): `LuaApiConfig::with_{vm_name,sandbox,limits,
  max_pending_commands,sync_world_view_from_events,lang,input,cvars,items,inventory,actor,logic,
  equipment,trade,dialogs}`; `load_module_vfs/reload_module_vfs/unload_module/module_names`, `eval`,
  `call`, `emit_event/emit_batch/emit_named`, `dispatch/tick/take_commands`, `set_tick`, `world()`
  (`WorldView`), `save()`, `ui()`, `net()`, `pump_net()`, `shutdown()`.
- Статус модулей `gwe.*` (по `docs/lua_api.md`):

| Модуль | Состав | Статус |
|---|---|---|
| ядро `gwe` | `version="v0"`, `log`, `tick`, `time`, `command(name, ...)` (команды `move_to`, `set_goal`, `log`, `set_timer`), `loc/loc_lang/loc_has`, `entity/entity_pos/vector`, `on/off` | **есть** |
| `gwe.input` | `actions/bindings/entries/rebind/unbind/unbind_all/reset/conflicts/save/context/capture_key/cancel_capture/is_capturing` | **есть** |
| `gwe.items/inventory/actor` | реестр предметов (чтение), инвентарь+кошелёк, состояние игрока, экипировка/апгрейды/статы | **есть** |
| `gwe.events` | `on/off/emit/handlers` (именованные события, payload-таблица); плюс `gwe.events._dispatch` | **есть** |
| `gwe.classes` | `register/set_section_class/set_section_prefix/spawn_all/create/instantiate/resolve/registered/count/registry/registry_count/is_a`; прототипы `cse_*`/`se_*`, `class()` | **есть** |
| `gwe.logic`/`gwe.ai` | снимок логики (`get_logic/list/stats/set_scheme/switch_section`), `register_selector` (лимит 64), `bind_selector` (256) | **есть** |
| `gwe.alife` | `squads()`, `terrain_count()` (сводка офлайн-мира; оценка Lua-чунком) | **есть** (только чтение) |
| `gwe.trade` | `list_traders/trader/price/buy/sell/stock/max_weight/set_max_weight/register_trader` | **есть** |
| `gwe.dialogs` | `list/has/available/open/current/select/close/info/set_info/has_info/register_predicate/register_action` (лимиты 128/128) | **есть** |
| `gwe.cvars` | чтение/запись cvar'ов из общего реестра (`SharedCVars`) | **есть** |
| `gwe.save` | `on_save/on_load/slot/is_loading/write/read`, writer/reader (`w:*`/`r:*`), таблицы (`w:table`/`r:table`), лимиты; `collect_save_sections`/`invoke_load_hooks` в Rust | **частично** (не подключён к приложению) |
| `gwe.ui` | `screen(name, build/options)/unload/advance`, построитель `v` (узлы), колбэки, сеттеры/геттеры, темы, hot reload с откатом | **есть** (`--ui-lua`), только UI-поток |
| `gwe.net` | `is_server/is_client/local_peer/peers/stats/rpc/rpc_to/on_rpc/off_rpc/rpc_handlers`, лимиты 8 аргументов/64 байт имя/256 байт строка; события `net_damage/death/item_picked/sound/anim_event/intent_rejected` | **есть** |
| `gwe.command`, события адаптера | `on/off` на события адаптера (`timer` и др.), `GweCommand` | **есть** |
| `gwe.addon/registry/hooks/fs/cfg/timer/rng/storage/settings/audio/weather/render/cons/prof/quests/achievements/...` | — | **надо** (§6.3) |

- Ограничения текущего Lua API (честно): один VM/«остров» на `LuaApi`; Lua не пишет в мир напрямую
  (только `GweCommand` для симуляции; данные предметов/актора — напрямую через общие `Arc<Mutex>`);
  Lua-вызовы только на потоке VM (хост не входит в VM из кадрового пути — только `emit`/`tick`/
  `dispatch`); лимиты-константы (128/64/256/4096); нет `require` между модулями аддона (только
  `load_module_vfs`); нет sandbox-per-addon (уровень у всего VM); нет `print` в UI-VM (`gwe.log`);
  команды в UI-хосте ограничены `log`.

### 6.2. Модульная модель аддона (надо)

- **Файлы:** `scripts/<module>.lua` в пакете аддона; имя модуля без расширения; пространство имён
  `addon:<id>/<module>` (в Lua — `require("addon:<id>/<module>")` или короткое
  `gwe.addon.require("<id>", "<module>")`). Модули не видны другим аддонам (кроме явного
  `gwe.addon.require("<id>", ...)` при зависимости/`optional`). Загрузка — по требованию и из
  `[lua] entry`/`modules`; повторный `require` возвращает кэш (`package.loaded`-аналог внутри
  `AddonScope`, чтобы выгрузка аддона чистила кэш).
- **Окружение модуля:** по умолчанию — изолированная таблица `_ENV` с доступом к `gwe.*`, базовым
  функциям Lua (в рамках `SandboxLevel`) и `require`; глобалы аддона видны внутри его модулей, но
  не наружу (совместимость: адаптер `addons.*` может работать в общем пространстве — §6.6).
- **Точка входа:** `[lua] entry = <id>_main`, файл `scripts/<id>_main.lua`, функции фаз (§5.1).
  `ctx = { id, version, kind, path, entry, side, api_version }` (совместимо с gw-site `ctx`).
- **Стороны:** `client`, `server`, `shared` — отдельные `AddonScope` и загрузка; в синглплеере
  загружаются обе стороны (`client`+`server`+`shared`).
- **Перезагрузка:** `reload` модуля/аддона сбрасывает `package.loaded` его модулей, снимает
  регистрации `AddonScope`, вызывает `on_unload`/`on_load`; при ошибке — откат на прежние модули
  (если они ещё живы) или `failed` + причина. Запрещено перезагружать модули, у которых есть живые
  объекты/биндеры, без явного переноса.
- **Запрет `print`/`io`/`os`/`ffi`/`debug`** — по `SandboxLevel` (см. §9.1); диагностика —
  `gwe.log(level, fmt, ...)`.
- **`require` базовых файлов:** `require("gwe.<...>")` не нужен — модули `gwe.*` предзагружены.

### 6.3. Модули и сигнатуры (расширение `gwe.*`)

Соглашения: ошибки аргументов — как в текущем API (для существующих модулей — `nil, err`/ошибка
Lua по сложившейся практике; для новых — `nil, err` с текстом, без падений); все мутирующие вызовы
мира — через команды/события (не из кадрового пути); регистрации принадлежат `AddonScope` и
возвращают `true` / handle / `nil, reason`.

**`gwe.addon`** — идентичность, зависимости, управление:

| Функция | Возврат | Смысл |
|---|---|---|
| `gwe.addon.current()` | `{ id, version, kind, path, side, entry }` или `nil` | кто я сейчас (вне загрузки — `nil`) |
| `gwe.addon.list([filter])` | массив `{ id, version, kind, state, rank, sides, trust, plugin, lua, deps }` | активные/выключенные/упавшие аддоны |
| `gwe.addon.get(id)` | запись или `nil` | подробности одного |
| `gwe.addon.is_loaded(id)` / `is_failed(id)` / `is_active(id)` | bool | состояние (как `addons.*` gw-site) |
| `gwe.addon.require(id, module)` | значение модуля или `nil, err` | импорт модуля другого аддона (по `deps`/`optional`) |
| `gwe.addon.call(id, export, ...)` | результат или `nil, err` | вызов экспорта плагина/аддона (замена `plugins.call`) |
| `gwe.addon.export(name, fn)` / `import(id, name)` | handle / прокси-функция | межаддонный API (как `addons.export/import`, но с namespace `<id>` и типами) |
| `gwe.addon.reload([id])` / `enable(id)` / `disable(id)` | `bool, reason` | только dev/меню; причины — как в §3.6 |
| `gwe.addon.api_version()` | `"0.1.0"` | версия Addon API (см. §7.6) |
| `gwe.addon.capabilities()` | `{ fs_write = bool, ... }` | выданные мне capability |
| `gwe.addon.side()` | `"client"|"server"|"shared"|"singleplayer"` | контекст исполнения |

**`gwe.registry`** — обобщённые реестры (Rust-аналог `RegistryRef`):

| Функция | Возврат | Смысл |
|---|---|---|
| `gwe.registry.define(kind, def)` | `id` или `nil, err` | зарегистрировать запись (`kind` — `"items"`, `"quests"`, `"ui.hud"`, `"weather"`, …; `def` — таблица по схеме) |
| `gwe.registry.register(kind, id, value[, opts])` | `bool` или `nil, err` | регистрация/замена (владелец из scope; `opts.order`, `opts.owner`) |
| `gwe.registry.patch(kind, id, op)` | `bool` или `nil, err` | `op = { set = {...} } | { merge = {...} } | { append = item } | { remove = true }` |
| `gwe.registry.remove(kind, id)` | `bool` | снять только свою (или по праву админа) |
| `gwe.registry.get(kind, id)` | значение или `nil` | копия (таблица) — не живой прокси |
| `gwe.registry.list(kind[, filter])` | массив `{ id, owner, order, state }` | перечень |
| `gwe.registry.schema(kind)` | таблица-схема или `nil` | поля/типы/дефолты (для редакторов/валидации) |
| `gwe.registry.kinds()` | массив имён | что вообще расширяемо (включая добавленные аддонами шаблоны) |
| `gwe.registry.define_kind(name, schema)` | `bool` или `nil, err` | **свой** вид записей в `RegistryHub` (доступен другим аддонам) |
| `gwe.registry.on_change(kind, fn)` | handle | наблюдение за изменениями (для UI/инспекторов) |

Лимиты: на реестр/аддон — бюджет записей (по умолчанию 4096, настраивается профилем); лимит
размера `def` — 64 КБ сериализованного; ошибки схемы — `nil, err` с путём поля.

**`gwe.hooks`** — типизированные хуки движка + динамические Lua-хуки:

| Функция | Возврат | Смысл |
|---|---|---|
| `gwe.hooks.before(point, fn[, opts])` | handle | до вызова; `opts = { order, owner, unsafe }` |
| `gwe.hooks.after(point, fn[, opts])` | handle | после (результат можно заменить; `gwe.hooks.NIL` — в `nil`) |
| `gwe.hooks.around(point, fn[, opts])` | handle | `fn(next, ...)` — можно изменить аргументы/результат/не вызвать |
| `gwe.hooks.replace(point, fn[, opts])` | handle | замена реализации (один победитель по `order`) |
| `gwe.hooks.unhook(handle)` | `bool` | снять |
| `gwe.hooks.unhook_all([owner])` | число | как `addons.unhook_owner` |
| `gwe.hooks.list([point])` | массив `{ owner, kind, order, seq, replace, active, protected, point, handle }` | диагностика |
| `gwe.hooks.points([prefix])` | массив имён точек | какие точки есть (включая зарегистрированные плагинами/аддонами) |
| `gwe.hooks.hook_lua(target, kind, fn[, opts])` | handle | динамический хук на Lua-функцию (совместимость `addons.hook*`; `target` — путь `mod.fn`) |
| `gwe.hooks.point(name, args_schema, ret_schema)` | id | объявить **свою** точку расширения (видна плагинам/Lua) |

Сигнатура Lua-функции для точки движка: `fn(ctx)` где `ctx` — таблица с аргументами по именам
(`ctx.amount` можно менять для `before/after` по соглашению точки; `around` получает `next`). Цена:
без хуков — 0; с хуками — `pcall` на вызов (как в gw-site, ~30–150 нс + Lua-вызов).

**`gwe.events`** (расширение существующего):

| Функция | Возврат | Смысл |
|---|---|---|
| `gwe.events.declare(name, schema[, flags])` | `bool` | объявить событие (`schema = "entity,float,str"` или таблица типов; `flags = { has_result = true, batch = true }`) |
| `gwe.events.on(name, fn[, opts])` | subscription-id | `opts = { priority, once, throttle_ms, filter = {...}, side }`; `fn(payload[, result])` |
| `gwe.events.once(name, fn[, opts])` | id | одноразовая подписка |
| `gwe.events.off(name[, fn])` | `bool` | снять (как сейчас) |
| `gwe.events.emit(name, payload)` | `true` или `nil, err` | своё событие (порядок/валидация схемы) |
| `gwe.events.schema(name)` | строка/таблица или `nil` | схема |
| `gwe.events.has_subscribers(name)` | `bool` | быстрый путь |
| `gwe.events.list([filter])` | массив `{ name, schema, lua_subscribers, native_subscribers, declared, builtin, emits }` | диагностика |
| `gwe.events.result(value)` / `cancel()` | — | только внутри обработчика события с `has_result` |

**`gwe.fs`** — scoped-доступ к файлам (capability `fs_write` для записи):

| Функция | Возврат | Смысл |
|---|---|---|
| `gwe.fs.read(path)` / `read_text(path)` | string или `nil, err` | чтение из VFS (свой слой + база; с `fs.outside` — корни игры) |
| `gwe.fs.exists(path)` / `stat(path)` | `bool` / `{ size, owner, layer, mtime? }` | информация |
| `gwe.fs.list(dir[, opts])` | массив имён (`opts = { pattern, recursive }`) | листинг |
| `gwe.fs.write(path, data)` | `bool` или `nil, err` | `$addon_data$/<id>/...` (или `$profile$` с capability), атомарно (tmp+rename), лимит размера |
| `gwe.fs.append(path, data)` / `delete(path)` / `move(a, b)` | `bool` или `nil, err` | в пределах своего `$addon_data$` |
| `gwe.fs.data_path([name])` | строка | путь каталога данных аддона (для диагностики) |
| `gwe.fs.glob(mask[, dir])` | массив путей | поиск по маске слоя |

Правила: пути — виртуальные (`/`), `..`/NUL/диск запрещены (как `AssetRoot::normalize`); чтение
чужого `$addon$` — только по `fs.outside`; запись вне `$addon_data$` — только по `fs.outside`
+ `fs_write`; лимиты (файл ≤ 64 МиБ, тик ≤ 1 МиБ, операций/тик ≤ 16) — настраиваемые.

**`gwe.cfg`** — конфиги/схемы (read-only данные + патчи через `gwe.registry.patch`):

| Функция | Возврат | Смысл |
|---|---|---|
| `gwe.cfg.get(section, key[, default])` | строка/число/bool/таблица | типизированное чтение секции (LTX/TOML-слоя; с патчами) |
| `gwe.cfg.section(section)` | таблица значений или `nil` | секция целиком |
| `gwe.cfg.list([prefix])` | массив секций | перечень |
| `gwe.cfg.has(section[, key])` | `bool` | наличие |
| `gwe.cfg.owner(section)` | id аддона/`"base"`/`nil` | кто отдаёт (аналог `addon_lua.section_owner`) |
| `gwe.cfg.reload()` | `bool` | запросить пересборку `ConfigDb` (dev; на самом деле `L3`) |

**`gwe.cvars`** (расширение существующего):

| Функция | Возврат | Смысл |
|---|---|---|
| `gwe.cvars.get(name)` / `get_bool` / `get_int` / `get_float` | значение или `nil` | чтение (как сейчас) |
| `gwe.cvars.set(name, value)` | `bool, reason` | запись (существующее) |
| `gwe.cvars.register(def)` | `bool` | объявить cvar: `{ name (обяз. `<id>_*`), type = "bool"|"int"|"float"|"enum"|"string", default, min, max, enum, flags = { archive, runtime, readonly }, help }` |
| `gwe.cvars.on_change(name, fn)` | handle | подписка на изменение (в т.ч. чужих) |
| `gwe.cvars.list([prefix])` | массив описаний | реестр |

**`gwe.timer`** — таймеры (игровое/реальное/уровневое время; persistent):

| Функция | Возврат | Смысл |
|---|---|---|
| `gwe.timer.start(name, delay, fn[, opts])` | handle или `nil, err` | `opts = { period, real = false, level = false, persistent = false, args = {...} (≤16) }`; `name` с префиксом `<id>/`; `fn(name, ...args)` |
| `gwe.timer.stop(handle_or_name)` | `bool` | остановить |
| `gwe.timer.remaining(handle_or_name)` | секунды или `nil` | остаток |
| `gwe.timer.pause(handle)` / `resume(handle)` | `bool` | пауза |
| `gwe.timer.list([prefix])` | массив `{ key, owner, name, remaining, period, persistent, real, level }` | диагностика |

Ограничения: лимит активных таймеров на аддон (5–10 с точным текстом), ошибка в функции таймера —
лог + таймер снимается (как в gw-site), persistent-таймеры сериализуются в секцию `addon.<id>.timers`.

**`gwe.rng`** — детерминированные RNG-потоки (§8.5):

| Функция | Возврат | Смысл |
|---|---|---|
| `gwe.rng.stream(name)` | объект потока | `<id>/<name>`; поток создаётся детерминированно из `world_seed`+`id`+`name` |
| `stream:next_u64()` / `:int(min, max)` / `:float()` / `:unit()` / `:chance(p)` / `:pick(list)` | значения | без скрытого глобального `math.random` |
| `gwe.rng.world()` | поток мира (read-only next) | для общего шума, если допустимо |
| `gwe.rng.seed()` | u64 | текущий сид мира (read-only) |

**`gwe.save`** (расширение; подключение к приложению — 44A/44D/44E):

| Функция | Возврат | Смысл |
|---|---|---|
| `gwe.save.on_save(fn)` / `on_load(fn)` | `true` | существующие хуки (будут подключены) |
| `gwe.save.section(name, version, def)` | handle | **своя секция** сейва `addon.<id>.<name>`; `def = { save = fn(w, state), load = fn(r, version) -> state, migrate = { [from] = fn(old) -> new }, required = bool }` |
| `gwe.save.write(name, fn)` / `read(name)` | как сейчас | сырые блоки `Lua`-секции |
| `gwe.save.slot()` / `is_loading()` | как сейчас | контекст |
| `gwe.save.limits()` | таблица лимитов | текущие лимиты |

**`gwe.net`** (расширение существующего; §8.4):

| Функция | Возврат | Смысл |
|---|---|---|
| `gwe.net.is_server()` / `is_client()` / `local_peer()` / `peers()` / `stats()` | как сейчас | роль/пиры/статистика |
| `gwe.net.rpc(name, ...)` / `rpc_to(peer, name, ...)` / `on_rpc` / `off_rpc` | как сейчас | RPC с лимитами; имена RPC аддона — `<id>.<name>` |
| `gwe.net.register_message(name, schema)` | `bool` | типизированное аддон-сообщение (канал/владелец — плагин/сеть) |
| `gwe.net.send(peer_or_broadcast, name, payload)` | `bool` или `nil, err` | отправка сообщения (сервер↔клиент) |
| `gwe.net.on_message(name, fn)` | handle | приём (валидатор схемы) |
| `gwe.net.emit_event(name, payload[, target])` | `bool` | авторитетное событие (сервер→клиент(ы)); на клиенте — ошибка |
| `gwe.net.on_event(name, fn)` | handle | приём сетевых событий (как `net_damage` и др.) |
| `gwe.net.content_manifest()` | таблица `{ required = {...}, optional = {...}, hash }` | согласованный контент сессии |
| `gwe.net.is_authority()` | `bool` | сервер/сингл (для проверки перед мутацией) |

**`gwe.ui`** (расширение существующего — §4.9): сохранить текущие `screen/unload/advance`,
построитель и сеттеры/геттеры; добавить:

| Функция | Возврат | Смысл |
|---|---|---|
| `gwe.ui.register_widget(def)` | `bool` | новый вид виджета (имя, фабрика/layout/draw/события) |
| `gwe.ui.hud.register_widget(def)` | handle | декларативный HUD-виджет (якорь, данные, обновление) |
| `gwe.ui.register_screen(name, def)` | handle | именованный экран (открыть/закрыть/слой/модальность) |
| `gwe.ui.show(screen)` / `hide(screen)` | `bool` | открыть/закрыть |
| `gwe.ui.menu.add(def)` | handle | пункт меню/контекстного меню (позже, §4.9) |
| `gwe.ui.theme.define(name, tokens)` / `use(name)` | `bool` | тема/токены |
| `gwe.ui.fonts.register(def)` | `bool` | шрифт (файл из VFS, SDF-атлас) |
| `gwe.ui.feedback.notify(type, opts)` | id | уведомление/тост (с `gwe.feedback`) |

**`gwe.render`** / **`gwe.shader`** (новое; для визуальных аддонов):

| Функция | Возврат | Смысл |
|---|---|---|
| `gwe.render.materials.register(id, def)` | `bool` | материал (шейдер-ключ, blend, текстуры, параметры) |
| `gwe.render.register_postfx(def)` | handle | пост-эффект (шейдер+параметры, приоритет) |
| `gwe.render.register_pass(def)` | handle | пасс в FrameGraph (только native? для Lua — декларативный pass по шаблону) |
| `gwe.render.shaders.override(file, source)` / `get_source(file)` | `bool` / строка | виртуальный WGSL/оверрайд (ключ кэша учитывает владельца/содержимое) |
| `gwe.render.weather.set(profile)` / `transition(profile, seconds)` / `override(key, value)` | `bool` | погода/облака/вода/туман/мокрость |
| `gwe.render.details.register_layer(def)` | handle | слой деталей/травы |
| `gwe.render.camera.modifier(def)` | handle | камерный эффектор (тряска, инерция, zoom) |
| `gwe.render.fx.register_impact(def)` | handle | визуал попадания/трассера |
| `gwe.render.set_lod_policy(def)` | `bool` | правила LOD/дальности (кап на дистанции) |

**`gwe.audio`** (новое):

| Функция | Возврат | Смысл |
|---|---|---|
| `gwe.audio.play(name_or_id[, opts])` | handle | `opts = { pos, entity, volume, pitch, loop, bus }` |
| `gwe.audio.stop(handle)` / `set_volume(handle, v)` | `bool` | управление |
| `gwe.audio.register_bank(def)` / `register_rule(def)` | `bool` | банк/правило «событие→звук» |
| `gwe.audio.music.set_state(state)` / `play_track(id)` | `bool` | музыка/состояния |
| `gwe.audio.voice.say(speaker, line_id)` | handle | реплика/субтитр |

**`gwe.cons`** (консоль/команды) и **`gwe.settings`**:

| Функция | Возврат | Смысл |
|---|---|---|
| `gwe.cons.register(name, fn, help[, opts])` | `bool, reason` | своя команда (`fn(args) -> string`); имя `<id>_*` рекомендовано; лимит команд/аддон |
| `gwe.cons.unregister(name)` / `list([prefix])` | `bool` / массив | диагностика |
| `gwe.settings.register(entry)` / `patch(id, fields)` / `get(id)` / `set(id, value)` / `tabs()` | см. §4.9/4.11 | опции окна настроек (аналог `addons.options.*`) |

**`gwe.storage`** (шина данных/хранилище; замена `data_bus`):

| Функция | Возврат | Смысл |
|---|---|---|
| `gwe.storage.set(key, value[, opts])` | `bool` | ключ с префиксом `<id>/`; `opts = { persistent = bool }`; типы: числа, строки, bool, таблицы-массивы, entity-ссылки |
| `gwe.storage.get(key[, default])` / `has` / `erase` / `keys([prefix])` | значение / bool / массив | чтение/перечисление |
| `gwe.storage.info(key)` | `{ persistent, writer, owner }` | кто писал |
| `gwe.storage.on_change(prefix, fn)` | handle | событие `data_on_changed` |

**`gwe.prof`** / **`gwe.log`**:

| Функция | Смысл |
|---|---|
| `gwe.prof.zone(name, fn, ...)` | замер времени (как `addons.profile_zone`), запись в `gwe-profiler` как `addon/<id>/<name>` |
| `gwe.prof.report([prefix])` / `reset()` | сводка/сброс |
| `gwe.log([level,] fmt, ...)` | уровень `debug/info/warn/error`; `printf`-совместимый формат (как `utils.debug`/`addons`) |

**Прочие доменные расширения существующих модулей** (в объёме реестров §4):
`gwe.items.register`/`patch`/`override`; `gwe.actor.register_stat`/`on_damage`; `gwe.trade.register_rule`/
`register_profile`; `gwe.dialogs.register_dialog`; `gwe.quests.register/give/status/complete/list`
(+ `objectives`, `rewards`, `fail_if`); `gwe.achievements.register/unlock/counter/add`; `gwe.ai.register_scheme/
register_evaluator`; `gwe.alife.register_job/smart/squad_template`; `gwe.classes.*` (как сейчас);
`gwe.world.register_phase/system/section`; `gwe.game.mode.register/rules`; `gwe.input.register_action/group`
(§4.10); `gwe.rts.*` (API-6).

### 6.4. Семантика, потоки, лимиты (сводно)

- **Потоки:** Lua исполняется только на потоке VM; все `gwe.*`-вызовы синхронны в VM-потоке; мир
  изменяется командами (симуляция) или через `Shared*`-хендлы (живые данные: инвентарь/актор/торговля)
  — как сейчас. Из кадрового пути вход в VM запрещён: хост копит `EventBatch`/команды и дренит с
  `DrainBudget`.
- **Ошибки:** новые API возвращают `nil, err`; существующие — сохраняют текущую семантику
  (см. `docs/lua_api.md`); ошибка в колбэке/хуке/таймере — защищённый вызов (§5.4).
- **Лимиты:** `VmLimits` per-call (существует); добавить per-tick (по умолчанию ~2 мс/аддон/тик,
  настраивается), per-session (память Lua-кучи через кастомный аллокатор `mlua`/LuaJIT — ~64 МиБ
  по умолчанию), лимиты очередей: команды 65 536 (есть), события на тик, таймеры, реестры, RPC
  (есть), размеры payload/строк (есть в сети/сейве); при исчерпании — ошибка/отброс с логом и
  счётчиком, не паника.
- **Детерминизм:** `gwe.rng` — единственный способ случайности для shared/серверного кода
  (глобальный `math.random` разрешён только для клиентского визуала; диагностика в `determinism_check`).
  Порядок обработчиков детерминирован (§5.2).

### 6.5. Матрица `addons.*` (gw-site) → GWE Lua

| `addons.*` / глобал gw-site | В GWE | Вид |
|---|---|---|
| `addons.lua_entries/loading_addon/is_loaded/is_failed` | `gwe.addon.list/current/is_loaded/is_failed` | расширить (то же + `state/reason`) |
| `addons.list/get/api_version` | `gwe.addon.list/get/api_version` | расширить |
| `addons.export/import/exports` | `gwe.addon.export/import` | расширить (namespace + схема) |
| `addons.state(id)` / `save_state`/`load_state` / `m_data` | `gwe.save.section(name, version, def)` | заменить (секции с версией/миграцией); адаптер эмулирует `addons.state` |
| `addons.hook/hook_before/hook_after/unhook/unhook_owner/list_hooks/NIL` | `gwe.hooks.before/after/around/replace/hook_lua/unhook/unhook_all/list/NIL` | расширить (плюс точки движка) |
| `addons.timer.on/start/stop/remaining/list` | `gwe.timer.start/stop/remaining/list/pause` | расширить |
| `addons.profile_zone/profile_report/profile_dump/profile_reset/profile_enable` | `gwe.prof.zone/report/reset` | сохранить |
| `addons.options.register/register_tab/patch/get/set/get_tabs/get_tab/get_desc` | `gwe.settings.register/patch/get/set/tabs` + `[settings]` | расширить |
| `addons.register_pda_tab/pda_open_tab/pda_active_tab` | `gwe.ui.pda.register_tab/open_tab/active_tab` (когда ПДА) | расширить |
| `addons.register_menu_button` / `register_menu_track` | `gwe.ui.menu.add` / `gwe.ui.menu.add_track` | расширить |
| `addons.register_game_mode/unregister/game_modes/game_mode/game_mode_params/game_mode_rule` | `gwe.game.mode.register/unregister/list/current/params/rule` + `gwe.game.rules` | расширить |
| `addons.register_challenge/unregister/challenges/challenge*` | `gwe.game.challenge.*` | расширить |
| `addons.route_*` | `gwe.world.routes.*` | расширить |
| `addons.layout_*` | `gwe.world.layouts.*`, `gwe.world.areas.*` | расширить (в реестры) |
| `addons.register_faction_editor_tab` / `register_appearance_panel` | `gwe.ui.editor.register_tab` (SDK) / `gwe.ui.panels.register` | расширить |
| `addons.register_hud_widget` / `hud_widget(s)` / `hud_window` | `gwe.ui.hud.register_widget/list/get/window` | расширить |
| `addons.register_notification/notify/notify_*` | `gwe.feedback.notify/register/dismiss/clear` | расширить |
| `addons.register_item_menu` / `companion_menu*` / `map_menu*` / `map_click*` / `inventory_arranger*` | `gwe.ui.menu.add`, `gwe.ui.map.*`, `gwe.ui.inventory.*` | объединить в `ContextMenuRegistry` |
| `addons.encyclopedia_*` | `gwe.ui.codex.*` | расширить |
| `addons.register_task*` / `tasks.*` | `gwe.quests.*` | расширить (типизированные цели/награды) |
| `addons.register_dialog/unregister_dialog/addon_dialogs` | `gwe.dialogs.register_dialog/unregister/list` | сохранить/расширить |
| `addons.register_condition/effect/scheme/keybind/class` | `gwe.registry.register("conditions"|"effects"|"logic.schemes"|"input.keybinds"|"classes", ...)` + `gwe.registry.define_kind` | **обобщить** в реестры; сохранить именованные обёртки для совместимости |
| `addons.list_registrations` | `gwe.addon.scope()` / `registry_list`/`hook_list`/`event_list` | заменить (диагностика по scope) |
| `addons.register_key_group/key/key_is/key_text/key_name/key_groups` | `gwe.input.register_group/key/...` | расширить |
| `addons.register_command/unregister/list_commands` | `gwe.cons.register/unregister/list` | сохранить |
| `addons.register_imgui_tool/unregister/set_open/is_open/tools/available/editor_state` | `gwe.tools.register/...` (только SDK); в релизе `gwe.ui`-панели | заменить (SDK) |
| `addons.ui.*` (кит `screen/button/toggle/...`, `ui.<Widget>` в `draw`) | `gwe.ui.*` (существующие экраны/узлы + `register_widget`) | заменить (свой UI-движок); совместимые имена — опц. |
| `addons.slots()/slot_active/slot_select/slot_pending/slot_conflicts` | `gwe.addon.slots.*` | расширить |
| `addons.merges/merge_summary` | `gwe.addon.report().vfs` / `merges` | заменить (data-патчи) |
| `addons.user_data(id)` | `gwe.fs.*`/`gwe.storage.files.*` | заменить |
| `addons.achievements.*` / `register_achievement*` | `gwe.achievements.*` | расширить |
| `addons.companions/squads/trade/relations/surge.*` | `gwe.alife.*`, `gwe.trade.*`, `gwe.factions.relations.*`, `gwe.alife.surge.*` | расширить в реестры |
| `addons.register_spawner_*` / `spawner_*` | `gwe.world.spawner.*` | сохранить/расширить |
| `addons.mode_panel()` | `gwe.game.mode_panel()` (часть `gwe.ui`) | сохранить |
| `event_bus.*` | `gwe.events.*` (declare/on/once/off/emit/schema/has_subscribers/list) + шина движка | расширить |
| `data_bus.*` | `gwe.storage.*` (`set/get/has/erase/keys/info/on_change`) | расширить |
| `timer_bus.*` | `gwe.timer.*` | расширить |
| `plugins.call/has/version` | `gwe.addon.call/has_export/api_version` | расширить |
| `addon_perf.*`, `addon_lua.*`, `addon_slots.*`, `level_pack.*`, `alife_save.*` | `gwe.prof.*`, `gwe.addon.report/info`, `gwe.addon.slots`, `gwe.addon.pack`, `gwe.save.skipped` | заменить (диагностика) |
| `RegisterScriptCallback(name, fn)` | `gwe.events.on(name, fn)` (+ совм. алиас в адаптере) | заменить |
| `CreateTimeEvent` / `utils.debug`/`utils.warn` / `strformat` | `gwe.timer.start` / `gwe.log` / `string.format` | заменить |
| `alife()`, `level`, `db.actor`, `getFS()`, `xr_logic`, `xr_conditions`, `xr_effects` | их нет в GWE (другой движок); аналоги — `gwe.alife`, `gwe.actor`, `gwe.fs`, `gwe.logic`/реестры | **не переносить** как натив; только в адаптере для простых случаев |

### 6.6. Миграция и адаптер совместимости

- **Слой совместимости** (опциональный, отдельный встроенный аддон `builtin:compat_xray_addons`,
  **надо**, этап API-3/API-6): реализует часть `addons.*` поверх `gwe.*` и глобал
  `RegisterScriptCallback` → `gwe.events.on`, `utils.debug` → `gwe.log`, `addons.hook*` →
  `gwe.hooks.hook_lua` (тем же алгоритмом), `options` → `gwe.settings`, `addons.state` → секции
  сейва. Покрытие ограничивается таблицей §6.5 (только то, что имеет смысл в GWE); неподдержанные
  вызовы — заглушка с предупреждением один раз, **без** молчаливого «работает». Полный перечень —
  отдельный документ при старте API-3 (объём: ~2–4 нед. агента).
- **Конвертер контента** (`gwe-addon import-xray`): раскладка `addon.ltx` → `addon.toml`;
  `gamedata/*` → `content/*`; `mod_*.ltx` → `patches/` (DLTX-диалект сохраняется как текстовый
  патч); `addons.script`-вызовы не конвертируются в код — отчёт `migration_report.json` с
  перечнем несовместимостей (реестры, `addons.*`, UI XML). `type = location` → `[pack]`.
- **Когда адаптер не нужен:** новые аддоны пишутся сразу на `gwe.*`; шаблоны в `samples/mods`
  показывают оба варианта (новый — основной, совместимый — как пример миграции).

### 6.7. Пример Lua-аддона (эскиз)

```lua
-- scripts/demo_addon_main.lua (content внутри scripts/ пакета)
local M = {}

function on_load(ctx)
  gwe.log("info", "[addon:%s] loaded %s", ctx.id, ctx.version)
  -- cvar и опция настроек
  gwe.cvars.register({ name = "demo_addon_hits", type = "int", default = 0, min = 0, max = 100, flags = { archive = true } })
  -- событие и подписка
  gwe.events.declare("demo_addon:on_hit", { "entity", "float" }, { has_result = false })
  gwe.events.on("demo_addon:on_hit", function(ev)
    gwe.cvars.set("demo_addon_hits", tostring(gwe.cvars.get_int("demo_addon_hits") + 1))
  end)
  -- хук на точку движка
  gwe.hooks.after("engine:on_damage_calc", function(c)
    if c.amount and c.amount > 0 and gwe.rng.stream("crit"):chance(0.1) then
      return { amount = c.amount * 1.5 }
    end
  end)
  -- реестр и патч данных
  gwe.registry.register("items", "demo_addon_flask", { name = "st_demo_flask", weight = 0.3, cost = 50 })
  gwe.registry.patch("items", "wpn_ak74", { set = { cost = 15000 } })
  -- секция сейва
  gwe.save.section("state", 1, {
    save = function(w, st) w:table(st) end,
    load = function(r) return r:table() end,
  })
  -- своя консольная команда
  gwe.cons.register("demo_addon_hits", function(args)
    return tostring(gwe.cvars.get_int("demo_addon_hits"))
  end, "demo_addon_hits — print hit counter")
end

function on_unload(ctx)
  gwe.log("info", "[addon:%s] unloaded", ctx.id) -- регистрации снимаются scope автоматически
end

return M
```

---

## 7. Нативный ABI плагинов

### 7.1. Требования и отличия от `gwp_api.h`

- **C ABI v1** (`gwe_plugin_api.h`, генерируется из Rust-описания в `gwe-plugin-sdk` — один
  источник правды: типы, таблица функций, `static_assert`-раскладка, документация). Никаких
  C++-типов/исключений/STL через границу; память освобождает аллокатор (правила как в gw-site:
  «кто выделил — тот освободил», строки валидны до возврата, объекты — по хендлам).
- **Таблица хоста** `GweEngineApi` с `abi_major`, `size`, `api_version`, `reserved=0`; функции
  только добавляются в конец; `GWE_API_HAS(api, field)` проверяет наличие по смещению/размеру;
  структуры с `uint32_t size` читаются по `min(size, sizeof(..))`; массивы — со `stride`;
  `reserved`/неизвестные биты = 0 → `GWE_ERROR_INVALID_ARGUMENT`/`GWE_ERROR_NOT_SUPPORTED`.
- **Версии:** `GWE_PLUGIN_API_{MAJOR,MINOR,PATCH}` (упакованы в `u32` 10/10/12, как в GWP);
  правила совместимости — §7.6; экспорт `gwe_plugin_api_built` (константа версии заголовка сборки)
  проверяется до вызова кода; `GwePluginDesc { abi_major, size, api_min, api_built, ... }`.
- **Отличия-улучшения против GWP:**
  - `GweResult` — `i32` (коды: `GWE_OK`, `GWE_ERROR`, `GWE_ERROR_VERSION_MISMATCH`,
    `GWE_ERROR_NOT_MAIN_THREAD`, `GWE_ERROR_INVALID_ARGUMENT`, `GWE_ERROR_ACCESS_DENIED`,
    `GWE_ERROR_NOT_FOUND`, `GWE_ERROR_NOT_SUPPORTED`, `GWE_ERROR_INVALID_STATE`,
    `GWE_ERROR_CRASHED`, `GWE_ERROR_BUDGET_EXCEEDED`, `GWE_ERROR_UNTRUSTED`).
  - **Скоуп владельца** у всех регистраций (`owner` = плагин аддона) + автоматическое снятие при
    выгрузке/`unload` (как в gw-site) и при `reload`.
  - **Capabilities** проверяются на границе API (нет cap → `ACCESS_DENIED`, а не молчаливое
    выполнение): файловые операции/сеть/потоки/консоль/реестры.
  - **Типизированные события/хуки**: подписка на именованные события (схема/`GweValue`) и на
    типизированные `GweEvent`-варианты (быстрый путь), плюс `hook_point`-таблицы? — в v1: события
    + хуки по имени точки (динамические) + прямой доступ к реестрам (ниже).
  - **Рабочие потоки**: `task_spawn` (параллельная задача, колбэк завершения на главном потоке),
    `task_parallel_for`; лимит одновременно (например, 8/плагин, 64 общих) и время — бюджет.
  - **Асинхронность/очереди** — явные `task_*`, без скрытых потоков; всё, что трогает мир, — на
    главном потоке (`is_main_thread`).
  - **Рендер/ресурсы**: хендлы на материалы, шейдеры (виртуальные исходники WGSL), регистрация
    пассов/пост-эффектов — как расширение (additive) в API v1.x.

### 7.2. Точка входа и структура

```c
/* gwe_plugin_api.h (эскиз; генерируется из gwe-plugin-sdk) */
#define GWE_PLUGIN_API_MAJOR 1u
#define GWE_PLUGIN_API_MINOR 0u
#define GWE_PLUGIN_API_PATCH 0u
#define GWE_PLUGIN_API_VERSION GWE_MAKE_VERSION(1, 0, 0)

typedef struct GwePlugin GwePlugin;          /* непрозрачный хендл */
typedef uint64_t GweAddonId;                 /* интернированный id аддона */
typedef uint32_t GweObjectId;                /* EntityId/ObjectId мира */
typedef int32_t  GweResult;

typedef struct GweValue {                    /* POD, без владения: строки/блобы валидны до возврата */
    uint32_t type;                           /* NIL, BOOL, INT, FLOAT, STR, BYTES, ARRAY, MAP, ENTITY, VEC3 */
    uint32_t reserved;
    union { int64_t i; double f; struct { const uint8_t* ptr; uint32_t len; } s; ... } u;
} GweValue;

typedef struct GweEvent { uint32_t size; uint32_t event_id; GweObjectId subject;
                          const GweValue* args; uint32_t argc; GweResult result; } GweEvent;

typedef struct GwePluginDesc {
    uint32_t abi_major;      /* = GWE_PLUGIN_API_MAJOR */
    uint32_t size;           /* sizeof(GwePluginDesc) */
    uint32_t api_min;        /* минимальная версия API, нужная плагину */
    uint32_t api_built;      /* версия заголовков сборки (= GWE_PLUGIN_API_VERSION) */
    uint32_t flags;
    uint32_t reserved;
    const char* name;        /* UTF-8 */
    const char* version;     /* версия плагина */
    void (*on_unload)(GwePlugin* self, const GweEngineApi* api);
    /* ... фазы: on_sim_start, on_save, on_load, on_sim_tick (опционально; можно через события) */
} GwePluginDesc;

GWE_EXPORT GweResult GWE_CALL gwe_plugin_init(const GweEngineApi* api, GwePluginDesc* desc);
GWE_EXPORT const uint32_t gwe_plugin_api_built = GWE_PLUGIN_API_VERSION;
```

Таблица `GweEngineApi` (v1, группы; ~220–260 функций, по категориям §2.2 и новым §4):

| Группа | Функции v1 (эскиз) |
|---|---|
| ядро/лог | `log`, `log_set_level`, `addon_id`, `addon_version`, `addon_dir`, `engine_build_id`, `plugin_api_version`, `is_main_thread`, `is_debug_log` |
| события/хуки | `event_id`, `event_declare`, `event_subscribe`, `event_subscribe_ex` (батч/троттлинг/фильтр), `event_unsubscribe`, `event_emit`, `event_has_subscribers`, `hook_register` (before/after/around/replace), `hook_unregister`, `hook_point_exists` |
| реестры/точки | `registry_get`, `registry_list`, `registry_register`, `registry_patch`, `registry_remove`, `registry_define`, `registry_schema`, `registry_on_change` |
| данные/хранилище | `data_set`, `data_get`, `data_erase`, `storage_get/set`, `user_data_dir/read/write/lock/unlock/remove/list` |
| таймеры | `timer_start`, `timer_stop`, `timer_remaining`, `game_time_ms`, `game_time_factor` |
| конфиги/VFS | `ini_system`, `ini_open/close/section/read_*/line_*`, `fs_read`, `fs_stat`, `fs_list`, `fs_write` (scoped) |
| консоль/CVars | `cvar_*`, `console_execute(_deferred)`, `console_command_register/unregister` |
| мир/уровень | `level_*` (name/present/time/objects/vertex/ray_pick/objects_in_radius), `object_*`, `graph_vertex_*`, `actor_id`, `actor_set_direction`, `actor_change_level(_to)`, `object_teleport/explode` |
| ALife/отряды | `alife_*`, `alife_update_hook_register/unregister`, `squad_*`, `smart_*`, `binder_register/unregister`, `storage_*` (объектные) |
| персонаж/NPC | `character_*` (деньги, ранг, репутация, отношения), `creature_*`, `npc_*` (враг/опасность/память/чувства/видимость/состояние/движение/взгляд/анимации/смарт-коверы/патруль), `inventory_*`, `item_*` |
| GOAP/решения | `evaluator_register/unregister/set_mode/stats`, `action_register/...`, `planner_*`, `enemy_filter_register`, `patrol_extrapolate_register`, `callback_unregister` |
| эффекты/фидбек | `sound_*`, `particles_*`, `pp_effector_*`, `cam_effector_*`, `news_send`, `hud_message`, `translate`, `map_spot_*`, `draw_*` |
| сеть | `net_is_server`, `net_is_client`, `net_local_peer`, `net_send_message`, `net_on_message`, `net_emit_event`, `net_rpc`, `net_on_rpc`, `net_content_manifest` |
| RNG/детерминизм | `rng_stream`, `rng_next_u64`, `rng_range`, `rng_float` |
| сохранения | `save_write`, `save_read`, `game_save`, `game_on_before_save` |
| задачи/потоки | `task_parallel_for`, `task_async`, `task_spawn`, `task_worker_count` |
| сервисы | `service_register/unregister/get` |
| Lua-мост | `script_call`, `script_export`, `script_eval` (dev) |
| инструменты | `profile_stage`, `profile_zone_*`, `imgui_tool_*` (только в SDK-сборке; в релизе возвращают `NOT_SUPPORTED`) |

- **Структуры, пересекающие границу:** `size`-первый (или заморожены), массивы со `stride`,
  статические проверки смещений — по образцу `gwp_api.h` (но генерируются автоматически, чтобы
  исключить ручные ошибки). Строки — UTF-8, `len` в байтах (без NUL-зависимости).
- **Ошибки:** функции возвращают `GweResult`; результат-значение — через out-параметр (указатель
  на структуру с `size`), чтобы не ломать ABI при расширении.

### 7.3. Загрузка и жизненный цикл

1. `gwe-addon`/`AddonHost`: для аддона с `[plugin]` в порядке ранга:
   - проверка `api_min` (манифест) и `engine` range;
   - поиск файла `native/<os>/<arch>/<name>.<ext>` (`windows|x64|arm64` → `.dll`, `linux` → `.so`,
     `macos` → `.dylib`); `#cfg(target_arch)` в имени папки (`x64`, `arm64`, `x86`);
   - **теневая копия** в `appdata/cache/plugins/<id>/<name>_<size>_<mtime>_<sha12>.<ext>` (+ `.sha256`),
     загрузка через `libloading` из копии; на Windows копия держится открытой без права записи
     между сверкой хеша и загрузкой (TOCTOU), на Unix — компромисс как в gw-site (документируется);
   - проверка хеша/подписи/согласия (trust, §9.1);
   - `gwe_plugin_api_built` (если есть) → `gwe_plugin_init(api, &desc)` → проверка `GwePluginDesc`
     (`abi_major`, `api_built` совпадает с мажором движка, `api_min <= version`, `reserved=0`);
   - регистрация в `PluginRegistry` (экспорты `<id>.<name>`), `state = loaded`;
   - при ошибке любого шага: `unload`, `required=false` → аддон `active` без плагина
     (`plugin.state=unavailable`, причина), `required=true` → аддон `failed`.
2. **Выгрузка:** в обратном порядке ранга; `on_unload(self, api)` под защитой; снятие scope
   (подписки/хуки/реестры/таймеры/экспорты/консоль/cvar'ы плагина/открытые ini-хендлы);
   `libloading::Library::close`; копия остаётся в кэше (чистится при следующем запуске/`reload`).
3. **Падение:** `catch_unwind` вокруг каждого вызова (Rust panic; C++ исключение из C ABI —
   `extern "C"` не должен пропускать исключения, но C++-плагины обязан ловить у себя; на Windows
   — SEH-обёртка внутри кода библиотеки, как в gw-site); падение помечает плагин `crashed`,
   снимает весь его scope, выгружает библиотеку в начале следующего кадра; автоматический
   перезапуск — политика профиля (по умолчанию: не более 1 раза за запуск игры и только на
   следующем `sim_start`, затем — только вручную `plugin_reload`; в MP — запрещено автоматически).
   На Linux/macOS фатальный сигнал в плагине = падение процесса (в доках; Wasm — альтернатива).
4. **`plugin_reload <id>` / `addon_reload <id>`:** dev/`trust=local`/`--addon-debug` (как gw-site);
   `reload` пересоздаёт копию (ловит пересобранный бинарь), проходит все проверки; данные между
   выгрузкой/загрузкой — `save_write/read` (§8.1).
5. **`trust=index`/каталог:** плагины каталога не грузятся, пока нет подписанных сборок
   (будущее: сборка сервером каталога из исходников + подпись; в `gwe-addon`/каталоге — отдельный
   этап, не в API-4).

### 7.4. Rust SDK `gwe-plugin-sdk`

Отдельный крейт (не зависит от движка; публикуется/копируется в `gwe/crates/gwe-plugin-sdk` и
переиспользуется в `gwe-tools`/шаблонах):

```rust
// gwe-plugin-sdk/src/lib.rs (эскиз)
pub trait Plugin: Send + Sync + 'static {
    fn on_init(&mut self, ctx: &mut InitCtx) -> Result<(), Error> { Ok(()) }
    fn on_unload(&mut self, ctx: &mut UnloadCtx) {}
    fn on_sim_start(&mut self, ctx: &mut SimCtx) {}
    fn on_save(&mut self, w: &mut SaveWriter) -> Result<(), Error> { Ok(()) }
    fn on_load(&mut self, r: &mut SaveReader) -> Result<(), Error> { Ok(()) }
    fn on_event(&mut self, ev: &EventView<'_>) -> Result<EventReply, Error> { Ok(EventReply::Continue) }
}

#[gwe_plugin]
pub struct MyPlugin { /* состояние */ }

impl Plugin for MyPlugin {
    fn on_init(&mut self, ctx: &mut InitCtx) -> Result<(), Error> {
        ctx.log().info("loaded: {}", ctx.addon_id());
        ctx.on("item_picked", |ev: ItemPicked<'_>| { /* ... */ Ok(EventReply::Continue) })?;
        ctx.hook_point("engine:on_damage_calc").after(|h: &mut DamageCtx| { /* ... */ Ok(()) })?;
        Ok(())
    }
}
```

- Макрос `#[gwe_plugin]` реализует `gwe_plugin_init` + экспорт `gwe_plugin_api_built` + `GwePluginDesc`;
  при `crate-type = ["cdylib"]`; проверка версии (мажор/`api_min`) с возвратом
  `GWE_ERROR_VERSION_MISMATCH` при отказе.
- **Типизированные обёртки** для всех точек/событий (сгенерированы из `events_meta`-аналога
  `gwe-plugin-sdk/events.toml`), `GweValue`-конвертация без лишних аллокаций (строки — `&str`,
  массивы — итераторы), `SaveWriter`/`SaveReader` (версионируемые блоки), `EventView`, `Ctx`-сервисы
  (VFS scoped, cvar'ы, таймеры, реестры, RNG-поток), RAII-хендлы (`Subscription`, `HookHandle`,
  `ObjectRef`).
- **Безопасность:** все unsafe-обёртки внутри SDK; тесты на раскладку (сравнение `size_of`/`offset_of`
  с C-заголовком); примеры (`examples/hello`, `events`, `save`, `registry`, `render`).
- **C-заголовок** генерируется `gwe-plugin-sdk/build.rs` (crate `cbindgen`/свой простой писатель) в
  `include/gwe/gwe_plugin_api.h`; проверка компиляцией C-файла с `static_assert` в CI.

### 7.5. Встроенные подсистемы/игры как плагины (dogfooding)

- Движок разделяет **ядро** (`gwe-core`, `gwe-jobs`, `gwe-world`, `gwe-rhi`, `gwe-render`,
  `gwe-script`, `gwe-save`, `gwe-net`, `gwe-ui`, `gwe-assets`) и **игровые подсистемы** (геймплей
  STALKER-подобного GW, RTS-режим). Встроенные подсистемы регистрируются как `Owner::Builtin(id)`
  через тот же `RegistryHub`/`EventBus`/`HookRegistry`, что и аддоны; у них тот же scope-механизм.
- Возможность «игра = набор встроенных аддонов» (встроенные аддоны `builtin:gw_base`,
  `builtin:gw_items`, `builtin:rts_mode`, …) реализуется поэтапно: сначала встроенные провайдеры
  вызывают те же API, затем — оформляются как `Plugin`-ы (Rust, статические) с тем же `AddonScope`.
- Это гарантирует: если база может что-то сделать (например, добавить кнопку/режим/правило), это
  может и аддон; «серых» путей нет (G8).

### 7.6. Версионирование (Addon API, Plugin API, схемы, сейвы)

| Объект | Схема | Правило |
|---|---|---|
| `GWE_PLUGIN_API` | `MAJOR.MINOR.PATCH` (semver; до 1.0 «мажор» = `0.MINOR`) | только добавления → MINOR (до 1.0 — PATCH); ломающее → MAJOR (до 1.0 — MINOR); движок и плагин должны иметь одинаковый «мажор»; `api_min` ≤ версии движка и тот же «мажор» |
| Addon API (Lua/реестры) | `ADDON_API_VERSION` (semver) | то же; `[addon] api_min`; `gwe.addon.api_version()`; API-изменения документируются/генерируются из реестров |
| `addon.toml` schema | `schema = 1` | новое поле → schema остаётся (или +1 при несовместимости); старый движок — предупреждение/`failed` |
| события/схемы | имя + типы аргументов | добавление аргумента в конец — совместимо; удаление/смена типа — новое имя события |
| сейвы | `GWESAVE\0` v1; секции с `version` | версия контейнера в заголовке; секция с версией + миграции (§8.1) |
| сеть | `PROTOCOL_VERSION` (сейчас 4) | несовпадение — `UnsupportedProtocol` на handshake; контент-манифест отдельно (§8.4) |

### 7.7. Wasm / WASI / component-model — исключено решением владельца (Q4)

**Решение владельца (Q4): только нативный C ABI v1; Wasm не входит в план и не реализуется.**
Раскладка пакета не содержит `wasm/`, манифест не содержит секции `[wasm]`, `gwe-plugin-wasm` не
создаётся. Причины (для истории): производительность на горячих путях, отсутствие лишней
зависимости/размера, для недоверенного Lua уже есть режим `Strict` (Q5). Если когда-либо
понадобится sandbox-плагин — это отдельный будущий план, а не хвост API-0…API-6.

- **Нативный C ABI v1 (API-4):** `PluginBackend` = `NativeLibrary`; интеграция с каталогом —
  через `[integrity]` (хэш контента) и локальный `trust`, подписи — вне плана (Q11).

---

## 8. Сохранения, сеть и детерминизм

### 8.1. Сохранения аддонов

**Сейчас:** `gwe-save` — контейнер `GWESAVE\0` v1 (magic+version+flags+metadata+section table
`{name, version, flags, len, offset}`+payload+CRC32; `MAX_SECTIONS=64`, имя ≤64 байт, секция ≤64 МиБ,
файл ≤256 МиБ, `SECTION_FLAG_REQUIRED`); `Lua`-секция (`LuaSection`/`LuaBlock`/`BLOCK_FORMAT_VERSION`);
`SlotManager` (`saves/<slot>.gwesave`, атомарная запись, лимит имени слота); `LuaSave` в
`gwe-lua-api` (`collect_save_sections`, `invoke_load_hooks`, `hook_counts`, `drop_module`) —
**не подключён** к `gwe-app`/`gwe-headless` (этапы 44A/44D/44E; снапшот мира — отдельный
`GWESNAP\0` в `gwe-world`).

**Надо:**

- **`SaveSectionRegistry`** (в `gwe-save`/`gwe-addon`): владелец `<owner>`, имя
  (`addon.<id>.<name>` для аддонов; `engine.*` для подсистем; запрет `base`/зарезервированных
  имён), `version: u32`, `required: bool`, `migrations: Vec<(from, fn(&[u8]) -> Result<Vec<u8>>)>`,
  `order`, `max_size`; запись секции — `write(owner, name, bytes)`; чтение — `read(owner, name) ->
  (version, bytes)`; `collect` в фазе `pre_save` (порядок: `engine.*` → аддоны по рангу → `Lua`).
- **Правила загрузки:**
  - секция аддона, которого нет в текущем наборе: **игнорируется** с предупреждением
    (`! [save] section 'addon.x.y' of a missing addon is skipped`), в `LoadReport`; при
    перезаписи сейва — не сохраняется (данные потеряны; документируется) или сохраняется как
    «неизвестная» при `preserve_unknown = true` (профиль/настройка) — рекомендовано **сохранять
    неизвестные секции** до следующей записи, чтобы включение аддона обратно не теряло данные
    (улучшение против gw-site, где объекты выключенного аддона пропускаются); **Q6**.
  - секция есть, аддон новый (добавлен): `load` не вызывается; `save` создаст секцию при следующей
    записи (данные по умолчанию).
  - версия секции: если `section.version > registered.version` — ошибка/предупреждение (сейв от
    более нового аддона; `SECTION_FLAG_REQUIRED` → отказ загрузки, иначе — пропуск сцены/предупреждение);
    если меньше — цепочка миграций `from -> from+1 -> ...`; нет миграции → ошибка аддона (не
    ломает сейв остальных), `LoadReport { failed[] }`.
  - ошибка `on_load`/десериализации аддона: сейв загружается, аддон помечается `load_failed`
    (его объекты/секция не применяются), лог; `--save-strict` → отказ загрузки.
- **Объекты мира, принадлежащие аддонам**: сущности/объекты, созданные аддоном (спавн, предметы,
  NPC), помечаются `Owner` в `ObjectTable`/`ReplicationRegistry`; при загрузке без аддона они
  пропускаются (аналог `on_save_objects_skipped`) и попадают в отчёт `alife_save.skipped_objects()`
  (совместимое имя в Lua — `gwe.save.skipped_objects()`).
- **Lua-хуки (`gwe.save.*`)**: подключить к приложению (44A/44D): фазы `pre_save` → собрать
  `LuaSection` (`on_save(writer)`, `gwe.save.write`, `w:table`, `gwe.save.section`-колбэки) →
  записать секцию `Lua`; при загрузке: `LuaSection` → `on_load(reader)`/секции → `LoadReport`.
  Ошибки/непотреблённые блоки — в отчёт (как `SaveHookFailure`/`UnconsumedBlock` в `LuaSave`).
- **Контейнер v2 (опционально, Q7):** добавить в `SaveMetadata` `addon_manifest_hash: [u8;32]` и
  список аддонов `{id, version, content_hash}[]` (или отдельную секцию `engine.addons`), чтобы
  лоадер мог проверить/предупредить о несовпадении набора без разбора всех секций; v1-совместимость:
  v2-файл читается v2-лоадером, v1-лоадером — отказ (`version` не знает) — поэтому контейнер v2
  вводится только после стабилизации 44 и требует решения (Q7: можно обойтись секцией `engine.addons`
  в v1, что предпочтительно).
- **Лимиты:** секция аддона ≤ 8 МиБ (по умолчанию; настраивается), суммарно аддонов ≤ 32 МиБ,
  блок Lua ≤ 4 МиБ (единственный `Limits` в `gwe-save` уже ограничивает), время всех `on_save` ≤
  50 мс (бюджет; превышение — предупреждение в `LoadReport`/лог). Сейв детерминирован: секции
  сортируются по имени (`SaveFile::encode` уже сортирует) — одинаковый набор данных даёт
  одинаковые байты.
- **Миграция `addons.state` (совместимость):** адаптер отображает `save_state`/`load_state` в
  секцию `addon.<id>.state` с `version = save_compat` и сохраняет семантику «ключи `m_data`».

### 8.2. Сеть: контент, авторитетность, аддон-сообщения

**Сейчас:** `gwe-net` (protocol v4; сообщения 1–15: handshake `ClientHello`/`ServerWelcome`/
`ServerReject` с `level/configs_hash/geom_hash/cform_hash`, `Ping/Pong`, `InputPacket`,
`SnapshotDelta`/`SnapshotRequest`/`SnapshotAck`, `PlayerStates`, `RpcCall`, `Disconnect`, `IntentPacket`
/`GameEventPacket`/`IntentReject`); `MemoryNetwork` с инъекцией сбоев; `gwe-net-session`/`net_app.rs`
— host/client, предсказание/реконсиляция (22B), интенты/события/RPC (22C); Lua `gwe.net.*`.

**Надо:**

- **`ContentManifest`** (в handshake): отсортированный список активных аддонов
  `{ id, version, content_hash, required }` (required = `sides=shared` и/или помеченные
  `[net] required = true`; по умолчанию shared-аддоны, влияющие на симуляцию, — required;
  чисто клиентские UI/визуальные — optional). Манифест хешируется (Blake3/SHA-256) →
  `content_hash` в `ClientHello` (новое поле; protocol bump до v5) и `ServerWelcome`
  (подтверждённый набор).
- **Правила согласования (сервер решает):**
  - клиент обязан иметь все `required`-аддоны сервера с теми же `content_hash` (иначе
    `ServerReject { code = ContentMismatch, missing[], mismatch[] }`);
  - `optional`-аддоны могут отличаться (клиентские UI/графика/звук); сервер их не требует и не
    реплицирует их данные;
  - `server`-аддоны клиенту не нужны; `client`-аддоны серверу не нужны;
  - сервер может требовать минимальную `api_min`/версию движка (проверка в handshake);
  - `gwe.net.content_manifest()` в Lua/`api->net_content_manifest` в плагине — кто согласован.
- **Авторитетность:** сервер владеет симуляцией и RNG-потоками `world`/`level`; клиент не может
  `emit` authoritative-события/слать интенты, не прошедшие валидацию (`Intent::validate` уже есть);
  аддон-сообщения (`register_message`/`net_send_message`) по умолчанию: клиент→сервер — только
  «интент»-подобные (валидируются по схеме и capability), сервер→клиент — любые в пределах лимита;
  `net_emit_event` на клиенте → ошибка `NOT_AUTHORITY`.
- **Аддон-сообщения:** диапазон тегов/подтипов: в `RpcCall`/отдельном `AddonMessage` (новый тег 16
  в protocol v5) — `addon_id`, `name`, `payload` (по схеме `register_message`); очередь/лимиты
  (размер ≤ 1 КБ на сообщение по умолчанию, ≤ 32/тик), потери/отбросы — в `gwe.net.stats()`.
  RPC имена аддонов — `<id>.<name>` (проверка владельца; чужое имя — отказ).
- **События:** серверные `GameEvent`s (`Damage/Death/ItemPicked/Sound/AnimEvent`) уже есть; для
  аддонов — `net_emit_event(name, payload, target?)`: сервер шлёт подписчикам-клиентам (фильтр по
  `target`/интересу), клиент получает в `gwe.net.on_event`.
- **Клиентский аддон без сервера:** `client`-аддоны загружаются только на клиенте и работают
  локально (визуал), но их события/команды, влияющие на мир, на сервере не исполняются.
- **`--test-scene`/детерминированный тест:** `content_hash` для тестовой сцены — константный
  (как `level_fingerprint` сейчас), чтобы тесты сети не зависели от набора аддонов.

### 8.3. Hot reload в мультиплеере

- **Сервер (authoritative shared-аддоны):** `L3`/`L2` перезагрузка запрещена, пока есть
  подключённые клиенты с этим аддоном (`--allow-hot-reload-mp` для dev-сервера без клиентов или
  с явным предупреждением). Обычный путь: остановить сервер/выгрузить клиентов → обновить →
  перезапуск; `content_hash` изменится → клиенты получат `ContentMismatch` и должны обновиться.
- **Клиентские optional-аддоны:** `L2`/`L3` в меню/в игре допустимы, если аддон `client`-only и
  не влияет на симуляцию (визуал/UI); сервер об этом не знает; серверные события для него
  продолжают идти.
- **Смена `content_manifest` на лету:** не поддерживается в v1 (только реконнект); сервер может
  объявить `ServerNotice { content_change_in = N }` (API-5/6, опц.).

### 8.4. Детерминизм и RNG

- **Источники детерминизма:** фиксированный тик 60 Гц (`SimClock`); порядок фаз симуляции
  (`SimPhaseRegistry` с явными зависимостями); сортировка коллекций по `EntityId`/`ObjectId`
  (`ReplicationRegistry` уже так делает); порядок событий/хуков/реестров (§5.2/5.3); RNG-потоки.
- **RngStreamRegistry:** по умолчанию один `world` (сид мира из новой игры/сейва), производные
  потоки: `level:<name>`, `addon:<id>/<stream>`, `object:<id>` (по требованию). Алгоритм —
  splitmix64/xoshiro256** (в `gwe-net::rng::SplitMix64` уже есть примитив); состояние потоков —
  в секции сейва `engine.rng`/`addon.<id>.rng` и в снапшоте (`GWESNAP`).
- **Запреты:** wall-clock/`SystemTime`/`Instant` в shared-логике (кроме таймеров/профайлера),
  итерация по `HashMap` без сортировки, `math.random` в shared (диагностика `determinism_check`),
  параллельные редукции без детерминированного порядка (rayon — только с детерминированной
  комбинацией, как в `gwe-sim`).
- **Проверки:** unit-тесты «один и тот же сид → одинаковый снапшот» (уже есть для `factory`),
  `--determinism-check` (двойной прогон с сравнением CRC32/побайтово), сетевые тесты через
  `MemoryNetwork` (уже используется), тест с плагином/аддоном, пишущим RNG-поток.
- **Сейв/загрузка:** RNG-потоки и состояние таймеров аддонов — в их секциях; при загрузке
  сервер не пересоздаёт потоки, а восстанавливает (консистентность MP).

### 8.5. Сводная таблица требований к аддонам по сетевым ролям

| Роль аддона | Грузится на | Требуется клиенту | Может менять мир | События/команды | Hot reload в MP |
|---|---|---|---|---|---|
| `shared` (симуляция/контент) | сервер + клиент | да (`required`), хеш должен совпасть | только на сервере (клиент — предсказание/визуал) | через `net_*`/интенты; `emit` authoritative — сервер | запрещён при клиентах |
| `shared` (pure UI) | сервер + клиент | нет (optional) или да, если помечен | нет | локальные только | разрешён (client-only эффект) |
| `client` | клиент (и сингл) | нет | нет (локально) | локальные | разрешён |
| `server` | сервер/хост | нет | да | серверные | запрещён при клиентах |
| встроенный (`Builtin`) | везде | да | да | все | только с рестартом |

---

## 9. Безопасность, производительность, лимиты и стратегия тестирования

### 9.1. Уровни доверия

| Уровень (`trust`) | Кто/откуда | Sandbox Lua | Нативный плагин | Capabilities | Примечание |
|---|---|---|---|---|---|
| `builtin` | встроенные подсистемы/игры (`Builtin`) | `Trusted` | статический Rust | все | не из манифеста; компилируется в движок |
| `first_party` | официальные аддоны GW (подписанные/из релиза игры; в gw-site — `trust = first_party`) | `Trusted` | да (хеш/подпись) | объявленные + авто `native` | поставляются с релизом/каталогом GW |
| `signed` | подписанные `ed25519` издателем каталога (будущее) | `Standard` | да (подпись проверена) | объявленные | ключи в каталоге/профиле |
| `index` | аддон из каталога (загружен установщиком, без подписи) | `Standard` | **нет в v1** (как `trust=index` gw-site; в будущем — сборка сервером/подпись) | объявленные | с предупреждением о возможностях |
| `local` | разработчик (`--addon-dir`, профиль с `trust = local`) | `Standard` (можно `Trusted` флагом `--addon-trusted`) | да (хеш/`consent`) | объявленные + unchecked | dev-команды (`reload`) разрешены |
| `untrusted` | локальный чужой аддон/из zip без подписи | `Strict` | нет (Wasm исключён, Q4; только Lua `Strict`) | только из белого списка | максимальные ограничения |

- `trust` **никогда не берётся из манифеста** (как в gw-site): его назначает `gwe-addon`/профиль/
  лаунчер. Отображается в `addon_list`, `addons_report.json`.
- **Capabilities:** `[capabilities]` манифеста — декларация; фактически выданные определяет
  профиль по trust-политике. Значения: `fs_write` (запись в `$addon_data$`), `fs_outside` (чтение
  чужих слоёв/`$profile$`), `net` (сеть кроме пассивного чтения статуса), `process` (запуск
  процессов/ОС), `ffi` (LuaJIT FFI / `os.execute`), `input` (захват ввода), `ui` (свои окна/экраны
  через `gwe.ui`), `console` (регистрация команд/cvar'ов),
  `save` (свои секции), `threads` (фоновые задачи), `native` (нативный плагин), `render`
  (пост-эффекты/шейдеры), `tools` (SDK-инструменты). Правило по умолчанию: `console`, `ui`,
  `save`, `render` (в пределах реестров) — **разрешены**; `fs_write` (в свой каталог), `input`,
  `net` (в рамках сессии) — по декларации; `fs_outside`, `process`, `ffi`, `threads`, `native`
  — только доверенные/подписанные/dev (иначе отказ при загрузке/на вызове).
- **Проверка:** на границе API (`gwe.fs.*`, `gwe.net.*`, `gwe.cons.register` c чужим namespace и
  т.д.) и при загрузке (capability `native` без `[plugin]` → предупреждение; `ffi` без
  `Trusted` → `SandboxLevel` без FFI). Нарушение → `GWE_ERROR_ACCESS_DENIED`/`nil, err` +
  лог + счётчик.

### 9.2. Угрозы и меры

| Угроза | Мера |
|---|---|
| Path traversal / выход из корня | `AssetRoot::normalize`/`Vfs` отклоняют `..`, NUL, диски, абсолютные; `$addon$`/`$addon_data$` — scoped-корни; запись только в `$addon_data$/<id>`; проверка канонизации при открытии (symlink-escape: запрет symlink/junction в проверяемых корнях или канонизация + проверка префикса) |
| Подмена файлов между проверкой и загрузкой (TOCTOU) | теневые копии плагинов (открытый дескриптор на Windows), хеш через fd; контент — `content_hash` в профиле/сети (при включённом `verify`) |
| Недоверенный код Lua | `SandboxLevel::Strict` (нет `io`/`os`/`package`/`debug`/`ffi`); `VmLimits`; запрет `load`? (по уровню); только `gwe.*` API |
| Бесконечные циклы/зависание | `VmLimits` (max instructions/time на вызов — hook; JIT выключается при активном hook — уже так в `gwe-script`), per-tick бюджет; watchdog на VM-потоке (`max_time_per_tick`) → снятие/`failed` при превышении |
| Переполнение памяти Lua | лимит аллокатора VM (кастомный аллокатор LuaJIT/`mlua`); при превышении — ошибка аллокации Lua, аддон `failed`/перезапуск VM; лимит размера таблиц в `gwe.save` (`Limits` уже есть) |
| Огромные данные/JSON/таблицы | лимиты: манифест ≤ 256 КБ, `def` реестра ≤ 64 КБ, `gwe.save` блоки ≤ лимитов `gwe-save`, сеть ≤ 1 КБ/сообщение, консольная команда ≤ 4 КБ, логи rate-limit |
| Падение нативной библиотеки | `catch_unwind`, SEH Windows, выгрузка, пометка `crashed`, `required`; на Unix — документировано (риск процесса) |
| Кража/эксплуатация API | capability-проверки; серверная валидация (`Intent::validate`), запрет client→server authoritative; одинаковые хеши контента |
| Спуфинг аддона в MP | `content_hash` в handshake; имя аддона в RPC/сообщениях проверяется владельцем |
| Злонамеренный манифест (zip-bomb/zip-slip) | распаковка установщиком с проверкой путей (не в движке); ограничение размера пакета |
| Конфликт аддонов/перехват | правила конфликтов/приоритетов, `--addon-strict`, отчёт `addons_report.json` |

### 9.3. Лимиты и бюджеты (сводная таблица)

| Ресурс | Значение по умолчанию | Где | Настройка |
|---|---|---|---|
| Lua: инструкции/время на вызов | без лимита (`VmLimits::UNLIMITED`) для `Trusted`; ≤ 1e8 инструкций / 50 мс для `Standard`; ≤ 1e6 / 5 мс для `Strict` | `gwe-script` (`VmLimits`) | `LuaApiConfig::with_limits`, профиль аддона |
| Lua: время на тик на аддон | 2 мс (замер `Instant` на VM-потоке; превышение → `budget` предупреждение/пауза аддона) | `AddonHost`/`LuaApi` | `addon.budget_ms_per_tick` в профиле |
| Lua: память на VM/аддон | 64 МиБ (VM) / 16 МиБ (аддон, ориентир) | аллокатор VM | профиль |
| Lua: очередь команд | 65 536 (`max_pending_commands`), 4096 (логика) — уже есть | `gwe-lua-api` | конфиг |
| Lua: события/тик | 4096 на аддон (защита от штормов), throttle | `EventBus` | профиль |
| Lua: таймеры | 256/аддон (pausable), ≤ 16 args | `TimerRegistry` | профиль |
| Lua: реестры | 4096 записей/вид/аддон; 64 КБ на запись | `RegistryHub` | профиль |
| Lua: консоль | 64 команды/аддон; cvar'ы — только `<id>_*` | `ConsoleCommandRegistry`/`CVars` | профиль |
| RPC/сеть | 8 аргументов, 64 байта имя, 256 байт строка, 64 исходящих, 128 входящих RPC, 256 событий (уже есть); аддон-сообщения 1 КБ, 32/тик | `gwe-net`/`LuaNet` | конфиг сети |
| Сохранения | секция аддона 8 МиБ, сумма 32 МиБ, блок Lua 4 МиБ (Limits), 64 секции/файл, 256 МиБ/файл (уже есть) | `gwe-save` | `Limits`/профиль |
| Плагины: задачи | 8/плагин, 64 всего; время задачи ≤ 100 мс/кадр (бюджет) | `TaskScheduler` | профиль |
| Плагины: вызов хендлера | замер, предупреждение при > 2 мс; хард-лимита нет (in-process) | `addon_perf` | профиль |
| VFS | файл ≤ 512 МиБ (потоковое чтение), листинг ≤ 100 000 имён | `gwe-assets` | конфиг |
| Логи | rate-limit: 3 полных стека/вид, затем 1 на 10^N; строка ≤ 8 КБ | `AddonHost` | `--log-level` |

Дефолты — предмет уточнения после профилирования (Q9); все — «настраиваемые, а не константы в
коде» (кроме жёстких защит от паники/переполнений).

### 9.4. Производительность: ноль накладных без аддонов

**Контракт P8 (проверяемый):**
- `AddonHost` отсутствует или `addons.is_empty()` → в горячих путях одна проверка (предвычисленный
  флаг/Option). Никаких `Vec`-итераций, String-построений, мьютексов на кадр/тик.
- `EventBus::emit` при нуле подписчиков: проверка `count == 0` (атомарное чтение) → возврат; без
  аллокации `EventBatch`/таблиц. `has_subscribers` — то же.
- `HookRegistry`: точка хука проверяет предвычисленный `hooked: AtomicBool` (или `len == 0`) →
  прямой вызов исходной функции (inline); цена без хуков 0–1 нс.
- `Vfs` один слой (база): `open` идёт по прямому пути `AssetRoot` (без обхода слоёв); индекс
  строится лениво/только при >1 слое.
- `Registry` без внешних записей: итерация — как сейчас по базовым данным (реализация может
  хранить базу отдельно от overrides; `owner == Base` — обычный путь).
- Lua: без аддонов VM вообще не создаётся (`LuaApi::open` не вызывается) — как сейчас, кроме
  `--ui-lua`/`--lua`; с аддонами — VM на своём потоке, не в кадровом пути.
- Плагины: без `[plugin]`/плагинов не загружается `libloading` и не создаются теневые копии.

**Целевые бюджеты (регрессионные ворота):**

| Сценарий | Метрика | Цель |
|---|---|---|
| Без аддонов (`factory --play`, 1280×720 forward, `--shadows`) | FPS / CPU кадра / GPU | не хуже текущих замеров (README: 381.6 FPS, 1.554 мс CPU; волна 20: 1707 DC, GPU 0.3817 мс) — дельта в пределах шума ±1 % |
| С 1 контент-аддоном (100 файлов, 1 патч) | время старта | +≤ 50 мс (индексация/патчи) |
| С 1 Lua-аддоном (подписка на `sim_tick`, 0.1 мс логики/тик) | tick 1000 NPC (`1.162 мс`) | +≤ 0.05 мс/тик (0.1 мс логики — по бюджету аддона) |
| С 1 нативным плагином (пустые хуки на 3 точки) | стоимость вызова | ≤ 20 нс/хук (без конверсии), хуков без подписчиков — 0 |
| `EventBus` без подписчиков (1000 эмитов/тик) | время | ≤ 0.01 мс/тик (по факту ~0) |
| Хот-путь `Vfs` (10 000 открытий/тик) | время | ≤ 1.05× от `AssetRoot` |
| Событие с Lua-подписчиком | стоимость | ~1–3 мкс/вызов (Lua-переход доминирует; батчи per-tick) |

Замеры — `gwe-profiler` (зоны `addon/<id>/*`), `frame-metrics`, headless-бенчи (`gwe-headless`),
`tools/w20_baseline.py`; фиксировать в `docs/changelog.md` при каждом этапе.

### 9.5. Стратегия тестирования

| Уровень | Что проверяем | Где/как |
|---|---|---|
| Unit | `gwe-registry` (порядок/приоритет/конфликты/owner/scope), `gwe-addon` (semver/граф/циклы/порядок), `Vfs` (слои/приоритет/приват/нормализация/пути), `PatchOp` (set/merge/append/remove/atomtrace), `EventBus` (порядок/фильтры/батчи/рекурсия), `HookRegistry` (before/after/around/replace/ошибки), манифест-парсер/валидатор (fixtures) | `cargo test -p gwe-registry -p gwe-addon ...`; `tests/` в крейтах (итог: +300–500 тестов) |
| Contract (R10) | `gwe-script` контракт (уже), `gwe-addon` контракт загрузчика через фейковый backend, ABI-раскладка (`size_of`/`offset_of` против C-заголовка, компиляция C-фикстуры), `PluginBackend` trait | `gwe-contract-tests` (перестаёт быть placeholder: реальные кит-тесты для адаптеров) |
| Integration | фикстурные аддоны в `tests/fixtures/addons/` (контент, Lua, патчи, зависимости, конфликты, сломанные) — прогон `AddonHost`: порядок, слои, реестры, откаты, `addons_report.json`; Lua API тесты (по модулям, как сейчас `tests/*_lua.rs` в `gwe-lua-api`); плагин-фикстура (Rust cdylib), загружаемая `AddonHost` | `gwe-addon/tests/`, `gwe-plugin/tests/`, `gwe-lua-api/tests/` |
| Hot reload / rollback | `addon_reload` 20× подряд (утечки/утечка scope), ошибка в `on_load` → откат, ошибка в плагине → `crashed` → `reload`, смена слоя на лету, повторная регистрация/дубликат id | интеграционные + стресс |
| Saves | секции с версиями/миграциями, отсутствующий/новый аддон, `save_compat`, повреждённый сейв (fuzz), лимиты, детерминизм байтов | `gwe-save`/`gwe-addon`, fuzz |
| Net/MP | `ContentManifest` handshake (mismatch/missing), optional-аддоны, авторитетность/отказ `NOT_AUTHORITY`, аддон-сообщения по схеме (граничные размеры), два `MemoryNetwork`-узла с аддонами, детерминизм снапшотов с RNG-потоками | `gwe-net`/`gwe-addon` интеграционные, без реальных сокетов + UDP smoke |
| Determinism | двойной прогон `factory --sim` с аддоном (RNG-поток + событие) → одинаковый `GWESNAP`/CRC32; `--determinism-check` | headless-скрипт + CI |
| Performance | бенчи из §9.4 (Criterion/`std::time`), пороги в CI/скрипте `tools/w20_baseline.py`; отчёт `addon_perf` | `gwe-addon/benches`, `gwe-headless` |
| Fuzz/robustness | `cargo-fuzz` (или property-тесты): парсер манифеста TOML-схемы, `Vfs`-пути (traversal/юникод/регистр), `gwe-save` секции/миграции, `GweValue`/события (ABI-декодер), патчи/атомы; «любой вход → `Err`, не паника» | `fuzz/` + nightly джоб |
| Lua sandbox/limits | `Strict`/`Standard` (запрет `io/os/ffi`), лимит инструкций (бесконечный цикл → ошибка за время), память, per-tick бюджет, ошибки колбэков (rate-limit, безопасные значения), корутина через защищённый вызов | `gwe-script-lua`/`gwe-lua-api` тесты |
| ABI versioning | плагин, собранный с «старым» заголовком (фикстура), запуск на новом движке (мажор совпал); отказ при другом мажоре; `GWE_API_HAS` для отсутствующей функции; ненулевой `reserved` → отказ | `gwe-plugin`/`gwe-plugin-sdk` тесты + CI-job компиляции C-фикстуры |
| Совместимость | адаптер `addons.*` (сценарии gw-site: `test_entry`, `test_hooks`, `test_reload`-аналоги) — на фикстурах, перенесённых по смыслу из `GlobalWar/addons/tests` | `gwe-compat` тесты (API-6) |

---

## 10. Инструменты и экосистема

### 10.1. CLI `gwe-addon` (новый бинарь, крейт `gwe-tools`/`gwe-addon-cli`; **надо**)

| Команда | Что делает |
|---|---|
| `gwe-addon new <id> [--kind content|script|ui|...] [--lua] [--native]` | создаёт шаблон пакета (`addon.toml`, `content/`, `scripts/<id>_main.lua`, `README.md`) |
| `gwe-addon validate <dir|zip> [--strict] [--json]` | проверка `addon.toml` по схеме, путей/регистра/запретов, `api_min`/`engine`, capabilities (объявлены ли), зависимостей (опционально `--resolve`), контента (дубликаты имён, размеры) |
| `gwe-addon lint <dir>` | правила качества: префикс id в именах реестров/cvar'ов/модулей, отсутствие замен базовых файлов без `[pack]`/патчей, устаревшие поля, лишние файлы, локализация (нет захардкоженных строк в UI) |
| `gwe-addon resolve <profile.toml> [--out addon.lock]` | граф зависимостей, порядок, конфликты, отчёт (без запуска игры) |
| `gwe-addon graph <profile>` | DOT/Mermaid/текст графа зависимостей и порядка |
| `gwe-addon pack <dir> [--out dist/<id>-<ver>.zip]` | упаковка (исключения `.git`, `target`, `Thumbs.db`), `content_hash`, запись в `addon.toml [integrity]?` (опц.) |
| `gwe-addon hash <dir>` | `content_hash` (тот же алгоритм, что движок) |
| `gwe-addon import-xray <addon_dir> [--out <dir>]` | конвертер аддона gw-site: `addon.ltx` → `addon.toml`, `gamedata/` → `content/`, `mod_*.ltx` → `patches/`, `type=location` → `[pack]`; отчёт `migration_report.json` с несовместимостями (Lua `addons.*`, UI XML, плагины xray-16) |
| `gwe-addon catalog export <dir> --index <catalog_index>` | экспорт в формат `catalog/` (GlobalWar): поля `id/version/type/game/game_version/api_min/capabilities/deps/conflicts/hash`; `catalog check` — сверить с валидатором `catalog/` |
| `gwe-addon doc [--out docs/addons_api.md]` | генерация справочника API из схем/реестров/событий/хуков (единый источник с `gwe` — без ручной таблицы, как `gen_plugin_api_index.py` в xray-16) |
| `gwe-addon sim <profile> [--report]` | «сухой» прогон загрузки (проверка порядка/пересечений файлов/патчей) без GPU |
| `gwe-addon bench`/`test` | запуск фикстур/бенчей аддона (обёртка над `gwe-headless`/`cargo test`) |
| `gwe-addon sign`/`verify` (будущее) | подпись `ed25519`/проверка (ключи вне движка, §9.1) |

Общие свойства: кроссплатформенность (Rust), детерминированный вывод `--json` для CI, тот же
крейт разбора/валидации манифеста (`gwe-addon::manifest`), что у движка (не дублировать схему).

### 10.2. Консольные команды движка (диагностика)

Реализовать в `console_commands.rs`/`AddonHost` (часть — аналог gw-site):
`addon_list` (строки как §2.1 + `lua=`/`plugin=`/`trust=`/`reason=`), `addon_reload <id>`,
`addon_enable/disable <id>`, `addon_report` (пишет `addons_report.json` / печатает кратко),
`plugin_reload <id>`, `vfs_list [prefix]`, `vfs_owner <path>`, `vfs_conflicts`,
`registry_list [kind]`, `registry_owner <kind> <id>`, `event_list [filter]`,
`hook_list [point]`, `slot_list`/`slot_select`, `data_list [prefix]`, `timer_list [prefix]`,
`addon_perf [id] [reset]`, `addon_diag <id>` (capabilities, ошибки, бюджеты), `net_addons`
(манифест контента в сессии), `save_sections` (кто какие секции зарегистрировал). Пример:
`gwe --addon-dir D:/work/my_addons --console` → `addon_list`.

### 10.3. Шаблоны, примеры и документация

- `samples/mods/` — перевести на пакеты с `addon.toml` (сейчас — одиночные `main.lua`):
  `hello_content` (контент+патч), `hello_lua` (реестры/события/хуки/сейв), `hello_ui`
  (`gwe.ui`), `hello_native` (Rust cdylib), `hello_net` (RPC/события), `hello_compat` (адаптер
  `addons.*`). Сохранить существующие `ui_demo`/`hud_demo`/`mp_demo` как Lua-модули (загрузка по
  `--ui-lua`/`--lua` остаётся для разработки).
- `gwe/docs/lua_api.md` + `lua_api.en.md` — дополнять по мере добавления модулей (правило
  проекта: RU+EN 1:1); новый документ `gwe/docs/addons.md` (модель пакета/манифест/жизненный
  цикл/VFS/реестры/хуки/события/сейвы/сеть/безопасность) + `docs/plugins.md` (ABI v1, SDK, сборка
  на Windows/Linux/macOS, пример на Rust и C) — генерировать таблицы из схем (CI-проверка
  «доки не отстали»: `gwe-addon doc --check`).
- Генерация: из Rust-типов реестров/событий/хуков (`inventory.toml`?) собирать markdown-таблицы
  (`gwe-plugin-sdk` уже содержит `events.toml`-аналог) — один источник правды; `gwe-addon doc
  --check` в CI сверяет доки с кодом.
- Каталог: `catalog/` (GlobalWar) остаётся отдельным; адаптер — §10.1. Требования каталога,
  переносимые в GWE: `id`, `version`, `type`/`kind`, `game` (для GW-экспорта), `api_min` при коде,
  capabilities, зависимости/конфликты, подпись/хеш; `catalog/*` не менять.

### 10.4. Совместимость с сообществом gw-site/xray-16

- **Что переносится легко** (конвертером, без кода): контент (`gamedata/` → `content/`),
  текстуры/модели/звуки/конфиги; DLTX-патчи → `patches/` (диалект сохраняется); строки → `loc/`
  или `content/configs/text/`; описание/типы → `addon.toml`.
- **Что переносится с ручной работой:** Lua-аддоны (переписать на `gwe.*`; или адаптер §6.6 для
  части `addons.*`), UI XML (перерисовать на `gwe-ui`/`gwe.ui` скрипты; `gwe-ui-xray` может
  показывать X-Ray экраны, но реестры/кнопки — на `gwe.ui`), плагины C++ — только через новый
  ABI/порт на Rust (или оригинальный C++-плагин, пересобранный под `gwe_plugin_api.h`, без
  xray-16-заголовков).
- **Что не переносится:** X-Ray-шейдеры `.s`/`.xr`, `particles.xr`/`gamemtl.xr`/`shaders.xr` как
  формат, X-Ray сохранения, xray-16 движковые экспорты (`alife()`, `db.actor`, `xr_logic`,
  `xr_conditions`, `xr_effects`, `getFS()`) — другой движок (§2.5, `README.md` R7).
- В `docs/addons.md` — таблица соответствий и «почему нельзя 1:1» (ссылка на эту спеку).

---

## 11. Архитектура кода GWE, этапы внедрения, объём

### 11.1. Новые крейты и изменения существующих

**Новые крейты:**

| Крейт | Назначение | Зависимости (внутренние) |
|---|---|---|
| `gwe-registry` | `Owner`, `Order`, `Registry<K,T>`, `RegistryHub`, `ListRegistry`, `ProviderSlot`, `PatchOp`/`PatchLayer`/`AtomTrace`, `EventBus` (типизированные/именованные события, схемы), `HookPoint`/`HookRegistry`, `ScopeHandle`; без доменных зависимостей | `gwe-core` (+ `parking_lot`/`rustc-hash` при необходимости; сейчас зависимости минимальны) |
| `gwe-addon` | `AddonId`, манифест `addon.toml` (парсер + JSON-schema + валидатор), discovery, профиль/`addon.lock`, semver-резолвер, `AddonHost` (фазы, `AddonScope`, откат, реестры VFS-слоёв, отчёты), менеджер плагинов (через `gwe-plugin`) и Lua-частей (через `gwe-lua-api`), команды консоли | `gwe-core`, `gwe-registry`, `gwe-assets` (Vfs), `gwe-script` (контракт), `gwe-save` (секции), опц. `gwe-plugin`/`gwe-lua-api` за фичами/через трейты `AddonPartHost` (чтобы не было циклов: `gwe-addon` не зависит от `gwe-lua-api`, а получает `ScriptPartHost`/`PluginPartHost` трейты) |
| `gwe-plugin` | загрузка нативных библиотек (`libloading`), теневые копии/хеши, `GweEngineApi` диспетчер (таблица функций → вызовы `gwe-registry`/доменных сервисов через `HostServices` трейт), `PluginBackend` (`NativeLibrary`; Wasm исключён Q4), падение/выгрузка | `gwe-core`, `gwe-registry`, `gwe-addon` (id/манифест) или только `gwe-registry`+`gwe-core` (передать конфиг) |
| `gwe-plugin-sdk` | независимый SDK (типы ABI, макросы, `Plugin` trait, `Ctx`, `EventView`, `SaveWriter/Reader`, генератор C-заголовка/доков), без зависимости от движка | `gwe-core`? нет — свой минимум (чистый Rust; `serde` не обязателен) |
| `gwe-compat` (опц., API-6) | адаптер `addons.*`/`RegisterScriptCallback`/`utils` поверх `gwe.*` | `gwe-lua-api`, `gwe-registry`, `gwe-addon` |
| `gwe-addon-cli` (бинарь в `gwe-tools`) | `gwe-addon` CLI (§10.1) | `gwe-addon`, `gwe-plugin-sdk` |

**Рефакторинг существующих:**

| Компонент | Изменение |
|---|---|
| `gwe-assets` | `AssetRoot` остаётся базовым; сверху — `Vfs` (слои/индекс/алиасы/private/scoped-корни; `AssetRoot` как слой 0), `ResourceResolver` (текущий слой загрузчика), `VfsView` для `gwe-render`/`gwe-anim`/`gwe-configs` (сначала `Vfs` с одним слоем = нулевые изменения поведения; тесты сохраняют API `AssetRoot`) |
| `gwe-configs` | `ConfigDb::load` — через `Vfs` (включая патчи-файлы); реестры типов (`CreatureDef`/`ZoneDef`/`TradeDef`/`UpgradeDef`/…) получить `owner`/`version`; выгрузка/перезагрузка `ConfigDb` по `Vfs::generation` |
| `gwe-core` | `CVars`: `owner`-неймспейс, `on_change`-хуки, регистрация аддоном (`register` с `Owner`), `CVarRegistry`-обёртка; `EventBus`-тип (или реэкспорт из `gwe-registry`); `ObjectId`/`EntityId` — уже есть |
| `gwe-script` | `ScriptHost` уже подходит; добавить `VmLimits` per-tick (поле `tick_budget`) и опциональный `module_env` (namespace модуля), `unload_module(reason)`, `module_owner`; `SandboxLevel` для per-addon VM/окружения |
| `gwe-script-lua` | per-module окружение (`_ENV` модуля), `require` резолвер (VFS + addon namespace), кастомный аллокатор/лимит памяти, удаление `print`/`io` по sandbox (частично есть), `yield`-запрет в защищённых вызовах (как gw-site) |
| `gwe-lua-api` | + модули `gwe.addon/registry/hooks/fs/cfg/timer/rng/storage/prof/cons/settings/render/audio/quests/achievements/...` (§6.3); owner/scope для регистраций; `gwe.save.*` сказано выше; UI-хост (`ui_lua_app.rs`) — доступ к `AddonHost`; `LuaApiConfig` + `with_addon_host`, `with_registries`, `with_rng`; лимит 128/64/256 — в `Limits` профиля (обратная совместимость имён) |
| `gwe-save` | `SaveSectionRegistry` (или в `gwe-addon` поверх `gwe-save`), миграции, сериализация `Owner` объектов, опц. `SECTION_FLAG_*`; `LuaSave`: подключение `save.section`, реэкспорт; связка 44A/44D/44E (вне этого плана, но контракт здесь) |
| `gwe-net` | `ContentManifest` (структуры + хеш) в `types`/`messages`, новые поля/тег 16 `AddonMessage` (protocol v5 — координация с волной 23); `net_addon_message` API; `RpcRegistry`-валидация имён; `ContentMismatch` код в `ServerReject` |
| `gwe-world` | `Owner`-метки сущностей (аддон), `SimPhaseRegistry` (порядок фаз — уже есть `Simulation` schedule; обобщить), `ComponentRegistry` для сериализации/репликации (по мере), `RngStream`-состояние в снапшоте/сейве |
| `gwe-render` | `ShaderResolver` — многослойный (`Vfs`), ключ кэша с источником/слоем/хешем; `MaterialRegistry`/`RenderPassRegistry`/`PostFxRegistry`/`WeatherRegistry`/`DetailLayerRegistry`/`CameraModifierRegistry` — по §4.8 (минимально: шейдеры/материалы/погода — API-2/API-3, пассы/пост-эффекты — API-6) |
| `gwe-ui` | `WidgetRegistry`/`ScreenRegistry`/`ThemeRegistry`/`FontRegistry`/`HudWidgetRegistry` (§4.9); `gwe.ui` модуль Lua расширить; `OverlayRegistry`; тема/стили из слоёв (если есть токены — `style.rs`) |
| `gwe-input` | `ActionRegistry` (действия из кода + аддоны), `Context` открытое множество, `InputGroupRegistry`; `controls.ltx` совместим, профиль — `controls.toml`? (оставить `controls.ltx` для совместимости) |
| `gwe-audio`/`gwe-sound` | `SoundBankRegistry`/`SoundRuleRegistry`/`MusicStateRegistry`; `audio_app` читает реестры вместо хардкода списков |
| `gwe-classes`/`gwe-items`/`gwe-dialogs`/`gwe-ai`/`gwe-alife`/`gwe-goap`/`gwe-nav` | реестры §4.3–4.7 поверх/вокруг существующих типов; существующие публичные API сохраняются (обратная совместимость Rust-API внутри workspace — по возможности; внешний публичный API GWE ещё не стабилен, но Lua-поверхность `gwe.*` сохраняем) |
| `gwe-app` | `AddonHost` в жизненном цикле (создание/фазы/выгрузка/ошибки), `--addon-dir/--addon-profile/--addon-strict/--addon-debug/--addon-trust/--allow-hot-reload-mp`, загрузка Lua-частей аддонов (заменяет ручной `--ui-lua` как «мод»), консольные команды §10.2, отчёты, `Vfs` вместо `AssetRoot` в загрузчиках, `addon_perf` в профиле |
| `gwe-headless`/`gwe-sim` | тот же `AddonHost` (headless: `--addon-dir/--addon-profile/--lua` → аддоны), dedicated-сервер: профиль required, согласование контента; `lua_bridge` — через `AddonHost`; `gwe-sim`/`gwe-net-session` (незавершённый вынос волны 23A, на момент написания вне workspace) — учесть при интеграции, не дублировать |
| `gwe-tools` | `gwe-addon` CLI (§10.1), генерация доков/отчётов |
| `gwe-app`/`ui_lua_app.rs` | перевести на `gwe.addon`/модульную загрузку (оставить `--ui-lua` как совместимый шорткат) |
| `gwe-contract-tests` | наполнить китами (`gwe-registry`, `gwe-addon`, `gwe-plugin` ABI) — перестаёт быть placeholder |

**Место в графе зависимостей (R10, без циклов):**

```text
gwe-core
  ├─ gwe-registry                       (Owner/Order/Registry/EventBus/Hooks/Patch)
  ├─ gwe-assets                         (AssetRoot; позже Vfs)
  ├─ gwe-save                           (контейнер/секции)
  ├─ gwe-script  ── gwe-script-lua
  └─ gwe-net
gwe-registry + gwe-assets + gwe-save + gwe-script + gwe-core
  └─ gwe-addon                          (манифест/профиль/resolve/AddonHost/AddonScope/отчёты)
        ├─ gwe-plugin                   (+ libloading; без зависимости от доменных крейтов)
        └─ (трейты ScriptPartHost/PluginPartHost) ◄── реализуются в gwe-lua-api / gwe-plugin
gwe-plugin-sdk                          (без внутренних зависимостей; генератор ABI/доков)
доменные крейты (gwe-configs, gwe-classes, gwe-items, gwe-dialogs, gwe-ai, gwe-alife,
  gwe-goap, gwe-nav, gwe-ui, gwe-input, gwe-sound, gwe-render…) → gwe-registry (+ gwe-assets)
gwe-lua-api → доменные + gwe-registry + gwe-addon (для gwe.addon/gwe.registry) — допустимо:
  gwe-addon НЕ зависит от gwe-lua-api (цикла нет)
gwe-app / gwe-headless → всё (AddonHost, доменные реестры, gwe-plugin, gwe-lua-api)
gwe-tools → gwe-addon, gwe-plugin-sdk (CLI)
```

Тонкость R10: `gwe-addon` не должен знать доменные типы (иначе потащит всё); он владеет
`AddonHost`/scope/жизненным циклом и вызывает части через трейты (`LuaPart`, `NativePart`,
`ContentMount`), которые реализуют `gwe-lua-api`, `gwe-plugin`, `gwe-assets`, а приложение —
связывает. `RegistryHub` живёт в `gwe-registry`; доменные крейты регистрируют в нём свои
`RegistryRef`-ы (или приложение собирает `AppRegistries` — структуру с типизированными полями,
чтобы избежать `Any` в горячем пути).

### 11.2. Этапы внедрения

Каждый этап — самостоятельный, с тестами и критериями приёмки; этапы можно вести параллельно
с волнами 23/44/SDK 31 (см. §11.4). Порядок: API-0 → API-1 → API-2 → API-3 → API-4 → API-5 →
API-6; API-5 (сеть) может идти после 23, API-4 — параллельно API-3 (плагины не зависят от Lua).

| Этап | Что делается | Критерии приёмки | Тесты | Риски/заметки |
|---|---|---|---|---|
| **API-0. Фундамент** | `gwe-registry` (Owner/Order/Registry/ListRegistry/ProviderSlot/PatchOp/EventBus/HookPoint/scope-хендлы) + юнит-тесты; `gwe-plugin-sdk` — типы ABI v1 + генератор `gwe_plugin_api.h` + C-фикстура/static_assert + `Plugin` trait/`#[gwe_plugin]`; JSON-schema `addon.toml` + парсер/валидатор в `gwe-addon` (без загрузчика); проект спеки-доков (`docs/addons.md` скелет) | `gwe-registry` ≥ 60 тестов; C-фикстура компилируется и `static_assert` на смещения/размеры проходит; схема манифеста принимает/отклоняет фикстуры; `cargo test` зелёный, без изменений поведения `gwe` | unit: registry/order/patch/event/hook; layout ABI (64/32-бит — целевые платформы), манифест-фикстуры | контракт `EventBus`/`HookRegistry` зафиксировать до интеграции (иначе переделки); не тащить зависимости в `gwe-core` |
| **API-1. VFS-слои + загрузчик контента** | `Vfs` в `gwe-assets` (слои/индекс/private/алиасы/scoped-пути/`generation`), `ResourceResolver` в загрузчиках; `AddonHost`: discovery (`--addon-dir`, `<root>/addons`, профиль), манифест, semver-резолвер (`depends/provides/load_after/conflicts`), слои, data-патчи (`patches/*.patch.toml`) для реестров данных; команды `addon_list`/`vfs_*`/`addon_report`; `addons_report.json`; интеграция `AssetRoot`→`Vfs` в `gwe-app`/`gwe-headless`/`gwe-configs`/`gwe-render` (шейдеры)/`gwe-ui-xray`; конвертер `import-xray` (контент) в `gwe-tools` | контент-аддон (файлы/патч) меняет игру без правок базы; 2 аддона с одним файлом — победитель по рангу, отчёт; порядок/циклы/`depends` по тестам; без аддонов — идентичные замеры/тесты (дельта в шуме); `--addon-dir` с кириллицей/регистром | unit: Vfs/порядок/патчи; integration: фикстуры-аддоны `content_a/b`, `patch_*`, `dep_cycle`, `dup_id`; регресс существующих тестов `gwe-app`/`gwe-configs` | переписать `ConfigDb` на VFS без регрессий; шейдерный кэш должен учитывать слой; профиль/`addon.lock` формат; Q1/Q2 |
| **API-2. Реестры всех подсистем** | Внедрить `Registry`/`ListRegistry`/`ProviderSlot` в доменные крейты по §4.2–4.14 (итерация 1: items/classes/dialogs/trade/input/cons/cvars/audio/ui-виджеты/рендер-шейдеры-материалы/погода/спавн-точки; итерация 2: остальное); встроенные провайдеры регистрируют всё базовое через `RegistryHub` (dogfooding); data-патчи применяются к реестрам; `registry_list`/`registry_owner`; лимиты-бюджеты вместо констант; перевести часть данных на `[[patch]]`-совместимый вид | каждая подсистема имеет точку регистрации/патча; базовые данные зарегистрированы как `Builtin`; тест «новый предмет/торговец/погода/виджет/команда/действие добавляется аддоном из манифеста/рантайма»; существующие `gwe.*` Lua-функции работают без изменений | unit по каждому реестру; integration: аддон добавляет/патчит запись в каждой подсистеме (фикстуры); регресс всех Lua-тестов | объём (много подсистем): делать параллельно агентами по подсистемам с общим шаблоном; не ломать Lua-поверхность `gwe.*`; Q3/Q8 |
| **API-3. События, хуки, жизненный цикл + Lua API аддонов** | `AddonHost` фазы (§5.1), `AddonScope`/откат; `EventBus`/`HookRegistry` подключены к подсистемам (типизированные события + именованные с схемой; хук-точки в горячих местах §5.3); `ScriptPartHost` → `gwe-lua-api`: модульная модель (`require`, `_ENV`, namespace, `[lua] entry`, `on_load/...`), модули `gwe.addon/registry/hooks/events/fs/cfg/timer/rng/storage/prof/cons/settings` (§6.3), sandbox/capabilities/лимиты (per-tick/память), `addon_reload`/`addon_enable/disable` (L2/L3), `plugin_reload` (заглушка до API-4), `--addon-strict/--addon-debug/--addon-trust`, команды `event_list/hook_list/data_list/timer_list/addon_perf`; `samples/mods` → пакеты (lua-примеры) | Lua-аддон из манифеста регистрирует реестры/события/хуки/команды/опции, сохраняет состояние, перезагружается и выгружается без утечек scope; ошибка в `on_load` откатывает регистрации; `--addon-strict` ловит конфликты; без аддонов — те же замеры; адаптер `addons.*` — начальная часть (опц., после основной) | unit/integration: Lua API (каждый модуль), reload/rollback ×20, protected callbacks, sandbox/лимиты, per-tick бюджет; example-аддон | самый большой по объёму этап (Lua-модули + интеграция); риск несовместимых решений в `EventBus`/`Registry` — закрыт API-0; Q5/Q6 |
| **API-4. Нативный ABI + SDK** | `gwe-plugin` (libloading, теневые копии, хеш/consent/trust, версии/`GwePluginDesc`, `GweEngineApi` диспетчер, падение/выгрузка/перезапуск); `gwe-plugin-sdk` (C-заголовок, `Plugin`, `Ctx`, события/хуки/реестры/VFS/cvar/таймеры/RNG/сейв/сеть-заглушка, примеры); интеграция в `AddonHost` (`[plugin]`, `plugin_reload`, `addon_list`); контрактные тесты ABI; сборка примера на Windows/Linux/macOS (доки + CMake-шаблон `gwe_add_plugin`-аналог / cargo-шаблон) | нативный плагин-фикстура грузится, регистрирует событие/хук/реестр/секцию сейва, вызывается из Lua (`gwe.addon.call`), выгружается без утечек; падение (паника/abort-фикстура) помечает `crashed`, снимает scope, выгружается; несовпадение версии/мажора/`reserved`/хеша — отказ с точной причиной; C-плагин (не Rust) собирается по заголовку и работает | ABI layout (C static_assert + Rust `offset_of`), versioning (старый/новый заголовок), sandbox capabilities, crash/reload ×10, taints, perf (хук ≤ 20 нс) | `unsafe`/FFI: держать в `gwe-plugin`/SDK; кроссплатформенные тесты (Linux/macOS) требуют CI; на Unix падение плагина = процесс (документировать); Q4 |
| **API-5. Сейвы + сеть + детерминизм** | `SaveSectionRegistry` + миграции + `gwe.save.section` + правила missing/new/version; интеграция `LuaSave` (44A/44D/44E) в `gwe-app`/`gwe-headless` (если 44 ещё не подключён — сделать здесь); `Owner`-метки объектов/`skipped`; `RngStreamRegistry` + сохранение потоков; `ContentManifest`/`content_hash` в handshake + `AddonMessage` (protocol v5) + `gwe.net.*` расширения; MP-политики (required/optional, hot reload запрет); детерминизм-тесты/`--determinism-check` | сейв с аддоном сохраняет/восстанавливает секции (версии/миграции), без аддона — предупреждение и пропуск без порчи остального; новый аддон — дефолт; MP: клиент без required-аддона/с другим хешем отклонён, optional работают, аддон-сообщения валидируются, client→server authoritative запрещён; двойной прогон с RNG-аддоном даёт одинаковый снапшот | unit: миграции/лимиты/детерминизм RNG; integration: save roundtrip с фикстурами, fuzz контейнера/секций; memory-net MP-сценарии (mismatch/optional/authority/message), 2-узловой кооп-прогон | зависит от волны 23 (`gwe-sim`/`gwe-net-session` в процессе выноса) и 44A/44D/44E — согласовать порядок (Q10); protocol bump v5 координировать с 23; Q6/Q7 |
| **API-6. Экосистема, инструменты, перф, аудит** | `gwe-addon` CLI полностью (§10.1: new/validate/lint/resolve/graph/pack/hash/catalog export/doc/check/sim), `gwe-compat` (`addons.*` адаптер) + тесты по сценариям gw-site, рендер-пассы/пост-эффекты/доп. хуки, SDK-интеграция (`gwe-sdk`: инструменты/панели аддонов через `gwe.ui`-режим SDK), каталог-адаптер, генерация доков + `--check` в CI, шаблоны/примеры/доки RU+EN, перф-профиль `addon_perf`, аудит безопасности/лимитов/утечек (`AddonScope` stress, fuzz-джобы) | `gwe-addon validate/lint/pack/resolve` работают на фикстурах и на импортированном аддоне GW; адаптер `addons.*` проходит согласованный набор сценариев (документированный список поддержанного); перф-числа §9.4 в норме; `docs/addons.md`/`docs/plugins.md`/`lua_api` RU+EN актуальны (`--check` зелёный) | CLI-тесты (snapshot JSON), compat-сценарии, fuzz-джобы, бенчи, доки-чек | адаптер `addons.*` — по объёму отдельная под-задача/решение Q8; Wasm — по Q4; пассы/пост-эффекты — можно отложить |

### 11.3. Что чем не является (уточнение объёма)

- **Не делаем** в этом плане: реализацию редакторов SDK (план 31), сам каталог (только адаптер),
  волны сети 23, сейвы 44A/44D/44E (только их контракт/подключение в API-5), рефакторинг
  производительности рендера/симуляции.
- **Не меняем** без явного запроса: публичные Rust-API крейтов, на которые есть тесты/доки —
  сохраняем и расширяем аддитивно; Lua `gwe.*` (существующие модули) — только расширяем, ничего
  не переименовываем без слоя совместимости.

### 11.4. Порядок относительно других планов и оценка объёма

- **Волна 23 (`gwe-sim`/`gwe-net-session`, dedicated, LAN):** API-1/API-2/API-3 не зависят от неё и
  могут идти параллельно (файлы: `gwe-assets`, `gwe-configs`, `gwe-lua-api`, новые крейты;
  `gwe-app`/`gwe-headless` — общие точки, надо координировать правки `main.rs`/`console_commands.rs`).
  API-5 (сеть) — после стабилизации 23A–23C (протокол v5 и `ContentManifest` в `gwe-net`, handshake
  в `net_app`/`NetSession`).
- **План 44 (сейвы):** 44B/44C уже есть (`gwe-save` ядро + `LuaSave`); 44A/44D/44E (подключение
  сохранения мира/хуков в приложение/headless) — пересекается с API-5; логично: API-1…API-3 до/во
  время 44A, затем 44A/44D/44E + API-5 вместе (секции аддонов поверх `SaveSectionRegistry`).
- **SDK 31:** API-0…API-4 не зависят (SDK использует те же реестры/хуки позже); `ToolRegistry`/
  ImGui-инструменты аддонов — в SDK-сборке (`gwe-sdk`), в релизном `gwe` нет; API-6 (инструменты/
  панели) — после SDK-0/SDK-1; план 31 может стартовать параллельно API-2/API-3, если нужен
  Level Editor (он сам будет набором встроенных аддонов/провайдеров, что проверяет dogfooding).
  **SDK сам — хост аддонов и плагинов (план 31 §7.1, D28.7):** использует тот же `AddonHost`/реестры
  (`EditorExtensionRegistry`/`ToolRegistry`/`ViewportOverlayRegistry`/`CommandRegistry`/…);
  при старте SDK в план вносятся capability `sdk_tools`, опциональная секция `[sdk]` манифеста
  (расширение API-4/API-6 без ломки schema 1/v1) и append-only таблица `GweSdkApi` v1 для
  редакторских инструментов в нативных плагинах; в релизной сборке этих точек нет (Q12).
- **Планы 38–43 (рендер/перф):** API-2/API-3 используют существующие реестры рендера (шейдеры/
  материалы/погода/детали) — не требуют их завершения; расширенные точки рендера (пассы/пост-эффекты)
  — API-6, после стабилизации `Renderer`/FrameGraph (в планах 35/37/43 — рефакторинг `renderer.rs`).
- **Оценка объёма** (грубая, в «агент-волнах»/человеко-неделях, порядок величины):

| Этап | Новый/изменённый код (LOC, оценка) | Тесты (шт.) | Оценка |
|---|---|---|---|
| API-0 | 3 000–5 000 (крейты `gwe-registry`, SDK-каркас, манифест) | 80–120 | 1 волна |
| API-1 | 4 000–6 000 (`Vfs`, `gwe-addon` загрузчик, `import-xray`) | 100–150 | 1–1.5 волны |
| API-2 | 6 000–10 000 (интеграция реестров по 15+ подсистемам) | 150–250 | 2–3 волны (параллельно по подсистемам) |
| API-3 | 8 000–12 000 (Lua-модули, фазы, событие/хуки, sandbox) | 200–300 | 2–3 волны |
| API-4 | 5 000–7 000 (`gwe-plugin` + SDK + C-заголовок/примеры) | 80–120 | 1.5–2 волны |
| API-5 | 3 000–5 000 (секции/миграции, RNG, manifest/net) | 80–120 | 1–1.5 волны (с 23/44) |
| API-6 | 4 000–8 000 (CLI, compat-адаптер, доки) | 100–200 | 1.5–2 волны |
| Итого | ~33 000–53 000 LOC | ~800–1 200 | ~10–14 волн/этапных спринтов |

(Числа — ориентир планирования; уточнять после API-0. Не включают возможный Wasm-бэкенд и
полный адаптер `addons.*` как отдельные опции.)

---

## 12. Решения владельца по открытым вопросам (Q1–Q12 утверждены)

**Все вопросы Q1–Q12 закрыты владельцем.** Ниже — утверждённые решения; таблица рекомендаций
сохранена для истории (колонка «Рекомендация» = что было предложено, совпадает с решением).

**Утверждено владельцем:**
1. **Q1 — формат манифеста:** TOML, `addon.toml`.
2. **Q2 — раскладка и совместимость:** (a) `content/` + `patches/` + `scripts/` + `native/` + `loc/` + конвертер `import-xray`.
3. **Q3 — приоритет/порядок:** (a) единый: выше в списке = выше и в файлах, и в реестрах.
4. **Q4 — нативный ABI vs Wasm:** только нативный C ABI v1; Wasm исключён (§7.7).
5. **Q5 — модель скриптов/песочница:** (a) LuaJIT основной, `Standard` по умолчанию, `Strict` для `untrusted`.
6. **Q6 — сейвы при отсутствующем/изменённом аддоне:** (b) как поведение по умолчанию — сохранять неизвестные секции, пока аддон не появится; `--save-strict` → отказ.
7. **Q7 — контейнер сохранений:** (a) без ломки формата `GWESAVE\0` v1; метаданные аддонов — секцией `engine.addons`.
8. **Q8 — слой совместимости `addons.*`:** (b) отдельный опциональный встроенный аддон, этап API-6; список поддержанного документируется явно.
9. **Q9 — дефолтные лимиты/бюджеты:** принять §9.3 как стартовые; уточнить замерами на API-3/API-5.
10. **Q10 — порядок относительно 23/44/SDK 31:** (a) API-0…API-4 параллельно волне 23; API-5 после 23/44.
11. **Q11 — права/лицензия и подписи:** (a) пока без подписи, trust локально, `[integrity]` — задел в манифесте.
12. **Q12 — UI-инструменты аддонов:** (a) в релизе только `gwe.ui`-панели, ImGui — в SDK-сборке (план 31).

| # | Вопрос | Варианты | Рекомендация | Что блокирует |
|---|---|---|---|---|
| **Q1** | Формат манифеста | (a) TOML `addon.toml`; (b) упрощённый LTX как в gw-site (`addon.ltx`); (c) JSON | **(a) TOML** — читаем, стандартен, вложенность, схемы; LTX только вход конвертера | API-0 (парсер/схема) |
| **Q2** | Раскладка пакета и совместимость | (a) новый `content/` (и `patches/`, `scripts/`, `native/`, `wasm/`, `loc/`); (b) оставить `gamedata/` как в gw-site; (c) поддерживать оба варианта | **(a) + конвертер `import-xray`**; (b) — источник путаницы с `content/`, (c) — двойная логика | API-1 (VFS/загрузчик), конвертер |
| **Q3** | Приоритет/порядок при равных `order`: единый «выше в списке = выше и в файлах, и в реестрах» (исправление противоречия gw-site) vs сохранить как в gw-site | (a) единый (наша рекомендация); (b) сохранить инверсию для совместимости | **(a)**; для адаптера `addons.*` — флаг инверсии | API-1/API-2 (порядок), матчинг с gw-site |
| **Q4** | Нативный ABI vs Wasm | (a) только нативный C ABI v1; (b) нативный + Wasm-бэкенд с самого начала; (c) только Wasm | **(a) в API-4, Wasm — отдельный этап/фича (API-6)**; (c) — потеря производительности/доступа | API-4/API-6, сборка, зависимости |
| **Q5** | Модель скриптов/песочница | (a) LuaJIT основной, `Standard` по умолчанию, `Strict` для `untrusted`; (b) Lua `Strict` для всех кроме `first_party`; (c) добавить Wasm-скрипты | **(a)**; (b) — сильное ограничение для аддонов; (c) — см. Q4 | API-3 (sandbox), политика trust |
| **Q6** | Сейвы при отсутствующем/изменённом аддоне | (a) пропускать секцию + предупреждение; (b) сохранять «неизвестные» секции до следующей записи; (c) отказ загрузки | **(b)** как поведение по умолчанию (сохранять неизвестные секции, пока аддон не появится), плюс `--save-strict` → отказ; `required`-секции — отказ/предупреждение по настройке | API-5, 44A/44D |
| **Q7** | Контейнер сохранений | (a) оставить `GWESAVE v1`, метаданные аддонов — секцией `engine.addons`; (b) контейнер v2 (новый заголовок/версия) | **(a)** — без ломки формата; v2 только если понадобится после 44 | API-5, совместимость сейвов |
| **Q8** | Нужен ли слой совместимости `addons.*` (и в каком объёме) | (a) не делать, только конвертер/доки; (b) минимальный адаптер (события/хуки/опции/сейв-стейт/консоль); (c) широкий адаптер | **(b) как отдельный опциональный встроенный аддон, этап API-6**, список поддержанного документировать явно | API-3/API-6, объём, ожидания комьюнити |
| **Q9** | Дефолтные лимиты/бюджеты (инструкции/время/память/секции/сеть) | значения из §9.3 vs мягче/жёстче | принять §9.3 как стартовые, уточнить замерами на API-3/API-5 | API-3/API-5, стабильность |
| **Q10** | Порядок относительно 23/44/SDK 31 | (a) API-0…API-4 параллельно 23, API-5 после 23/44; (b) после 23 целиком; (c) после 44 | **(a)** — фундамент/контент/реестры/плагины не зависят от сети; API-5 после 23A–23C и 44A/44D/44E | планирование работ, пересечения файлов `gwe-app` |
| **Q11** | Права/лицензия аддонов и подписи | (a) пока без подписи, trust локально/signed-задел; (b) сразу ed25519-подписи каталога | **(a) задел в манифесте (`[integrity]`), подписи — с каталогом (вне плана)** | каталог/загрузка плагинов `trust=index` |
| **Q12** | UI-инструменты аддонов | (a) только `gwe.ui`-панели в релизе, ImGui — в SDK-сборке; (b) вернуть ImGui-инструменты в релиз (как gw-site) | **(a)** — релизный `gwe` без ImGui-зависимости (план 31), аддоны рисуют через `gwe.ui`; SDK — инструменты редактора | API-3 (UI API), SDK 31, зависимости релиза |

---

## Приложение A. Полный пример `addon.toml`

```toml
schema = 1

[addon]
id = "demo_addon"
name = "Demo Addon"            # или loc-id "st_demo_addon_name"
version = "1.2.0"
kind = "script"                # content|graphics|audio|script|ui|localization|library|location|total_conversion|custom
description = "st_demo_addon_desc"
authors = ["someone"]
license = "MIT"
api_min = "1.0.0"              # версия Addon API (мажор совпадает с движком)
engine = ">=1.0 <2"            # semver range движка GWE
sides = "shared"               # shared|client|server
priority = 0
save_compat = 1

[dependencies]
required = ["demo_lib >=1.2.0", "gw_weather >=2 <3"]
optional = ["demo_hd"]
conflicts = ["other_demo <2.0.0"]
load_after = ["gw_weather"]
provides = ["demo.api@1"]

[[content]]
path = "content"
private = ["textures/demo_addon/secret_*.dds"]

[capabilities]
fs_write = true               # писать только в $addon_data$/demo_addon
net = true
console = true
save = true

[lua]
entry = "demo_addon_main"
modules = ["demo_addon_sub"]

# отдельные точки входа на стороны (если sides = shared)
# [[lua.context]]
# side = "server"
# entry = "demo_addon_server"

[plugin]
name = "demo_addon_native"
abi = 1
api_min = "1.0.0"
required = false

[[settings]]
id = "hits_enabled"
type = "bool"
default = true
label = "st_demo_hits_enabled"
description = "st_demo_hits_enabled_desc"
tab = "gameplay"
order = 50
scope = "saved"                # saved|session|profile

[[settings]]
id = "hits_multiplier"
type = "float"
default = 1.0
min = 0.1
max = 5.0
label = "st_demo_hits_mult"

[save]
sections = ["state", "timers"]

[locales]
languages = ["rus", "eng"]

[catalog]
tags = ["gameplay", "demo"]
homepage = "https://example.invalid/demo_addon"
preview = "ui/demo_addon_preview"

[integrity]
algorithm = "sha256"           # content_hash (заполняется gwe-addon pack)
content_hash = ""
```

Пример data-патча (`patches/items.patch.toml`):

```toml
# патч записи реестра предметов base/любого аддона; владелец = demo_addon
[[patch]]
target = "items:wpn_ak74"
set.cost = 15000               # точечно поле записи

[[patch]]
target = "items:demo_addon_flask"
set = { name = "st_demo_flask", weight = 0.3, cost = 50, kind = "item" }

[[patch]]
target = "trade:trader_demo"   # если запись-список — append элемента
append = "demo_addon_flask"
```

Приложение B. Эскиз C-плагина (минимальный, ABI v1) — см. §7.2/§7.4; полный C-заголовок и
примеры — артефакты этапа API-0/API-4 (`gwe-plugin-sdk`, `examples/c_smoke`).

## Приложение C. Что изучено (для воспроизводимости)

- **GWE:** `gwe/README.md`, `gwe/docs/{architecture,assets,render,console,tools,lua_api,lua_api.en,
  saves,net,ui,gameplay,player,input,audio}.md`, `gwe/plans/{README,03,06,07,08,23,24,25,31,38,
  39,40,41,42,43,44}.md`, `gwe/crates/{gwe-core,gwe-script,gwe-script-lua,gwe-lua-api,gwe-assets,
  gwe-configs,gwe-classes,gwe-items,gwe-dialogs,gwe-ai,gwe-goap,gwe-alife,gwe-world,gwe-save,
  gwe-net,gwe-render,gwe-ui,gwe-input,gwe-app,gwe-headless,gwe-sim,gwe-net-session}/src`,
  `gwe/samples/mods/**`.
- **gw-site (только чтение):** `src/content/docs/wiki/addons/{index,layout,files,patches,slots,
  location_packs,saves,publishing,lua,lua_api,glossary,recipes,troubleshooting}.md`;
  `src/content/docs/wiki/plugins/{index,manifest,loading,build,quick_start,troubleshooting}.md`,
  `plugins/api/*.md`.
- **xray-16 (только чтение):** `src/xrAddonHost/include/gwp/{gwp_api.h,gwp.hpp}`,
  `src/xrGame/addon_*.{h,cpp}`, `src/xrCore/{ContentPatches,LocatorAPI}.{h,cpp}`,
  `src/xrScriptEngine/**`, `src/gw_plugins/{events_meta.json,gen_events_list.py,
  gen_plugin_api_index.py}`.
- **История дизайна (только чтение):** `plans/addons_api_support/{00,07,08,09,10,11,12,13,14,15,
  16,17,18,19,20}-*.md`, `plans/addon_api_ideas/{gaps_lua,gaps_engine,gaps_plugin,spec}.md`,
  `catalog/{README.md,assemble.py}`.
