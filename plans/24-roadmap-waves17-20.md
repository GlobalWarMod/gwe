# 24. План на волны 17–20: классы и конфиги, поведение NPC, торговля/диалоги, шейдеры

> **Статус на 28.12.2026 — Частично реализовано** · [Сводка](README.md#status) · `becdfb2`
>
> Классы, схемы и анимации NPC, торговля, HUD и диалоги вошли в 32–34. Есть классификация шейдеров и deferred-lite.
>
> **Осталось**
>
> Завершить bloom и численное сравнение с эталонными кадрами X-Ray из 20A/20C. Динамические реплики и условия диалогов отслеживает 77.
>
> Проверено по [`render/shader_names.rs:355`](../crates/gwe-render/src/shader_names.rs#L355), [`37-wave20.md`](37-wave20.md).

**Исходный статус:** утверждено разработчиком 2026-12-24 («Давай еще спланируем волны которые сделаешь после
текущих. Так же продолжай делать автономно. 1. Типы классов как в xray-16… 2. Базовая логика НПС, GOAP,
эвалуаторы, выбор анимаций… + торговля, конфиги торговли + диалоги + реакции на события 3. Шейдеры»).
Продолжение `23-roadmap-waves13-16.md` (D21): волны 17–20 идут после 13–16 в порядке, заданном
разработчиком. Порядок и детали — на усмотрение координатора (D23–D25), коммиты — только координатор.

## Факты (разведка 2026-12-24)

- **Классы xray-16**: в `xray-16/src/xrServerEntities/xrServer_Objects*.h` — **109** классов `CSE_*`
  (`CSE_Abstract`, `CSE_ALifeObject`, `CSE_ALifeDynamicObject`, `CSE_ALifeItem*`, `CSE_ALifeCreature*`,
  `CSE_ALifeActor`, зоны, аномалии, вертолёты, машины, смарт-каверы, сквады…). Классы экспортируются в
  Lua как прототипы `cse_*` (`script_engine`), а скрипты GW объявляют свои наследники.
- **Скрипты GW** (`GlobalWar/gamedata/scripts`, 535 файлов): **405** объявлений `class "X"(parent)`;
  12 `se_*.script` прокси (`se_actor`, `se_stalker`, `se_item`, `se_artefact`, `se_zones`,
  `se_smart_cover`, `se_monster`, `se_heli`, `se_car`, `se_level_changer`, `se_new_attachable_item`,
  `se_squad_group`); семейства: `ui_*` 53, `smart_*` 49, `xr_*` 45, `dialogs_*` 18, `task_*` 4;
  логика поведения в GW — `axr_logic`/`axr_beh`/`axr_fight_from_cover`/`axr_stalker_panic`/`axr_trade_manager`.
  `se_actor.script` — `class "se_actor"(cse_alife_creature_actor)` с `on_register/on_unregister`,
  `super(section)`, `SendScriptCallback("se_actor_on_register", self)`, `SIMBOARD`, `story_objects`.
- **Конфиги GW** (`GlobalWar/gamedata/configs`): `system.ltx` 110 КБ, **106** секций, 58 `#include`;
  `creatures/` 172 файла, `weapons/` 306, `gameplay/` 201, `misc/` 665 (в т.ч. `trade`, `items`,
  `outfit`, `outfit_upgrades`, `upgrade_infos`, `squad_descr`, `simulations`, `orders`, `slots`,
  `sound`, `tasks`), `zones/` 23, `models/` 271; `trader.ltx`, `dialogs.xml`, `character_dialogs*.xml`
  (`configs/gameplay`), `evaluation.ltx`, `smart_cover.ltx`, `default_controls.ltx`.
  `gwe-assets::ltx` уже умеет секции, наследование и `#include` (в т.ч. с масками `*.ltx`).
- **Шейдеры GW**: `GlobalWar/gamedata/shaders/r3` — **479** файлов (258 `.ps`, 96 `.vs`, 85 `.s`,
  22 `.h`, 4 `.gs`, 2 `.cs`), `gl/` — 494; семейства `deffer_*`/`deffered_*`, `accum_*` (76), `combine`/
  `mode_*` (41), `flui_*` (38), `water*` (8), `sky*`, `ssao*` (10), `gloss*`, `hud_*` (16), `effects_*` (17),
  `part*` (16), `rain*` (13), `stub*` (15), `shield*`, `gw_*`. Пресеты качества: `rspec_*.ltx` (7 шт.),
  `shaders_new_default.ltx`/`shaders_new_high.ltx`/`shaders_vanilla.ltx` (`r4_new_shader_support`,
  `ssfx_*`, `r2_sun_lumscale*`). Рендер X-Ray — **отложенный** (deferred: `deffer` → `accum` → `combine`),
  GWE сейчас — **forward** с CSM-тенями и тонмаппингом. `./captures` — RenderDoc-дампы кадров (эталон).

## D23. Классы объектов и конфиги «как в xray-16» (принято)

Не переносим C++-классы один-в-один и не тащим Lua-«движок классов» вслепую. Делаем **данные + тонкий
слой совместимости**:

1. **`gwe-classes`** (новый крейт-контракт, чистый Rust): дерево типов объектов X-Ray как данные —
   `ClassId`, `ClassDef { name ("cse_alife_item_weapon"), parent, clsid, script_class, category, flags }`,
   реестр `ClassRegistry`, запросы `is_a(class, base)`, `descendants(base)`, `by_name`, `by_clsid`
   (CLSID из `all.spawn`), `all()`; стартовое наполнение — все 109 `CSE_*` из xray-16 (имя/родитель/
   категория: item/weapon/outfit/ammo/creature/actor/zone/anomaly/heli/car/smart_cover/squad…),
   расширяемое из Lua.
2. **`gwe-configs`** (или модуль `gwe-assets` + `gwe-alife`): типизированные «вьюхи» секций поверх
   `ltx.rs`: `ItemDef`, `WeaponDef`, `AmmoDef`, `OutfitDef`, `CreatureDef`, `ZoneDef`, `AnomalyDef`,
   `SmartTerrainDef`, `SquadDef`, `TradeDef`, `UpgradeDef`; разрешение `class = ...` и наследования
   секций (`base`/`class`/`#include`), стандартные ключи (`cost`, `inv_name`, `inv_weight`, `visual`,
   `hit_power`, `fire_modes`, `ammo_class`, `immunities`, `damage_hit`, `m_*`, `script`-поля). Плюс
   **диагностика покрытия**: сколько секций в `configs/**` разобрано/отброшено и почему (отчёт, не паника).
3. **Lua-совместимость** (`gwe-lua-api::classes` + `gwe-classes-lua`): `class("name", parent)` +
   `super(...)` (семантика X-Ray: метатаблицы, `__index` по цепочке), экспорт `cse_*` прототипов как
   обёрток серверных объектов (`id`, `section_name`, `name()`, `position()`, `clsid()`, `spawn_ini()`,
   `on_register/on_unregister/update`, доступ к данным объекта `gwe-world`/`gwe-alife`), диспетчер
   `clsid → script_class` (аналог `CScriptEngine::class_registrator`), фабрика объектов из `all.spawn`
   и из LTX-секций; первые портированные `se_*.script` — `se_actor`, `se_stalker`, `se_item`, `se_zones`
   (остальные — по мере надобности, с записью в план).
4. **Совместимость**: публичные API крейтов только аддитивно; `all.spawn`-парсер `gwe-alife` не ломать
   (фабрика — надстройка). Сейвы: сериализовать класс/секцию/инвентарь, когда появятся предметы (волна 15).

## D24. Поведение NPC: схемы, GOAP, эвалуаторы, анимации (принято)

У нас уже есть GOAP-ядро (`gwe-goap`: домены/действия/планировщик/sim, `gwe-ai`: восприятие/боевые
сенсоры, `gwe-anim`: OMF-клипы/скелет, `gwe-alife`: граф/спавн/патрули, `gwe-nav`). Перенос
`xr_logic`/`axr_*` буквально (Lua-схемы на 1000 строк) не масштабируется на 1000 NPC и тянет старые
костыли. Поэтому:

1. **Схемы — это GOAP-домены + параметры секций логики.** `walker`, `camper`, `patrol`, `sleeper`,
   `trader`, `combat`/`meet`, `follow`, `smartcover`, `mob_home` → домены `gwe-goap` (часть уже есть в
   `gwe-ai`/`sim`), параметры — из LTX-секций логики (`logic@*`, `gulag`-секции, `smart_cover.ltx`,
   `evaluation.ltx`) через `gwe-configs`.
2. **Селекторы/эвалуаторы**: таблица условий X-Ray (`xr_evaluators_id`/`xr_conditions`: дистанция,
   видимость, урон, шум, `active_cond`, таймеры, состояние отряда) — в Rust (`gwe-ai::selectors`) +
   Lua-расширяемые предикаты (D7): `gwe.ai.register_selector(name, fn)`. Переключение схем — по
   активному селектору, как `xr_logic.switch_to_section`, но в одном месте (Rust), а не в Lua.
3. **Анимации**: конечный автомат `gwe-anim`/`gwe-ai`: состояния `idle/walk/run/walk_aim/run_aim/fire/
   reload/hit/death/crouch/jump`; выбор по скорости/направлению/стойке/оружию/ранению и
   соответствие клипов OMF (`cl_*`/`act_*` в модели NPC); события клипов (шаг, выстрел, перезарядка) →
   звук/урон. В рендере NPC — не 2 клипа (idle+run), а полный набор состояний с кросс-фейдами.
4. **События и реакции**: домен событий `gwe-world`/`gwe-ai` (`Damage`, `Hit`, `Death`, `ActorDamaged`,
   `Hear`, `SquadAlert`, `TradeStarted`), реакции: поиск укрытия/отход/паника/аларм отряда
   (`axr_fight_from_cover`/`axr_stalker_panic`-семантика), доставка в Lua (`gwe.events.on(...)`).
5. **Отряды и ALife**: `Squad { id, members, leader, location, job }`, `SimBoard`
   (`simulation_objects`), привязка к смарт-террейнам (`sim_smart_terrain` из `all.spawn`), оффлайн-
   перемещение по графу с job (`guard/patrol/sleep`), онлайн-переход по дистанции/видимости.
6. **Lua-логика GWE** (для модов): `gwe.logic` — `set_scheme`, `switch_section`, `get_logic`, словарь
   `db.storage`-подобного состояния (совместимые имена — где дёшево, без фанатизма).

## D25. Шейдеры: WGSL-порт семейств GW (принято)

Не копируем 479 файлов HLSL/GLSL и не поднимаем HLSL-компилятор. Переносим **семейства пайплайнов**
WGSL с параметрами из `rspec_*.ltx`/`shaders_*.ltx` и проверкой по эталонным кадрам (`./captures`):

1. **Классификатор blender-имён** (как `CBlender_*` в xray-16): таблица «имя шейдера из `fsL_SHADERS`/
   OGF → семейство GWE» (`deffer_base`, `deffer_detail`, `deffer_lmap`, `accum_*`, `combine*`,
   `water*`, `flui_*`, `sky*`, `hud_*`, `effects_*`, `part*`, `ssao*`, `gloss*`, `stub*`) + отчёт
   покрытия: сколько уникальных имён встречается в уровне/моделях `factory`/`labx8` и сколько
   покрыто пайплайном.
2. **Deferred-цепочка (20A)**: `deffer`-проход (G-buffer/albedo+normal+material либо эквивалент
   forward+ с теми же параметрами) → `accum` (свет: солнце+CSM, омни/спот, hemi, тени) → `combine`
   (сумма, тонмаппинг, bloom/ssao, гамма/grayscale) — с сохранением текущих фич (скиннинг, UI-пасс,
   тонмап `None/Reinhard/ACES`, CSM-тени) и бюджетов (R-0…R-6, GPU ≤6–7 мс на все виды).
3. **Спец-семейства (20B)**: вода/река (`water*`, `flui_*`), небо/погода (`sky*`, `weathers/*.ltx`),
   дождь/частицы/трава (`rain*`, `part*`, `gl/`-варианты где нужны), эффекты/щиты/HUD-оверлеи
   (`effects_*`, `hud_*`), SSAO/glossier (`ssao*`, `gloss*`).
4. **Пресеты качества**: `--rpreset minimum|low|default|high|extreme` (+ `--rspec <file>`), значения
   параметров — из `rspec_*.ltx`/`shaders_new_*.ltx`; переключение без перезапуска, если дёшево.
5. **Валидация**: все WGSL-пайплайны компилируются через naga при старте/в тестах (тест на каждый
   пайплайн); сравнение с эталоном по семействам: скриншоты GWE vs эталонные кадры X-Ray/RenderDoc
   (глазами + численно: средняя яркость/цвет/гистограмма); GPU-замеры до/после.

## Волна 17 — «Классы, конфиги предметов/существ, Lua-классы»

| Агент | Крейты/файлы | Задачи | Критерий приёмки |
|---|---|---|---|
| **17A** «`gwe-classes`: дерево классов X-Ray» | новый `crates/gwe-classes` (+ `Cargo.toml` members) | `ClassId`, `ClassDef`, `ClassRegistry`; дерево из 109 `CSE_*` (`xrServer_Objects*.h`) с категориями и CLSID (таблицы `xrServer_Objects*`/`clsid` из `all.spawn`); `is_a/descendants/by_name/by_clsid`; расширение из кода/Lua; тесты (иерархия, CLSID, поиск) | `cargo test -p gwe-classes`; сверка числа классов с xray-16 (отчёт: сколько в реестре из 109, какие пропущены и почему) |
| **17B** «`gwe-configs`: типизированные конфиги LTX» | новый `crates/gwe-configs` (или `gwe-assets` + модуль) | Загрузчик `ConfigDb` поверх `gwe-assets::ltx` (секции, наследование, `#include`): `system.ltx` (`[definitions]`, `class=`), `creatures/*.ltx`, `weapons/*.ltx`, `items`/`ammo`/`outfit`/`upgrades` (`configs/misc`), `zones/*.ltx`, `trade` (`misc/trade`, `trader.ltx`); вьюхи `ItemDef`/`WeaponDef`/`AmmoDef`/`OutfitDef`/`CreatureDef`/`ZoneDef`/`TradeDef`; отчёт покрытия по всем файлам (сколько секций/ошибок/пропусков), тесты на реальных `D:\Games\GlobalWarRust\gamedata\configs` | Разбор `system.ltx` + `creatures` + `weapons` без падений; отчёт: секций всего/разобрано/ошибок; `cargo test -p gwe-configs` зелёные |
| **17C** «Lua-классы и серверные объекты (se_*)» | `crates/gwe-lua-api` (новый модуль `classes`), `crates/gwe-classes` (Lua-мост), `samples/mods`, тесты | `class("name", parent)` + `super(...)` (метатаблицы X-Ray), экспорт `cse_*`-прототипов (обёртки над объектами `gwe-world`/`gwe-alife`: `id`, `section_name`, `name()`, `position()`, `clsid()`, `spawn_ini()`, `on_register/on_unregister/update`), диспетчер `clsid → script_class`, фабрика объектов из `all.spawn` + LTX-секций; портировать `se_actor`, `se_stalker`, `se_item`, `se_zones` (минимально работающие: регистрация, `on_register`), пример мода; тесты (3-уровневое наследование, `super`, диспетчер, спавн объекта, вызов `on_register` из сим-тика) | `gwe-headless`/`gwe-app`: демо-мод загружает классы, спавнит объект из `all.spawn` и вызывает его Lua-методы; тесты зелёные; число портированных `se_*` зафиксировать |

## Волна 18 — «Поведение NPC: схемы/эвалуаторы, анимации, реакции/отряды»

| Агент | Крейты/файлы | Задачи | Критерий приёмки |
|---|---|---|---|
| **18A** «Схемы/селекторы/эвалуаторы» | `gwe-goap`, `gwe-ai`, `gwe-configs` (чтение LTX-логики) | GOAP-домены/действия для `walker`, `camper`, `patrol`, `sleeper`, `combat`/`meet`, `follow`, `mob_home` (что уже есть в `gwe-ai`/`sim` — переиспользовать, не дублировать); загрузка параметров из LTX-секций логики (`logic@*`, `gulag`-секции, `evaluation.ltx`, `smart_cover.ltx`) через `gwe-configs`; селекторы/условия (`xr_evaluators_id`-подобные: дистанция, видимость, урон, шум, таймеры, активная секция) в Rust + Lua-предикаты `gwe.ai.register_selector`; переключение активной схемы/секции как `xr_logic.switch_to_section`; Lua-слой `gwe.logic` (set_scheme/switch_section/get_logic); тесты и сим-прогоны | `gwe-headless --sim-agents N`: NPC реально проходят patrol-цепочки по навигации, переключают схемы по условиям (лог/счётчики: смен схем >0, достижений точек >0); 1000 NPC tick ≤ 4 мс (замер); детерминизм на 1 потоке |
| **18B** «Анимации NPC: автомат состояний» | `gwe-anim`, `gwe-ai`/`gwe-app` (рендер NPC), `gwe-app/src/npc.rs`/`sim_view.rs` | `AnimationStateMachine` в `gwe-anim`: состояния `idle/walk/run/walk_aim/run_aim/fire/reload/hit/death/crouch/jump`, переходы, кросс-фейд, события клипов (шаг/выстрел/перезарядка); выбор по скорости/направлению/стойке/оружию/ранению; сопоставление клипов OMF (`cl_*`/`act_*`) из модели NPC; рендер NPC: полный набор состояний (не только idle+run), корректная привязка к скелету/палитре (GPU skinning уже есть); тесты (таблица переходов, выбор клипа, события), скриншоты/лог | Тесты зелёные; в прогоне `--sim-render` NPC визуально меняют анимации (idle→run→fire→death), события клипов приходят в сим (шаги/выстрелы); CPU-подготовка NPC не выросла > бюджета (замер до/после) |
| **18C** «События, реакции, отряды/ALife» | `gwe-ai`, `gwe-alife`, `gwe-world`, `gwe-headless`/`gwe-app` | Событийный домен (`Damage/Hit/Death/ActorDamaged/Hear/SquadAlert/TradeStarted`), реакции: паника/поиск укрытия/отход/аларм (`axr_fight_from_cover`/`axr_stalker_panic`-семантика) поверх боевого домена (волна 12 `combat.rs`); `Squad {id, members, leader, location, job}`, `SimBoard`, привязка к `sim_smart_terrain` из `all.spawn`, оффлайн-джобы (guard/patrol/sleep) и переходы онлайн/оффлайн; доставка событий в Lua (`gwe.events.on`) | Сим-прогон: бой/реакции идут (счётчики: alert/retreat/panic/cover >0), отряды двигаются по графу в оффлайне и переходят в онлайн; детерминизм на 1 потоке; tick в бюджете (≤4 мс на 1000 NPC); тесты зелёные |

## Волна 19 — «Торговля, диалоги, предметы/экипировка и HUD-API»

| Агент | Крейты/файлы | Задачи | Критерий приёмки |
|---|---|---|---|
| **19A** «Торговля» | новый `gwe-trade` (или `gwe-items`/`gwe-world`), `gwe-configs` (`TradeDef`/`trader.ltx`/`misc/trade`), `gwe-lua-api` | Инвентарь/кошелёк (`money`), модели торговли: список товаров/закупок торговца (секции `misc/trade/*.ltx`, `trader.ltx`), buy/sell с ценами (`cost`, наценка/условия), перенос предметов между инвентарями, `axr_trade_manager`-семантика (ассортимент по фракции/рангу, обновление), Lua-API `gwe.trade.*`/`gwe.inventory.*`; тесты (покупка/продажа, нехватка денег/веса, транзакции не теряют предметы) | Тесты зелёные; интеграция в сим (торговец + игрок: покупка/продажа через API из Lua-мода), roundtrip снапшота (инвентари/деньги); счётчики/лог |
| **19B** «Диалоги» | новый `gwe-dialogs` (парсер `dialogs*.xml`/`character_dialogs*.xml`), `gwe-lua-api`, `gwe-ui` (рендер), `gwe-app` | Парсер X-Ray диалоговых XML (фразы, ответы, `dialog`-условия/действия, ссылки на `dialogs.xml`), движок диалога (текущий узел, выбор игрока, условия/скриптовые действия, переходы, завершение), UI-экран диалога на `gwe-ui` (текст/варианты, навигация действиями из `gwe-input`), Lua-API `gwe.dialogs.*`; портировать/адаптировать одну ветку `dialogs.xml`+`character_dialogs` как пример; тесты (парсинг, прохождение ветки, условия/действия) | XML парсится без падений (отчёт: файлов/фраз/ошибок); в `gwe-app` открывается диалог с NPC-торговцем (скриншот), выбор варианта меняет состояние; тесты зелёные |
| **19C** «Предметы, экипировка, апгрейды, HUD/Lua» | `gwe-items` (новый или расширение), `gwe-app` (HUD/инвентарь на `gwe-ui`), `gwe-lua-api` | Реестр предметов из `gwe-configs` (`ItemDef`/`WeaponDef`/`OutfitDef`/`UpgradeDef`), экипировка/слоты (`slots`, `outfit`), апгрейды (`outfit_upgrades`/`upgrade_infos`) хотя бы базово (применение/статы), HUD игрока (здоровье/стамина/патроны/деньги) на `gwe-ui`, инвентарь-экран (список, выбор, действия), Lua-API `gwe.actor.*`/`gwe.inventory.*`; события `player_damaged`/`item_picked`/`money_changed` | Экран инвентаря и HUD в `gwe-app` (скриншоты); `gwe-headless` с модом: подбор/экипировка/апгрейд меняют статы (числа); тесты зелёные; документация API (`gw-site` вики + changelog — по правилам проекта) |

## Волна 20 — «Шейдеры: WGSL-порт семейств GW, deferred-цепочка, небо/вода/эффекты, пресеты»

| Агент | Крейты/файлы | Задачи | Критерий приёмки |
|---|---|---|---|
| **20A** «Классификатор blender-имён + deferred-lite (deffer/accum/combine)» | `gwe-render` (новые WGSL-модули + пайплайны), `gwe-assets-xray` (сбор имён шейдеров), `gwe-app` (флаги) | Таблица `blender-имя → семейство GWE` (по `xray-16` `blender_compile`, `r3/*.s`); отчёт покрытия имён по `factory`/`labx8` (уникальные имена × частота); WGSL `deffer` (albedo/normal/material) → `accum` (солнце+CSM, омни/спот, hemi) → `combine` (сумма+тонмап+bloom/SSAO+гамма); сохранить текущие фичи/флаги/бюджеты; `--rpreset`/`--rspec` с чтением `rspec_*.ltx`/`shaders_new_*.ltx` (базовый набор параметров) | Все пайплайны валидируются naga (тесты); скриншоты factory/labx8 до/после; GPU ≤ бюджетов (замер по видам и суммарно); покрытие имён: отчёт (сколько из N уникальных имён → пайплайн/стаб); тесты `gwe-render`/`gwe-app` зелёные |
| **20B** «Вода/небо/погода/частицы/эффекты» | `gwe-render`, `gwe-assets-xray`/`gwe-configs` (`weathers/*.ltx`) | WGSL-пайплайны: вода/река (`water*`/`flui_*`-семантика: прозрачность+отражение/рябь, течение), небо/скайбокс + процедурная погода из `weathers/*.ltx` (градиент/солнце/облака или скайбокс-куб), дождь/частицы/трава (базово), эффекты (`effects_*`/`hud_*`/щиты — по востребованности `factory`/`labx8`), SSAO/gloss (если уже есть — привести к параметрам); переключение по пресетам | Скриншоты: вода прозрачна/течёт, небо/погода меняется по `weathers`, дождь/частицы видны; GPU-замеры; тесты валидации WGSL; отчёт покрытия семейств |
| **20C** «Эталоны и приёмка шейдеров» | `gwe-render`/`gwe-app` (сравнение), `plans` | Снять эталонные кадры X-Ray (из `./captures` RenderDoc-дампов либо скриншотов оригинала, если доступны) по сценам: factory день, labx8, вода, небо; сравнение GWE vs эталон (средняя яркость/цвет/контраст/гистограмма, визуальный разбор); подтянуть расхождения параметров (`r2_sun_lumscale*`, экспозиция/тонмап, насыщенность); финальные замеры CPU/GPU/DC по видам; отчёт и `plans/<N>-wave20.md` | Таблица «семейство → портировано/параметры/скриншот/GPU мс»; расхождения с эталоном описаны числами; все тесты `--workspace` зелёные; коммит |

## После волны 20 (набросок, D26 — уточнить после 17–20)

- **21**: задачи/PDA/сюжет (`task_*`, `game_graph`/`game_story_ids`, `game_tasks`), квестовый движок; полный
  цикл «взял задание → пошёл → поговорил → получил награду».
- **22**: PBR-материалы (THM bump/spec/detail → нормали/шероховатость), доводка теней (slope bias,
  кэш каскадов, per-view resolution), LOD/Hi-Z/GPU-driven, оптимизация симуляции (из волны 16).
- **23**: редактор/моддинг-тулинг (валидатор конфигов, миграция аддонов на `gwe-classes`, вики).

## Правила автономии (продолжение D21)

- Порядок волн 17→18→19→20; внутри волны — 3 агента на непересекающихся файлах, сборка в
  `D:\Games\gwe-targets\agent-<имя>` (только D:), каталоги агентов после приёмки удаляются.
- Приёмка каждой волны: `cargo test --workspace`, независимое ревью diff (`code-reviewer`), релизная
  сборка `gwe`/`gwe-headless`, **реальные прогоны движка** (`gwe-app --play/--sim/--ui*`, `gwe-headless`
  с `--alife`/`--combat`/`--lua`), скриншоты/логи/счётчики, багфикс найденного до коммита, отчёт
  `plans/2X-waveN.md`, обновление индексов `plans/README.md` и `gwe/README.md`, коммит (русский для
  `GlobalWar`, английский для `gwe`; чейнджлог на русском).
- Если находка меняет приоритет (как `state = Some(st)` в волне 11) — чинить сразу отдельным коммитом.
- Публичные API и существующие флаги не ломать; новая функциональность аддитивна. Документация Lua
  API — в `gw-site/src/content/docs/wiki/addons/lua_api.md` и английской версии + `changelog.md`.
- Всё, что не вышло/перенесено — явно записать в план (что и почему), не выдавать за сделанное.
