# Документация GWE (GlobalWar Engine)

Здесь — вся техническая документация движка **GWE**: как он устроен, какие ресурсы
X-Ray/GlobalWar читает, как рендерит и что умеет в рантайме. Документы про **код**
(`gwe/crates/**`), а не про мод и не про `xray-16`.

## Как читать доки

1. **[architecture.md](architecture.md)** — общая картина: контрактные крейты и адаптеры,
   граф workspace, модель кадра и тика, цикл приложения, потоки, конфигурация, тесты.
2. **[assets.md](assets.md)** — форматы ресурсов и где они разбираются: LTX/XML, OGF/OMF,
   DDS/THM, OGG, уровни, конфиги, классы; раскладка `<root>/gamedata` и `appdata`.
3. **[render.md](render.md)** — пайплайн рендера: виды, forward/deferred-lite, шейдеры WGSL,
   тени, погода/небо/облака/вода/дождь, пресеты, флаги, метрики и замеры.
4. **[console.md](console.md)** — реестр CVars, флаги CLI → cvar'ы, встроенная консоль,
   окно лога, оверлей статистики, headless-конфиг.
5. **[tools.md](tools.md)** — инструменты разработчика: `frame-metrics`, `gwe-asset-dump`,
   `gwe-headless`, `gwe-profiler`, `--profile`, `--screenshot`, `--report-shaders`,
   `tools/w20_baseline.py`, бенчмарки.
6. **[lua_api.md](lua_api.md)** ([en](lua_api.en.md)) — Lua API для модов (`gwe.input.*`,
   `gwe.items.*`, `gwe.classes.*`, `gwe.logic`/`gwe.ai`, `gwe.alife.*`, `gwe.trade.*`,
   `gwe.dialogs.*`, `gwe.cvars.*`, `gwe.ui.*`).
7. **[net.md](net.md)** — сеть (хост/клиент, `--host`/`--connect`, handshake, статус);
   **[saves.md](saves.md)** — снапшоты симуляции и что с сейвами.
8. **Подсистемы:** [gameplay.md](gameplay.md) (мир, ИИ, ALife, предметы, диалоги, физика),
   [player.md](player.md) (игрок `--play`), [input.md](input.md) (ввод и привязки),
   [audio.md](audio.md) (звук), [ui.md](ui.md) (UI и Lua-UI).
9. **[changelog.md](changelog.md)** — что и когда появилось, с проверочными числами.

Если ищешь ответ про конкретную подсистему — смотри таблицу ниже; если ответа нет,
он должен быть в исходниках крейта (`crates/<crate>/src/lib.rs` — там doc-комментарии
верхнего уровня), в плане (`plans/<NN>-*.md`) или в [changelog.md](changelog.md).

## Карта документации

| Файл | О чём | Для кого |
|---|---|---|
| [architecture.md](architecture.md) | Архитектура движка: контрактные крейты (R10) и адаптеры, граф 45 крейтов workspace, модель кадра (виды, FrameGraph, параллельное кодирование, present-блит), модель симуляции (фикс 60 Гц, отвязка от рендера, интерполяция), структура `gwe-app` (`main.rs` и модули), поток данных asset → GPU, потоки, слои конфигурации (CLI > `gwe_settings.ltx` > дефолт), ошибки/логи, детерминизм и тесты, техдолг (реальные размеры файлов) | Разработчикам движка, всем, кто входит в код |
| [assets.md](assets.md) | Поддерживаемые форматы ресурсов X-Ray/GlobalWar и модули-парсеры: LTX (`gwe-assets`), XML/строки/шрифты UI (`gwe-ui-xray`), OGF/OMF/скелеты (`gwe-assets-xray`, `gwe-anim`), DDS/THM (BC1–BC5, мипы, кубокарта неба), OGG/WAV (`gwe-audio-cpal`, `gwe-sound`), уровни (`level`, `level.geom`, `level.cform`, `level.ai`, `level.game`, `level.spawn`, `level.details`, секторы/порталы), конфиги (`gwe-configs`, `gwe-items`, `gwe-dialogs`), классы (`gwe-classes`), раскладка `<root>/gamedata` и записываемые пути `appdata`, ограничения (L2 не поддерживается) | Геймдизайнерам/контентщикам, тем, кто разбирается с ресурсами мода |
| [render.md](render.md) | Рендер: виды `Primary`/`ScopeLens`/`RearView`, forward и deferred-lite, классификатор шейдеров GW, пресеты `--rpreset`/`--rspec`, погода/небо/облака/вода/дождь/молнии/флейры, флаги рендера CLI, метрики, финальные замеры, внешние WGSL и кэш компиляции | Разработчикам рендера и тем, кто снимает A/B-скриншоты |
| [console.md](console.md) | CVars: реестр, типы, флаги `archive`/`runtime`, архив `appdata/gwe_settings.ltx`, таблица cvar'ов по подсистемам, маппинг всех флагов CLI → cvar'ы, применение на лету, консоль в окне (клавиши, команды, подсказки, история), окно лога, оверлей ФПС (F3, `r_showfps`) | Разработчикам и тестировщикам, всем, кто крутит настройки в рантайме |
| [tools.md](tools.md) | Инструменты: `frame-metrics` (статистика/дифф PNG), `gwe-asset-dump`, `tools/w20_baseline.py` (сценарии-прогоны + diff), `gwe-headless` (demo bench и world sim, снапшоты), `gwe-profiler` (режимы, JSON/CSV, Tracy), `--profile`, `--metrics-out`, `--screenshot` (пиксельная статистика), `--report-shaders`, бенчмарки крейтов, воспроизведение A/B | Разработчикам, тестировщикам, тем, кто измеряет производительность |
| [lua_api.md](lua_api.md) | Lua API движка для модов: `gwe.input`, `gwe.items`/`gwe.inventory`/`gwe.actor`/`gwe.events`, `gwe.classes`, `gwe.logic`/`gwe.ai`, `gwe.alife`, `gwe.trade`, экипировка/апгрейды, `gwe.dialogs`, `gwe.cvars`, `gwe.ui` | Авторам аддонов и модов |
| [lua_api.en.md](lua_api.en.md) | То же на английском (структура и заголовки 1:1 с `lua_api.md`) | Авторам аддонов, не читающим по-русски |
| [net.md](net.md) | Сетевой слой приложения: флаги `--host`/`--connect`/`--port`/`--max-clients`/`--name`, handshake (`ClientHello`/`ServerWelcome`/`ServerReject`), отпечаток уровня, статус `net`, 22A–22C (репликация/предсказание/интенты/Lua `gwe.net.*`/HUD), 23A (`--dedicated`/`--config`), 23B (бюджет/приоритеты/частоты, ключи `[server]`, замеры 4/8/16 клиентов), 23C (кооп-сценарий, реконнект в grace-окне, LAN-обнаружение `GWE1`, `--lan-discover`), 44E (dedicated `--save/--load` на `GWESAVE`, секции `Meta/World/Players/Items/Intents`, reconnect-сессии) | Разработчикам сети/мультиплеера |
| [addons.md](addons.md) | Аддоны и плагины (план 45, API-0/API-1a/API-2a/API-2b): `gwe-registry`, манифест `addon.toml` schema 1 (парсер/валидатор/JSON-schema; Wasm исключён Q4), нативный C ABI v1 (`gwe_plugin_api.h`/`gwe-plugin-sdk`), `Vfs`-слои, discovery/резолвер/профиль/`addon.lock`/data-патчи, CLI `gwe-addon` (`validate/resolve/graph/verify-lock/hash/import-xray`), `import-xray`, доменные реестры API-2a (cvar/items/configs/classes/dialogs/input/sound/ui) и API-2b (ALife/AI/GOAP/nav/world, render, net/save/audio/physics), карта следующих этапов API-1b/API-2b-int/API-3…API-6 | Разработчикам движка и будущим авторам аддонов/плагинов |
| [viewmodel.md](viewmodel.md) | HUD-риг оружия и решатель автоцентрирования прицела (`gwe-viewmodel`, план 47): `ViewModelRig`/`ScopeMount`/`AimParams`, точное условие центра (NDC 0,0), `aim_offset_to_center`, режимы поворота, `wpn_scope`/`wpn_scope_2`/`dot`, бленд/кэш, фолбэки, тесты на реальных OGF и микробенч | Разработчикам HUD/viewmodel и авторам оружейных аддонов |
| [attachments.md](attachments.md) | Ядро аттачей `gwe-items` (план 47, волна 1): `AttachmentDef`/`MountTypeDef`/`SocketDef`, 6 реестров, `AttachmentTree`, `attach/detach/replace/auto/spawn_defaults`, 12 кодов отказа, конфликтные зоны, вес/цена/статы, legacy-парсер LTX, реальное покрытие GW, тесты/ограничения |
| [hud_items.md](hud_items.md) | HUD-профили рук и оружия `gwe-items` (план 48): `HudSlot::{Right,Left}`, 5 состояний рук, `hud_item_measures`/`ancor_N`/`_16x9`, профили `player_hud_section`, `HudRigState`/задел H2, `LaserConfig`/парсинг `laser_*`, реальное покрытие GW, тесты/ограничения |
| [scripting.md](scripting.md) | Скрипты Lua (план 49, W0/W1): X-Ray-совместимый namespace `scripts/<name>.script`/`.lua` + каноническая раскладка `scripts/<name>/main.lua`, `require`/`package`/`io`/`dofile`/`loadfile` через VFS, песочницы `Trusted`/`Standard`/`Strict`, W0-шим (`_g`/`utils`/`db`/колбэки/`level.name`/`sound_object`/заглушки), реальные GW-скрипты, API/тесты/ограничения | Разработчикам движка, авторам аддонов и портируемых GW-скриптов |
| [changelog.md](changelog.md) | Хронология изменений движка (волны, планы, что добавлено/исправлено/оптимизировано, числа проверок) | Всем; первое место, куда смотреть «когда это появилось» |
| [gameplay.md](gameplay.md) | Симуляция мира и игровая логика: `WorldSim`, навигация, GOAP/ИИ, ALife, снапшоты, классы и конфиги, предметы, диалоги, анимация NPC, контракт физики | Разработчикам геймплея и авторам модов |
| [player.md](player.md) | Игрок от первого лица (`--play`): ввод → желаемая скорость → кинематическая капсула Rapier → камера; фиксированные 60 Гц, шаг по ступеням, захват курсора | Разработчикам движения/физики игрока |
| [input.md](input.md) | Ввод: события платформы (`gwe-platform`), семантические действия (`gwe-input`), склейка в приложении, `appdata/controls.ltx`, `gwe.input.*` | Разработчикам UI/управления |
| [audio.md](audio.md) | Звук: контракт `gwe-audio`, адаптер `gwe-audio-cpal` (cpal + symphonia), `gwe-sound` (банк + директор), склейка в приложении | Разработчикам звука |
| [ui.md](ui.md) | UI: ядро `gwe-ui`, экраны GW (`gwe-ui-xray`), оверлеи (консоль, статистика, лог), Lua-UI (`--ui-lua`, `gwe.ui.*`) | Разработчикам UI и авторам UI-аддонов |
| [saves.md](saves.md) | Сохранения и снапшоты: контейнер `GWESAVE\0` v1 (`gwe-save`), секции/слоты/Lua-хуки `gwe.save.*`, конвейер 44A в `gwe-app` (`save_app/`, `--save`/`--load`, консоль `save`/`load`/`saves`, политика неизвестных секций), 44D (меню сохранений `--save-menu`/`savemenu`, секция `Preview`, F5/F9, автосейв `save_autosave`/`--autosave`, `saves delete`), 44E (dedicated-сейвы `GWESAVE` с `Meta/World/Players/Items/Intents`), ограничения 44E-клиент/миграции | Разработчикам симуляции/сейвов |

> Все перечисленные файлы есть в `gwe/docs` на момент сборки индекса. Сетевой док называется
> `net.md` (на него ссылаются `console.md` §8 и `plans/25-network-mp.md`).

## Правила ведения документации

* **Каждая новая возможность документируется в своём файле и в [changelog.md](changelog.md).**
  Появился cvar или флаг CLI — в [console.md](console.md) (таблица cvar'ов + маппинг флагов);
  новый шейдер/пасс/сэмпл — в [render.md](render.md); новая функция или модуль Lua —
  в [lua_api.md](lua_api.md) **и** [lua_api.en.md](lua_api.en.md) (структура и заголовки 1:1);
  формат ресурса — в [assets.md](assets.md); инструмент — в [tools.md](tools.md);
  архитектурное решение/новый крейт/поток — в [architecture.md](architecture.md).
* **Документация GWE живёт только в `gwe/docs`.** Вики мода на `gw-site`
  (`gw-site/src/content/docs/wiki/…`) относится к `xray-16`/GlobalWar — её правки
  синхронизируются с движком `xray-16`, а не с GWE, и наоборот: новые cvar'ы, флаги и
  API GWE в вики `xray-16` не вносим.
* **Планы и спеки — в `gwe/plans`** (`plans/NN-*.md`), не в `docs`. В `docs` — только
  описание того, что уже в коде; план, по которому ещё идёт работа, из `docs` ссылается
  (`plans/42-external-shaders.md` и т.п.).
* **Факты — только из кода, тестов и замеров.** Числа (FPS, мс, МБ, количества) берутся из
  прогона или из `changelog.md`; ссылки на код — с путём и, где полезно, номером строки
  (`crates/gwe-app/src/main.rs:3505`). Никаких «примерно так» и выдуманных возможностей:
  если чего-то нет — пишем в «Ограничения».
* **Язык — русский**, технические термины и идентификаторы (имена cvar'ов, функций, файлов,
  модулей) — в оригинале (английском), как в остальных доках GWE.
* Доки не дублируют друг друга: подробности рендера — в `render.md`, cvar'ов — в
  `console.md`, форматов — в `assets.md`; остальные файлы ссылаются на них.
