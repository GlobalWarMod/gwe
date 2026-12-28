# 46. Бриф геймплейных возможностей xray-16 → что нужно реализовать в GWE

> **Статус на 28.12.2026 — Реализовано** · [Сводка](README.md#status) · `becdfb2`
>
> Бриф и дорожная карта W-1–W-9 составлены. По рекомендациям появились центрирование, `AttachmentTree`, вторая рука, стадии оружия и `StoryIndex`.
>
> **Границы реализации**
>
> Полный паритет LTX, исполняемые квесты, КПК, достижения, радио и полноценный онлайн/офлайн ALife ещё открыты. Транспорт отложен владельцем.
>
> Проверено по [`viewmodel/solver.rs:343`](../crates/gwe-viewmodel/src/solver.rs#L343), [`app/viewmodel_app/hands.rs:1020`](../crates/gwe-app/src/viewmodel_app/hands.rs#L1020).

Исходный статус: **ресерч/проектирование**, код движка не менялся. Дата: 2026-12-26.
Документ-спутник: [46-xray16-gameplay-matrix.md](46-xray16-gameplay-matrix.md) — детальная
пофичевая матрица (218 строк) «домен → фича → как в xray-16 → статус в GWE → рекомендация →
сложность/приоритет → риски».
Связанные документы: [45-addon-plugin-api.md](45-addon-plugin-api.md) (реестры/хуки/аддоны),
[44-full-saves-lua-hooks.md](44-full-saves-lua-hooks.md) (сейвы),
[24-roadmap-waves17-20.md](24-roadmap-waves17-20.md) (D23/D24/D25), [25-network-mp.md](25-network-mp.md),
[31-sdk-editors.md](31-sdk-editors.md), [README.md](README.md), `docs/gameplay.md`, `docs/lua_api.md`,
`docs/player.md`, `docs/architecture.md`, `docs/saves.md`.

## Оглавление

- [1. Резюме и метод](#1-резюме-и-метод)
  - [1.1. Цель и границы](#11-цель-и-границы)
  - [1.2. Источники и как они читались](#12-источники-и-как-они-читались)
  - [1.3. Легенда: статусы, уверенность, пробелы](#13-легенда-статусы-уверенность-пробелы)
  - [1.4. Что значит «реализация своя»](#14-что-значит-реализация-своя)
- [2. Сводная матрица по доменам](#2-сводная-матрица-по-доменам)
- [3. Анализ по доменам](#3-анализ-по-доменам)
  - [3.1. Персонаж / актор](#31-персонаж--актор)
  - [3.2. Инвентарь и предметы](#32-инвентарь-и-предметы)
  - [3.3. Система оружия](#33-система-оружия)
  - [3.4. Система аттачей (детально)](#34-система-аттачей-детально)
  - [3.5. HUD и руки игрока (детально)](#35-hud-и-руки-игрока-детально)
  - [3.6. Детекторы, артефакты, аномалии, зоны](#36-детекторы-артефакты-аномалии-зоны)
  - [3.7. Физические объекты, гранаты, взаимодействие](#37-физические-объекты-гранаты-взаимодействие)
  - [3.8. Торговля](#38-торговля)
  - [3.9. Диалоги и инфопорции](#39-диалоги-и-инфопорции)
  - [3.10. Задания, квесты, стори-логика, триггеры](#310-задания-квесты-стори-логика-триггеры)
  - [3.11. PDA: карта, контакты, рейтинг, энциклопедия, статистика, достижения](#311-pda-карта-контакты-рейтинг-энциклопедия-статистика-достижения)
  - [3.12. Фракции, отношения, войны](#312-фракции-отношения-войны)
  - [3.13. ALife: онлайн/оффлайн, сквады, смарт-террейны, спавн, стори-ид, рестрикторы](#313-alife-онлайноффлайн-сквады-смарт-террейны-спавн-стори-ид-рестрикторы)
  - [3.14. AI-схемы и поведение NPC/монстров](#314-ai-схемы-и-поведение-npcмонстров)
  - [3.15. Анимации, стейт-машины, переходы](#315-анимации-стейт-машины-переходы)
  - [3.16. Звук, радио, озвучка как геймплей](#316-звук-радио-озвучка-как-геймплей)
  - [3.17. Транспорт](#317-транспорт)
  - [3.18. Сейвы, загрузка, скриптовые события и колбэки](#318-сейвы-загрузка-скриптовые-события-и-колбэки)
- [4. Итоговый план](#4-итоговый-план)
  - [4.1. Волны и зависимости](#41-волны-и-зависимости)
  - [4.2. Пробелы в API аддонов (gaps)](#42-пробелы-в-api-аддонов-gaps)
  - [4.3. Открытые вопросы владельцу](#43-открытые-вопросы-владельцу)
  - [4.4. Риски](#44-риски)
  - [4.5. Что уже есть в GWE и работы не требует](#45-что-уже-есть-в-gwe-и-работы-не-требует)
- [5. Ограничения и что не проверялось](#5-ограничения-и-что-не-проверялось)

---

## 1. Резюме и метод

### 1.1. Цель и границы

**Цель.** Собрать из исходников `xray-16` (форк OpenXRay с правками GlobalWar), вики мода
(`gw-site`) и реальных конфигов/скриптов `GlobalWar` полный перечень **геймплейных**
возможностей движка и для каждой ответить на три вопроса:

1. как это устроено в xray-16 (файлы/классы/ключи конфигов — как доказательство);
2. есть ли это в GWE сейчас (крейт/функция/план) и насколько;
3. что и как делать в GWE — **своей реализацией**, без переноса кода xray-16.

**Границы.**

- В фокусе — **геймплей**: актор, инвентарь, оружие/аттачи/апгрейды, броня, детекторы/артефакты/
  аномалии, торговля, диалоги, задания, PDA, фракции, ALife, AI-схемы, анимации/звук/транспорт,
  сейвы и скриптовые события.
- Рендер, физика, сеть, UI-рендер упоминаются **только** там, где влияют на геймплей
  (например, HUD-риг — это и рендер, и геймплей; hit-иммунитеты — физика урона).
- **Код xray-16 не переносится.** Ни одна рекомендация не означает «скопировать класс»:
  модели данных, реестры, хуки, сейвы и сеть проектируются под GWE (ECS, `gwe-registry`
  плана 45, `GWESAVE` плана 44, LuaJIT-слой `gwe-lua-api`).
- Мультиплеерные режимы xray-16 (`game_cl_*`/`game_sv_*`, артефакт-хант, deathmatch,
  capture the artefact) **в объём не входят**: у GWE своя сетевая модель (план 25),
  а кооп-сценарий 23C уже реализован. Упоминаются одной строкой в матрице как «не берём».

### 1.2. Источники и как они читались

| Источник | Путь | Что бралось | Объём чтения |
|---|---|---|---|
| Исходники xray-16 | `C:\Games\stalker\GW\xray-16\src\xrGame\**`, `xrEngine`, `xrAICore`, `xrAddonHost`, `gw_plugins` | перечень классов, заголовки, ключевые `.cpp` (аттачи, HUD, условия, торговля, задания, отношения, зоны), `script_game_object*.cpp` (Lua-экспорт), `addon_*.cpp` (GWP-шина) | полный листинг файлов `xrGame` + точечное чтение |
| Вики мода | `C:\Games\stalker\GW\gw-site\src\content\docs\wiki\**` | `features/attachment_system.md`, `features/conflict_zones.md`, `addons/howto/hud_animations.md`, `addons/slots.md`, `addons/howto/lua_gameplay.md`, перечень `plugins/api/*` и `addons/howto/*` | 113 `.md`, прочитаны ключевые |
| Конфиги и скрипты GW | `C:\Games\stalker\GW\GlobalWar\gamedata\{configs,scripts}\**` | `weapons/AR/w_ak74_n.ltx`, `weapons/AR/w_ak74u_n1.ltx` (через вики), `weapons/addons/mags/ak.ltx`, `weapons/upgrades_properties.ltx`, `weapons/upgrades/w_oc33_up.ltx`, перечень 535 скриптов и 46 `xr_*` схем, `configs/weapons/**` (89 худ-секций с `hands_position`) | выборочно, по доменам |
| GWE (текущее состояние) | `gwe/docs/{gameplay,player,lua_api,saves,net,ui,audio,addons,architecture}.md`, `gwe/plans/{44,45,README,24,25,31}.md`, `gwe/crates/gwe-{items,dialogs,alife,ai,anim,sim,ui,app,configs,classes}` | статусы «есть/частично/нет», имена типов и функций | точечно по каждому домену |

**Как проверялись утверждения.** Каждая строка матрицы с «как в xray-16» опирается на
конкретный файл (или на вики-страницу, которая сама ссылается на файл). Если утверждение
сделано по имени класса/секции без чтения реализации — стоит пометка `[имя]`.

### 1.3. Легенда: статусы, уверенность, пробелы

**Статус в GWE** (колонка «GWE» в матрице):

- `ЕСТЬ` — реализовано и проверено тестами/доками GWE (указан крейт/функция).
- `ЧАСТИЧНО` — есть данные/парсер/подмножество поведения, но нет игровой логики.
- `НЕТ` — нет ни данных, ни логики.
- `НЕ БЕРЁМ` — сознательно вне объёма (MP-режимы xray-16, чисто рендерные фичи).

**Уверенность** (колонка «Увер.»): `В` — высокая (читал код/конфиг), `С` — средняя
(по вики или по имени/списку секций), `Н` — низкая (предположение, помечено явно).

**Пометки происхождения фичи** (важно не путать):

- `[xray]` — возможность движка xray-16 (в т.ч. форка GW).
- `[GW-скрипт]` — фича **скриптов мода** поверх движка (например, достижения
  `gw_achievements_*.script`, выбросы `surge_manager.script`, радио `trx_radio.script`,
  сон `sleep_dep.script`). Для GWE это не «движковая» фича, а контент/скрипт — но её
  **точки опоры** в движке всё равно надо предусмотреть.
- `[GW-конфиг]` — фича целиком в данных (ключи LTX), движок её просто читает.

**Пробелы.** Где не читал реализацию — так и написано («не проверял», «по имени класса»).
Отдельный список — §5.

### 1.4. Что значит «реализация своя»

Для каждого домена рекомендация отвечает на 6 вопросов (в матрице — свёрнуто, в §3 — развёрнуто):

1. **Модель данных**: какие компоненты ECS/структуры и какие поля (пример: `WeaponState`,
   `AttachmentTree`, `ActorCondition`).
2. **Реестры и расширяемость**: что становится `Registry<K,T>`/`ListRegistry<T>`/
   `ProviderSlot<T>`/`ExtensionPoint<T>` плана 45, что — данными LTX/TOML.
3. **Хуки и события**: какие точки перехвата нужны аддонам (`on_weapon_fire`, `on_damage_calc`,
   `on_trade_price`, `on_quest_*`, …).
4. **Сейвы**: что пишется в `GWESAVE` (план 44), какие версии/миграции.
5. **Сеть**: что реплицируется (план 25, интенты/`GameEvent`, `ObjectId`).
6. **Lua/UI**: что выставляется в `gwe-lua-api` и какие виджеты `gwe-ui` нужны.

---

## 2. Сводная матрица по доменам

Краткая таблица: домен → сколько фич выделено → статус GWE (худший по домену) → главный вывод.
Детальные строки (по фичам) — в [46-xray16-gameplay-matrix.md](46-xray16-gameplay-matrix.md).

| № | Домен | Фич | GWE сейчас | Главный вывод / что делать первым |
|---|---|---|---|---|
| 3.1 | Персонаж/актор (здоровье, раны, кровотечение, стамина, радиация/пси/хим, броня/ауты, вес, сон/еда) | 14 | ЧАСТИЧНО (`hp`/`stamina` в HUD, `EquipmentState`, защиты аутфита) | Ввести единый `ActorCondition` (hp, stamina, radiation, psy, bleeding, satiety) + модификаторы от аутфита/артефактов/бустеров; это фундамент для зон, еды, медикаментов, HUD |
| 3.2 | Инвентарь/предметы (стеки, слоты, вес, использование, подбор/выброс, контейнеры) | 10 | ЧАСТИЧНО (`gwe-items::Inventory`, слоты 0–13, подбор по E) | Добавить `ItemInstance` (id/состояние/апгрейды/аддоны), лимит веса с модификаторами, использование (еда/медицина/детектор), выброс; инвентарь NPC |
| 3.3 | Оружие (классы, режимы огня, магазин/патрон/калибр, перезарядка, отдача/разброс, прицел, ближний бой, гранаты, износ/клины) | 16 | ЧАСТИЧНО (`ShotManager` в `gwe-sim`, `WeaponStats` из конфигов, не подключено к вводу/рендеру/звуку) | Связать `ShotManager` с вводом, звуком, трассерами, HUD и `WeaponState` (магазин/режим/прицел), ввести `WeaponDef`/`AmmoDef` как реестры |
| 3.4 | **Аттачи** (дерево слотов, типы креплений, вложенные слоты, белые списки, конфликтные зоны, магазины, прицелы/ЛЦУ, дефолтные аддоны, вес/цена) | 26 | НЕТ (только `weapon`-статы и плоские апгрейды) | Отдельная подсистема `AttachmentTree` в `gwe-items` + `gwe-weapons`/`gwe-sim`: слоты-сокеты на костях, реестр типов креплений, совместимость, конфликтные зоны; §3.4 |
| 3.5 | **HUD/руки игрока** (hud-секции, `hands_position`, aim/gl/alt/correct оффсеты, `_16x9`, якоря `ancor_N`, два `player_hud`, Hud Tuner) | 15 | НЕТ (вид от первого лица без вьюмодели; HUD — только 2D-виджеты `gwe-ui::hud`) | Один HUD-риг (`HudRig`) с профилями per-hand/per-slot/per-item, дельта-трансформы поверх анимации, IK; без дублирования худа; §3.5 |
| 3.6 | Детекторы/артефакты/аномалии/зоны | 10 | НЕТ (только `ZoneDef` в `gwe-configs` и листва/вода как поля) | `ZoneVolume` (EState: idle/awake/blowout/accumulate) + `Artefact` + `Detector` + поля влияния на `ActorCondition` |
| 3.7 | Физобъекты, гранаты, взаимодействие (болт, ящики, тайники, предметы в руках) | 8 | ЧАСТИЧНО (статические объекты `level.spawn`, `WorldItem`, подбор) | Граната как снаряд + взрыв (радиус/урон/импульс), `InventoryBox`/тайник, «взять/положить» |
| 3.8 | Торговля (ассортимент, цены, скидки, репутация, лимиты, ремонт) | 9 | ЕСТЬ частично (`TradeDb`/`TradeMarket`, 70 торговцев, 6596 позиций, `gwe.trade.*`) | Добавить репутацию/отношение в цену, лимиты по весу/деньгам торговца, ремонт/апгрейд у техника, `on_trade_price` хук |
| 3.9 | Диалоги и инфопорции (ветвления, условия, действия, фразы, приоритеты) | 8 | ЕСТЬ частично (`gwe-dialogs`: 87 XML/841 диалог/4445 фраз, `DialogSession`) | Связать `DialogSession` с миром (инфопорции как persistent-состояние, действия — с реальными эффектами), регистры предикатов/действий |
| 3.10 | Задания/квесты/стори-логика/триггеры | 12 | НЕТ (в GW — `gw_tasks.script` 208 КБ; в GWE системы квестов нет) | `QuestRegistry` + `Objective` + условия/награды + привязка к карте/PDA; см. план 45 §4.4 |
| 3.11 | PDA: карта, контакты, рейтинг, энциклопедия, статистика, достижения | 12 | НЕТ | Карта (`MapSpot`), контакты, энциклопедия, статистика; достижения — как аддон/скрипт на хуках |
| 3.12 | Фракции, отношения, войны | 8 | ЧАСТИЧНО (48 фракций из `squad_descr.ltx` как данные; самих отношений/матрицы нет) | `RelationRegistry` (личные/фракционные/ранг/репутация), `CommunityRegistry`, влияние на AI-враждебность и торговлю |
| 3.13 | ALife: онлайн/оффлайн, сквады, смарты, лагеря, спавн, стори-ид, рестрикторы | 14 | ЧАСТИЧНО (вариант A: `AlifeWorld`, `SmartTerrain`, `Squad`, jobs; онлайн-пузырь 120 м) | Добавить стори-ид, jobs-провайдеры, онлайн/оффлайн-переходы с сохранением инвентаря отрядов, рестрикторы как объёмы |
| 3.14 | AI-схемы и поведение (схемы, селекторы, планировщики, smart covers, монстры, восприятие/память) | 17 | ЧАСТИЧНО (`gwe-ai::scheme` 8 семейств, GOAP `gwe-goap`, `combat.rs`, восприятие «срезом») | Расширить семейства схем (animpoint, remark, wounded, danger, help_wounded, gather_items, box, gulag), добавить память/опасности, smart covers, поведение монстров |
| 3.15 | Анимации, стейт-машины, переходы | 12 | ЧАСТИЧНО (`gwe-anim` 11 состояний, OMF, IK 2-bone; нет HUD-анимаций и переходов «скрипт→анимация») | Разделить риг тела и HUD-риг, добавить слои/аддитив, события анимаций, `AnimationScript` |
| 3.16 | Звук, радио, озвучка как геймплей | 9 | ЧАСТИЧНО (`gwe-sound`/`audio_app`: банк OGG, 32 голоса, шаги/выстрелы/эмбиент) | Звуковые события (шум шагов/выстрела → восприятие NPC), реплики/диалоговая озвучка, радио как UI-канал |
| 3.17 | Транспорт | 6 | НЕТ | Низкий приоритет; заложить `Vehicle` как физический объект с сиденьем и `InputSink` |
| 3.18 | Сейвы/загрузка/скриптовые события и колбэки | 12 | ЧАСТИЧНО (44A–44D: `GWESAVE` + `gwe-save`, `gwe.save.*`, слоты/автосейв; Lua-хуки движком ещё не зовутся) | Довести 44E, ввести типизированные хуки/события (аналог `RegisterScriptCallback`), `data_bus`-подобное хранилище |

**Итог по объёму.** Из 18 доменов: 0 «полностью готовы», 3 «есть частично и близко к цели»
(торговля, диалоги, ALife), 9 «частично», 5 «нет» (аттачи, HUD-риг, квесты, PDA, зоны/артефакты,
транспорт). Приоритет P0 (без этого нет играбельного шутера): оружие → аттачи → HUD-риг →
условия актора/урон → инвентарь-инстансы → сохранение всего этого.

---

## 3. Анализ по доменам

Формат каждого домена: **как в xray-16** (файлы/символы/ключи) → **GWE сейчас** → **рекомендация**
(модель данных → реестры → хуки → сейвы/сеть/Lua/UI) → **сложность/приоритет/риски**.
Шкала сложности: `S` ≤ 1 волны, `M` 1–2 волны, `L` 2–4 волны, `XL` > 4 волн. Приоритеты:
`P0` — без этого нет играбельного шутера, `P1` — нужно для полноты жанра, `P2` — по возможности.

### 3.1. Персонаж / актор

**Как в xray-16** `[xray]`

| Механизм | Где | Суть |
|---|---|---|
| Состояние сущности | `EntityCondition.h/.cpp` (`CEntityCondition`, `CEntityConditionSimple`, `CHitImmunity`) | `ChangeHealth/ChangeRadiation/ChangePsyHealth/ChangePower/ChangeSatiety/ChangeAlcohol/ChangeBleeding/ChangeEntityMorale`, `ConditionHit(SHit*)`, `HitOutfitEffect(hit_power, hit_type, element, ap, add_wound)`, `AddWound/ClearWounds/UpdateWounds`, `m_fLastChanceHealth`, `IsLimping`, `m_WoundVector` |
| Бустеры | `EntityCondition.h` (`EBoostParams`, `m_fBoost*`) | `boost_health_restore`, `boost_radiation_restore`, `boost_psy_restore`, `boost_power_restore`, `boost_max_weight`, `boost_fire_wound_immunity`, `boost_wound_immunity` — временные модификаторы от еды/медикаментов/артефактов |
| Состояние актора | `ActorCondition.h/.cpp` (`CActorCondition`) | `UpdateCondition/UpdateSatiety/UpdateRadiation/UpdateBoosters/UpdateTutorialThresholds`, `m_condition_flags` (`eCriticalBleedingSpeed` и др.), `GetZoneMaxPower(ALife::EInfluenceType)` |
| Раны | `Wound.h/.cpp` (`CWound`), `ActorCondition_script.cpp` | рана на кость/элемент (`SetBoneNum`, `GetParticleBoneNum`, `BloodSize`, `Incarnation`, `AddHit`, `TotalSize`) — визуал крови + скорость кровотечения |
| Иммунитеты/броня | `hit_immunity.h/.cpp`, `BoneProtections.h/.cpp`, `CustomOutfit.h`, `ActorHelmet.h` | `hit_fraction`, `hit_fraction_actor`, `burn/radiation/chemical/psy/tele/wound/fire_wound` защиты; `m_artefact_count` (слоты артефактов), `m_fPowerRestoreSpeed`; `CHelmet`, `CBackpack` (`ActorBackpack.cpp`) |
| Классы аутфитов | `ExoOutfit.cpp`, `StalkerOutfit.cpp`, `ScientificOutfit.cpp`, `MilitaryOutfit.cpp` | спец-поведение костюмов (экзоскелет — бег, ПНВ, др.) |
| Эффекторы | `ActorEffector.h/.cpp` (`CEffectorPP`), `SleepEffector`, `EffectorBobbing`, `EffectorFall`, `EffectorShot`, `EffectorZoomInertion`, `PostprocessAnimator` | постпроцесс-эффекты (радиация, пси, сон, попадание, прицел) — визуальная обратная связь состояния |
| Еда/медикаменты | `eatable_item.h/.cpp` (`CEatableItemObject`, `SetRemainingUses`/`GetRemainingUses`), `medkit.cpp`, `FoodItem.cpp`, `antirad.cpp` | порционное использование, лечение, антирад |
| Сон/утопление/прочее | `SleepEffector.cpp`, `Actor_Sleep.cpp` (пустой в xray-16), `sleep_dep.script`, `ui_sleep_dialog.script` | `[GW-скрипт]` сон и зависимость от усталости; в движке — только эффектор |
| Lua-экспорт | `ActorCondition_script.cpp` | `get_health`, `change_health`, `change_bleeding`, `bleeding_speed`, `apply_booster`, `booster_for_each`, `wound_for_each`, `boost_max_weight`, `get_power`, `get_radiation`, `get_psy_health`, `get_satiety`, `get_entity_morale` |

**GWE сейчас.** `gwe-sim/src/combat.rs` — `Agent::hp` (максимум 100) как единственный
источник правды, лечение (`ACT_HEAL`, `heal_threshold`), `damage`-событие в Lua
(`docs/gameplay.md` §5). `gwe-ui::hud::HudModel` показывает `hp`/`stamina`/`damage_flash`,
но стамина — статичное поле без расхода. `gwe-items::equipment.rs` читает защиты аутфита
(`Protection { burn, … }`, `hit_fraction_actor`) и слоты 0–13 (`slot_from_config`/`slot_name`),
но нигде их не применяет. Нет: радиации, пси, кровотечения, сытости, ран, бустеров,
эффекторов, еды как действия, броневой математики урона.

**Рекомендация для GWE**

1. **Модель данных.** Отдельный крейт или модуль `gwe-actor` (или в `gwe-items`, если не хотим
   новый крейт — но лучше отдельно, т.к. это игровая логика актора):
   ```rust
   pub struct ActorCondition {
       pub hp: f32, pub hp_max: f32,
       pub stamina: f32, pub stamina_max: f32,
       pub radiation: f32, pub psy: f32, pub bleeding: f32, pub satiety: f32,
       pub alcohol: f32, pub morale: f32,
       pub last_chance_hp: f32,
   }
   pub struct Wound { pub bone: u16, pub kind: WoundKind, pub size: f32, pub blood: f32 }
   pub struct Booster { pub stat: StatId, pub rate: f32, pub until_tick: u64, pub source: ItemId }
   ```
   Статы — через `StatId` (открытый enum/интерн через реестр, не закрытый `match` — правило
   dogfooding плана 45 §4.1): новый стат может добавить аддон.
2. **Модификаторы.** `StatModifierRegistry` (`StatId` + `Add(f32)`/`Mul(f32)`/`Clamp(lo,hi)`),
   агрегация из экипировки (аутфит/шлем/артефакты — `EquipmentState` уже есть), бустеров,
   зон и аддонов. Порядок: `base → add → mul → clamp` (зафиксировать и задокументировать).
   Формулы — `StatFormulaRegistry` (план 45 §4.3), чтобы аддон мог заменить расчёт.
3. **Урон.** Единая функция `apply_hit(hit: HitDesc) -> HitOutcome` в `gwe-sim` (или `gwe-actor`),
   куда `combat.rs` и `ShotManager` уже сходятся (`combat_on_damaged`/`combat_kill`).
   Внутри: иммунитеты → броня по кости → тип урона (пуля/ожог/радиация/пси/электро/хим/удар) →
   рана → кровотечение → бустеры. Хук `on_damage_calc` (до применения, аддон может изменить
   или отменить) — это одна из ключевых точек API (в плане 45 §4.1 она уже названа).
4. **Тик условий.** В `WorldSim::tick` — фаза `sim/condition` (или внутри `sim/sensors`):
   радиация от зон, регенерация/убыль стамины по движению, кровотечение, сытость, бустеры.
   Детерминированно, по фиксированному `dt`, без аллокаций.
5. **Хуки/события.** `on_condition_changed(stat, old, new)`, `on_wound_added`, `on_bleeding`,
   `on_actor_death`, `on_boost_apply/expire`; типизированные события `EventBus` (план 45 §5).
   Lua: `gwe.actor.condition()`, `gwe.actor.change("radiation", -10)`, `gwe.actor.boost(...)`.
6. **Сейвы.** `ActorCondition` + `Vec<Wound>` + активные бустеры → секция `Actor` `GWESAVE`
   (44A её уже пишет; добавить поля аддитивно с версией секции).
7. **Сеть.** Владелец-предсказание: клиент считает локально, сервер авторизует урон/смерть;
   события `Damage`/`Death` уже в `gwe-net` интентах; новые `UseItem`, `Boost`.
8. **HUD.** Расширить `HudModel` полями `radiation/psy/bleeding/satiety` + индикаторы
   (в `gwe-ui::hud`), опционально — только если включены в профиле/аддоне.
9. **Еда/медикаменты.** В `gwe-items` — `UseEffect` в `ItemDef` (список эффектов: `+hp`,
   `+satiety`, `+radiation`, `booster`, `uses`), `Inventory::use(section)` с проверкой
   `remaining_uses`; связка с `ActorCondition`.

**Сложность/приоритет.** M / **P0** (ядро шутера: урон, смерть, лечение, стамина).
**Риски.** Разъехавшаяся математика с `combat.rs` (два пути урона) — лечить единой точкой
`apply_hit`; формулы из конфигов GW местами неочевидны (например `hit_fraction_actor`
в `CustomOutfit.h`, защиты по костям `BoneProtections`), нужны тесты-«эталоны» на конкретных
значениях из `configs/misc/outfit/*.ltx`.

### 3.2. Инвентарь и предметы

**Как в xray-16** `[xray]`

| Механизм | Где | Суть |
|---|---|---|
| Предмет и владелец | `inventory_item.h/.cpp` (`CInventoryItem`, `CInventoryItemObject`), `InventoryOwner.h/.cpp` (`CInventoryOwner`) | предмет знает владельца, слот, состояние (`m_condition`), вес, цену |
| Слоты и рюкзак | `Inventory.h/.cpp` (`CInventory`, `CInventorySlot`, `TISlotArr`) | `Slot()`, `Belt()`, `Ruck()`, `CanPutInSlot()`, `Activate()`, `ActiveItem()`, `FirstSlot()/LastSlot()`, `BlockSlot()`, `SlotIsPersistent()`, `dwfGetSameItemCount(section)` |
| Константы слотов | `Actor_Weapon.cpp` (`KNIFE_SLOT`, `INV_SLOT_2/3`, `GRENADE_SLOT`), `CustomDetector.cpp` (`BOLT_SLOT`), `ui/UIActorMenuInventory.cpp` | числовые слоты `slot = N` из LTX; состав 0–13 |
| Быстрое переключение | `inventory_quickswitch.cpp` | цикл по слотам/приоритетам (`GetPriorityGroup`, `ActivateNextItemInActiveSlot`) |
| Контейнеры | `InventoryBox.h/.cpp` (`CInventoryBox`), `MPPlayersBag` | ящик-тайник на уровне, обыск |
| Предметы-физика | `physic_item.h/.cpp` (`CPhysicItem`), `PhysicsShellHolder` | предмет можно бросить/подобрать как физ. тело |
| Прикрепляемое | `attachable_item.h/.cpp` (`CAttachableItem`), `attachment_owner.cpp` | предмет на кости NPC/актора (фонарь, ПНВ, артефакт на поясе) |
| Апгрейды предметов | `inventory_upgrade*.cpp` (`Root`, `Group`, `Property`, `Manager`, `Base`), `inventory_item_upgrade.cpp` | дерево апгрейдов, группы, свойства (`prop_*`), пререквизиты (`prereq_functor`), установка/снятие |
| Порционные/расходники | `eatable_item.h/.cpp`, `medkit.cpp`, `antirad.cpp`, `FoodItem.cpp` | `remaining_uses`, эффект при использовании |
| Износ | `DamagableItem.h/.cpp`, `inventory_item.h` (`m_condition`) | состояние предмета влияет на параметры (`fire_dispersion_condition_factor`, `condition_shot_dec`) |
| Lua | `script_game_object_inventory_owner.cpp`, `script_game_object_script*.cpp` | `give_item`, `take_item`, `get_inventory`, `item_count`, `has_item`, `add_upgrade`, `install_upgrade`, `can_install_upgrade`, `iterate_installed_upgrades`, `ammo_get_count/ammo_set_count/ammo_box_size`, `set_remaining_uses` |

**GWE сейчас.** `gwe-items::Inventory` — **стеки** `InvEntry { section, count }` + кошелёк
(`add/remove/count/total_weight/money`), `ItemRegistry` (`ItemDef { section, name_id, weight,
cost, visual, kind, class, weapon, outfit }`, `ItemKind::{Item,Weapon,Ammo,Outfit,Other}`),
`items_from_spawn` → `WorldItem`, подбор по `E` в радиусе 2 м / 60° (`crates/gwe-app/src/items_app.rs`),
HUD-инвентарь (`gwe-ui::hud::build_inventory`). `EquipmentState` — слоты 0–13 + апгрейды
(список секций на предмет). Lua: `gwe.items.*`, `gwe.inventory.*`, `gwe.actor.equip*`,
`gwe.actor.apply_upgrade*`. Нет: инстансов предметов (состояние, апгрейды, аддоны, id),
лимита веса с модификаторами, использования расходников, выброса, инвентарей NPC/контейнеров,
апгрейд-дерева в рантайме (только каталог данных), износа.

**Рекомендация для GWE**

1. **`ItemInstance`** (или `ItemId` + `ItemInstanceTable` в ECS): `id: ItemId`, `section`,
   `count`, `condition: f32`, `upgrades: Vec<SectionId>`, `attachments: AttachmentTree`,
   `ammo_elapsed/ammo_type` (для оружия), `remaining_uses`, `custom_data: StorageHandle`
   (для аддонов — §45 `user_data`/`Storage`). `Inventory` становится списком `ItemId`,
   а не секций; `Inventory` + `ItemInstanceTable` — источник правды для HUD/торговли/сейвов.
2. **Вес.** `max_weight` актора = база + модификаторы (аутфит `additional_inventory_weight`,
   бустеры, `prop_tonnage`); `Inventory::total_weight(registry, instances)`.
   Превышение — штраф к скорости (поле в `ActorCondition`/`ActorMove`), как в S.T.A.L.K.E.R.
3. **Использование.** `UseAction` из `ItemDef` (`effects: Vec<UseEffect>`); `Inventory::use`
   вызывает `apply_hit`/бустеры/лечение; для оружия — «взять в руки» (активный слот).
4. **Слоты/экипировка.** `EquipmentState` уже есть; добавить правила совместимости
   (`EquipmentRegistry`, план 45 §4.3), запреты (двуручное оружие + детектор и т.п.),
   `slot_persistent` (нож/болт всегда в слоте).
5. **Контейнеры.** `InventoryBox` как сущность уровня (из `level.spawn`, класс
   `CSE_ALifeInventoryBox` — в `gwe-classes` уже есть) + тайники-рюкзаки.
6. **Выброс/подбор.** Двунаправленный `WorldItem`: подбор → `ItemInstance` в инвентарь;
   выброс → физическое тело (Rapier dynamic body) + `WorldItem`.
7. **Реестры.** `ItemRegistry` (есть) → `Registry<SectionId, ItemDef>` плана 45; `AmmoDef`,
   `WeaponDef`, `OutfitDef`, `UpgradeRegistry`; слоты — `TableRegistry<SlotId, SlotDef>`.
8. **Сейвы.** `Inventory` + `ItemInstanceTable` — в секции `Inventory`/`Items` (44A уже пишет
   `Inventory`/`Items`); для аддонов — `custom_data` (секции `addon.<id>.*` плана 45 §8).
9. **Сеть.** `ObjectId` для инстансов, интенты `PickupItem`/`DropItem`/`UseItem`/`EquipItem`,
   репликация инвентаря владельцу; сервер — авторитет по количеству.

**Сложность/приоритет.** M / **P0** (инстансы и вес — до аттачей: `AttachmentTree` живёт в
инстансе оружия). **Риски.** Ломка существующих `Inventory`-API (`gwe.inventory.*`,
`gwe.items.*`) — нужно оставить совместимый слой (секции → `ItemInstance` по требованию),
иначе упадут Lua-тесты и HUD-инвентарь; сохранения 44A станут несовместимы — поднять версию
секции и написать миграцию (44E).

### 3.3. Система оружия

**Как в xray-16** `[xray]`

| Механизм | Где | Ключи/символы |
|---|---|---|
| Иерархия классов | `Weapon.h/.cpp` (`CWeapon`), `WeaponMagazined.h/.cpp` (`CWeaponMagazined`, `CWeaponMagazinedWGrenade`), `WeaponPistol`, `WeaponCustomPistol`, `WeaponShotgun`, `WeaponAutomaticShotgun`, `WeaponKnife`, `WeaponRG6`, `WeaponRPG7`, `WeaponBinoculars`, `WeaponSVD`, `WeaponVintorez`, `WeaponVal`, `WeaponGroza`, `WeaponAK74`, `WeaponLR300`, `WeaponHPSA`, `WeaponFORT`, `WeaponPM`, `WeaponUSP45`, `WeaponWalther`, `WeaponRevolver`, `WeaponSSRS`, `weaponBM16`, `WeaponFN2000`, `WeaponSVU`, `WeaponStatMgun`, `GrenadeLauncher` | в конфигах `class = WP_AK74` и т.п.; класс задаёт анимации/особенности |
| Режимы огня | `WeaponMagazined.h` (`m_iQueueSize`, `SingleShotMode()`, `GetQueueSize()`), `Weapon.cpp` (`m_bTriStateReload`, `m_sub_state`, `EWeaponSubStates`) | `fire_modes = 1, -1` (число = очередь, `-1` = авто), `rpm`, `rpm_empty_click` |
| Патрон/магазин | `WeaponMagazined.cpp`, `WeaponAmmo.h/.cpp` (`CWeaponAmmo`), `ShootingObject.cpp` | `ammo_class` (список секций), `ammo_mag_size`, `ammo_elapsed`, `startup_ammo`, `m_bAutoSpawnAmmo` |
| Стрельба | `WeaponFire.cpp` (`FireStart/FireEnd/OnShot`), `ShootingObject.h/.cpp`, `Level_Bullet_Manager.cpp` + `Level_bullet_manager_firetrace.cpp`, `fire_disp_controller.cpp`, `first_bullet_controller.cpp` | `bullet_speed`, `fire_distance`, `hit_power`, `hit_impulse`, `hit_type`, `use_aim_bullet`, `time_to_aim` |
| Разброс/отдача | `WeaponDispersion.cpp` (`CWeaponDispersion`), `Weapon.h` (`m_fCurrentDispersion`, `PDM_disp_*`), `CameraRecoil.h`, `EffectorShotX.cpp` | `fire_dispersion_base`, `fire_dispersion_condition_factor`, `cam_dispersion*`, `cam_max_angle*`, `cam_step_angle_horz`, `zoom_cam_*`, `PDM_disp_accel_factor/base/crouch/vel_factor`, `crosshair_inertion`, `control_inertion_factor` |
| Прицеливание | `Weapon.cpp` (`IsZoomed`, `IsSecondZoomed`, `EWeaponLatestZoom {eMainZoom, eSecondZoom, eGLZoom}`), `Scope.h/.cpp`, `weapons_textures_addons_position.cpp` | `zoom_enabled`, `scope_zoom_factor`, `scope_dynamic_zoom`, `scope_zoom_steps`, `scope_texture`, `3d_fov`, `3d_zoom_factor`, `scope_reticle_sfp`, `scope_nightvision`, `scope_alive_detector`, `scope_inertion_factor`, `min_zoom_k`, `zoom_rotate_time`, `zoom_dof`, `reload_dof`, `scope_x/scope_y`, `zoom_hide_crosshair` |
| Подствольник | `WeaponMagazinedWGrenade.h/.cpp`, `GrenadeLauncher.h/.cpp`, `Grenade.h/.cpp` | `grenade_class`, `grenade_launcher_name`, `launch_speed`, `fire_point2`, режим подствольника (`WeaponInGrenadeMode`) |
| Гранаты/снаряды | `Grenade.cpp` (`CGrenade`), `RGD5.h`, `F1.h`, `Explosive.h/.cpp`, `DelayedActionFuse.cpp`, `ExplosiveRocket`, `Missile`, `RocketLauncher` | `hit_power`, `fuse`, радиус/импульс взрыва |
| Ближний бой | `WeaponKnife.h/.cpp` | `fire_distance`, `hit_power`, `hit_impulse`, анимации удара |
| Износ/клины | `Weapon.cpp` (`CheckForMisfire`, `bMisfire`, `bClearJamOnly`), `WeaponMagazined.cpp` (`anm_reload_misfire`), `DamagableItem` | `misfire_probability`, `misfire_start_condition`, `misfire_start_prob`, `misfire_end_condition`, `misfire_end_prob`, `condition_shot_dec`, `condition_queue_shot_dec`, `condition_shot_dec` |
| Апгрейды | `inventory_upgrade*.cpp`, `WeaponUpgrade.cpp` | `upgrades`, `installed_upgrades`, `upgrade_scheme`, `upgrades_properties.ltx` (`prop_rpm`, `prop_recoil`, `prop_3xfire`, `prop_autofire`, `prop_ammo_size`, `prop_scope_attach`, `prop_grenade_launcher`, `prop_silencer`, `prop_reliability`, `prop_dispersion`, `prop_bullet_speed`, `prop_calibre`, …) |
| Луа | `script_game_object_script3.cpp`, `WeaponScript.cpp` | `weapon_get_ammo_section`, `weapon_addon_attach`, `weapon_addon_detach`, `weapon_set_scope`, `weapon_get_scope`, `weapon_in_grenade_mode`, `add_upgrade`, `install_upgrade`, `can_install_upgrade`, `has_upgrade`, `iterate_installed_upgrades`, `play_hud_motion`, `switch_state`, `get_state` |

**GWE сейчас.** `crates/gwe-sim/src/shots/` — `ShotManager`: слоты стрелков (`SHOT_MAX_SHOOTERS = 64`),
`ShotWeaponConfig { mag 30, reserve 90, damage 20, range 60, interval 0.1 s, reload 2 s,
spread 0.6°, recoil +0.35°/выстрел до 2.5°, сброс отдачи 45 тиков }`, `ShotCommand::{fire,
fire_at, reload}`, `resolve_fire` с отказами (`UnknownShooter`, `Reloading`, `Cooldown`,
`BadDirection`, `DryFire`, `NothingToReload`), хитскан `cast_ray_excluding`, урон через боевой
путь, `BulletRecord`/`ShotEvent`, `ShotStats`, секция снапшота 8 `Shots`, per-shooter SplitMix64
(`docs/gameplay.md` §13). НЕ подключено: ввод → `queue_fire`, трассеры/вспышки (`gwe-render/src/
bullet_fx.rs` есть, но не питается записями пуль), звук, сеть, Lua. Из конфигов читается только
`WeaponStats { hit_power, rpm, fire_modes, ammo_class, mag_size }` (`gwe-items/src/registry.rs`).
Нет: `WeaponState` на акторе/агента (магазин/режим/патрон/прицел), прицеливания, второго зума,
подствольника, гранат, ближнего боя, клинов/износа, апгрейд-дерева в рантайме (есть каталог
`UpgradeCatalog`), режимов одиночный/очередь/авто из `fire_modes` (в `ShotManager` интервал
один и `ShotWeaponConfig` — константы).

**Рекомендация для GWE**

1. **Данные.** `WeaponDef` (расширить `WeaponStats` до реестра `Registry<SectionId, WeaponDef>`):
   `class`, `slot`, `animation_slot`, `single_handed`, `fire_modes: Vec<FireMode>` (число →
   очередь, `-1` → авто), `rpm`, `ammo_class`, `mag_size`, `startup_ammo`, `bullet_speed`,
   `fire_distance`, `hit_power`, `hit_type`, `hit_impulse`, `dispersion` (`base`, `condition_factor`),
   `recoil` (`cam_dispersion`, `inc`, `frac`, `max_angle`, zoom-варианты, `PDM_*`),
   `zoom` (`enabled`, `factor`, `dynamic`, `steps`, `3d_fov`, `reticle`, `nightvision`,
   `inertion_factor`), `misfire` (4 ключа + `condition_shot_dec`), `upgrades: Vec<SectionId>`,
   `upgrade_scheme`, `hud: SectionId`, `visual`, `position/orientation`, `fire_point/fire_bone`,
   `shell_point/shell_bone`, `sounds` (draw/holster/shoot/reload/empty/misfire), `particles`,
   `attachment` (§3.4). `AmmoDef`: `k_hit`, `k_ap`, `k_impulse`, `bullet_speed`, `ammo_class`.
   Всё это уже присутствует в LTX GW — значит, парсинг расширяется без новых форматов.
2. **`WeaponState` (компонент на инстансе оружия).** `mode_idx`, `ammo_elapsed`, `ammo_section`,
   `next_fire_tick`, `reload_end_tick`, `recoil_deg`, `dispersion_deg`,
   `zoom: ZoomState { None | Main | Second | Gl }`, `zoom_factor`, `misfire: bool`, `condition: f32`,
   `attachments: AttachmentTree` (§3.4), `last_shot_tick`. `ShotManager` переводится с
   констант `ShotWeaponConfig` на `WeaponDef` + `WeaponState` (сид/детерминизм сохраняются).
3. **Ввод и режимы.** `fire` (нажатие/удержание) → `FireMode::Single/Queue(n)/Auto`;
   переключение режима (клавиша/колесо как в GW); `reload` (трёхстадийная перезарядка
   `ReloadBegin/InProcess/End` — по `anm_*` событиям, см. §3.5); прицеливание (правая кнопка) →
   `ZoomState` + `zoom_factor` + смена FOV/чувствительности; второй зум колесом, если
   у прицела есть `wpn_scope_2`; подствольник — отдельный режим (`Gl`).
4. **Разброс/отдача.** Формула: `dispersion = base * (1 + (1-condition)*condition_factor) +
   recoil_accum`, `recoil` растёт на `cam_dispersion_inc` за выстрел, ограничен `cam_max_angle`,
   спадает `cam_relax_speed`; множители от стойки/движения (`PDM_disp_crouch`, `vel_factor`),
   от прицеливания (`zoom_cam_*`), от `use_aim_bullet` (первый патрон). Всё — в
   `gwe-sim`/`gwe-weapons` детерминированно (per-shooter RNG уже есть).
5. **Урон.** `apply_hit` (§3.1) с `hit_type`, `hit_power` из патрона/оружия, `k_ap` против
   брони, дистанционная деградация (`bullet_speed`, `fire_distance`, `k_air_resistance`).
   Хитскан уже есть; для гранат/РПГ — снаряд (3.7).
6. **Клины/износ.** `condition` уменьшается на `condition_shot_dec` за выстрел; при
   `condition < misfire_start_condition` — шанс `misfire_start_prob`; клин блокирует огонь до
   перезарядки (анимация `anm_reload_misfire`), `reliability`-апгрейд снижает шанс.
7. **Апгрейды.** `UpgradeCatalog` уже парсит узлы/группы/дельты. Нужно: применение дельт к
   `WeaponState`/`WeaponDef` (runtime-кэш «эффективные статы» = base + deltas апгрейдов),
   проверка пререквизитов (группы/узлы), установка у техника (торговля), снятие/замена.
   Свойства из `upgrades_properties.ltx` (`prop_rpm`, `prop_3xfire`, `prop_autofire`,
   `prop_ammo_size`, `prop_scope_attach`, `prop_grenade_launcher`, `prop_silencer`,
   `prop_reliability`, `prop_dispersion`, `prop_bullet_speed`, `prop_calibre`, …) → открытый
   `UpgradeEffectRegistry` (тип эффекта → функция применения), а не закрытый enum.
8. **Звук/эффекты.** `ShotEvent::{ShotFired, BulletImpact, ReloadStarted, Reloaded, DryFire}`
   уже есть — маппить в `gwe-sound` (выстрел с вариантами `snd_shoot/1/2` из конфига,
   глушитель → `snd_silncer_shot*`, пустой → `snd_empty`, перезарядка → `snd_reload[_empty]`,
   клин → `snd_reload_misfire`) и в `gwe-render::bullet_fx` (трассер/вспышка/попадание по
   `origin/end/kind/seed`). Частицы: `flame_particles`, `smoke_particles`, `shell_particles`.
9. **Lua.** `gwe.weapons.*` (или `gwe.actor.weapon()`): `fire`, `reload`, `set_mode`,
   `get_state`, `set_ammo`, `apply_upgrade`, `attach/detach` (§3.4), события
   `weapon_fired`, `weapon_reloaded`, `weapon_dry_fire`, `weapon_misfire`.
10. **Сейвы/сеть.** `WeaponState` + `AttachmentTree` + RNG — в `Shots`/`Inventory` секциях;
    интенты `Fire`/`Reload`/`SwitchMode`/`Aim`; сервер авторизует выстрел (патрон, КД),
    клиент предсказывает вспышку/звук.

**Сложность/приоритет.** L / **P0**. **Риски.** `ShotManager` уже покрыт тестами на
детерминизм — менять осторожно, оставляя `ShotWeaponConfig` как «дефолт для тестов»;
конфиги GW содержат много нестандартных ключей (EFT-стиль `anm_shots_aim_scope`,
`shot_aim_hud_factor`, `mag_type`, `grip_type`) — часть относится к HUD/аттачам (§3.4–3.5),
их надо разложить по правильным подсистемам, а не тащить в `WeaponDef` всё подряд;
рассинхрон клиент/сервер по магазину — лечить серверным авторитетом и реконсиляцией.

### 3.4. Система аттачей (детально)

Это самая объёмная и самая «проприетарная» часть форка: в xray-16/GlobalWar поверх классической
схемы (прицел/глушитель/подствольник флагами) построена **древовидная система слотов**.

#### 3.4.1. Как устроено в xray-16 / GlobalWar `[xray]` `[GW-конфиг]`

**Включение.** `use_attachment_system = true` в секции оружия (`Weapon.cpp:675`
`bUseAttachmentSystem = pSettings->read_if_exists<bool>(section, "use_attachment_system", false)`).
Без флага — старая схема: `addon_flags` + `scope_status/silencer_status/grenade_launcher_status`,
`scopes`, `silencer_name`, `grenade_launcher_name`, `scope_x/scope_y`, `silencer_x/silencer_y`,
`grenade_launcher_x/y` (позиции на инвентарной иконке). Даже при включённой системе
`WP_SILEN` (`CSilencer`) и `WP_GLAUN` (`CGrenadeLauncher`) идут по старой схеме; через новую
идут только `WP_SCOPE` (`CScope`) — наследники секции `[addon]` из `weapon_addons.ltx`
(включая глушители новой системы с `addon_type = silencer`) — `gw-site/.../features/attachment_system.md:60-68`.

**Структуры данных (клиент, `CWeapon`).**

| Сущность | Где | Поля |
|---|---|---|
| `addon_slot` | `Weapon.h:37-52` | `slot_name`, `parent_addon_section`, `transform` (HUD), `transform_world`, `transform_2`, `parent`, `slot_type` (u16), `allowed_addons: vector<shared_str>`, `bone_name`, `bone_2_name`, `busy_by` |
| `addon_item` | `Weapon.h:56-100` | `addon_item_name`, `addon_type`, `slot`, `addon_item_transform`, `addon_aim_z_rot`, `addon_item_pos(_world)`, `addon_item_model/_2`, `addon_slots: map<name, addon_slot>`, `ort` (левая/правая), `provided_slot_type`, `was_inited_in_default_slots`, `parent_id`, `id` |
| `AddAddonData` | `Weapon.h:103-116` | `item_section_id`, `slot_name`, `addon_type`, `ort`, `addon_id`, `parent_id`, `provided_slot_type`, `has_scope_texture`, `scope_dynamic_zoom`, `has_ort` |
| Хранилища оружия | `Weapon.h:150-152` | `m_addon_items: map<u32, addon_item*>`, `m_addon_slots: map<shared_str, addon_slot*>`, `m_addon_section_offsets: map<shared_str, Fvector3>` |
| Тип крепления | `Weapon.h:493-501` | `enum EWeaponAddonSlotType { ePicatinny = 0, eWeaver, eDovetail, eG3, eNone = u16(-1) }` |

**Корневые слоты.** `CWeapon::GetAddonSlotLines` (`Weapon.cpp:2937-2962`): нумерованные
`addon_slot_1_offset` … подряд до первого пропуска → ключи `slot_1..slot_N`; плюс **фиксированный
в коде** список именованных: `bh, mag, dtk, grip, sight, tac_grip, cover, cev_up, cev_down` →
`slot_<name>`. Формат строки (`LoadAddonSlosts`, `Weapon.cpp:2964-3095`):
`slot_type, x, y, z, rotH, rotP, rotB [, bone [, bone2]]`; повороты в **радианах**; `sscanf`
`"%hu,%f,%f,%f,%f,%f,%f,%255s"`; <7 полей → слот не создаётся (так отменяют унаследованное
`= none`); `_world` — отдельная трансформа для world-модели (6 чисел); `_2` — трансформа
второй копии для второй кости (нужно магазину для анимаций с двумя магазинами); кости
пишутся без пробелов (`magazine,magazine2`).

**Кости.** В модели оружия можно ставить кости `addon_*` — движок исключает их из анимаций
(ключи отбрасываются при загрузке) и держит в bind-позе, при этом кость наследует трансформ
родителя (можно подвесить к подвижной кости — крышке, магазину, затвору). Слот с костью берёт
позицию/ориентацию кости (оффсеты нулевые), крен слота при прицеливании обнуляется.
(`gw-site/.../attachment_system.md:204-233`; реализация — `xrCore/Animation/SkeletonMotions.cpp`,
`Layers/xrRender/SkeletonAnimated.cpp` — по вики, сам не читал.)

**Вложенные слоты.** У аддона в модели ищутся кости строго `slot_1`, `slot_2`, … подряд; тип
слота = `slot_<N>` в секции аддона, иначе `provided_slot_type`, иначе `65535` (`eNone`);
вложенные слоты не сохраняются — пересобираются из костей при установке. Именованных вложенных
слотов и `_world`/второй кости у них нет.

**Белый список.** `<slot>_addons = sec1,sec2` — только корневые слоты, ищется в секции оружия,
затем в секции-источнике строк слотов (`SectionForAddonSlotLines`, `parent_section`);
`IsAddonAllowedInSlot` (`Weapon.cpp:3098-3114`): пустой список = разрешено всё; иначе нужно
совпадение секции **и** типа крепления.

**Доп. трансформации в оружии.** `<addon>_scale` — масштаб только HUD-модели; `<addon>_offset` —
сдвиг xyz (HUD и world), но читается **только** для аддонов из белого списка какого-либо слота
(`m_addon_section_offsets`, `Weapon.cpp:3069-3079`).

**Секция аддона** (вики:302-325): `visual` (обязателен, со скелетом), `addon_type`
(`base_scope`, `colim_scope`, `lsa`, `attachment`, `silencer`), `slot_type`, `provided_slot_type`,
`slot_<N>` (тип вложенного слота), `has_ort` + `visual_right`, `inverted_attachment`
(не наследовать крен), `inv_weight`, `inv_name`, `mag_type`, `grip_type`, `ammo_mag_size`,
`scope_*`/`3d_*`/`scope_reticle_sfp`/`min_zoom_k`/`scope_nightvision`/`scope_dynamic_zoom`/
`scope_zoom_steps`/`scope_alive_detector`/`scope_inertion_factor`, `laser_*` (`dot`-кость),
`attachment_occupy_groups`/`attachment_conflict_groups`/`attachment_conflict_mode`.
`addon_type` определяет «оружие считается с прицелом» (`mainScopeSlotIsBusy`, `weapon_is_scope()`,
`IsAddonSuitableForZoom`), цену и приоритет автовыбора слота.

**Дефолтные аддоны.** `CWeapon::SpawnDefaultAddons` (`Weapon.cpp:3146-3278`) при `net_Spawn`,
один раз за жизнь экземпляра (флаг `default_addons_was_loaded` пишется в сейв):
корневые — `slot_<name> = <section>`; вложенные — ключ-путь
`<root>.<addon>.<slot>[.<addon>.<slot>…] = <section>[|left|right]`; обход в цикле, пока дерево
растёт. Дефолты идут **в обход** `CanAttach`: несовпадение `slot_type` не блокирует, а пишется
предупреждением `! [AttachmentSystem] [<оружие>]: default addon … has slot_type N, but slot […]
has type M` (`WarnDefaultAddonSlotTypeMismatch`, `Weapon.cpp:3131-3144`); конфликтные зоны не
проверяются; несуществующая секция в ключе-пути вложенного дефолта — `R_ASSERT` (вики:444).

**`dont_detachable_slots`.** Список корневых слотов, которые нельзя оставить пустыми: снять
нельзя, заменить — можно (`IsAddonCanBeDetached`; учитывается в контекстном меню, «быстрой
разборке», снятии перед апгрейдом и при разрешении конфликтов).

**Установка/снятие.** `CWeaponMagazined::CanAttach/Attach/AttachAttachment/AttachByOldSystem/
Detach(u32 addon_id)/Detach(section)/CanDetach` (`WeaponMagazined.h:102-109`). Замена занятого
слота: `ResolveAddonConflictsBeforeAttach`, `CanReplaceAddonInSlot`, `CheckAddonConflicts`
(сначала проверяем всё, что может отклонить новый аддон, потом снимаем старый с детьми).
Снятие рекурсивное: дети снимаются первыми и каждый снятый аддон спавнится предметом в
инвентарь владельца.

**Конфликтные зоны** (`features/conflict_zones.md`): у аддона/слота три поля —
`occupy_groups` (что занимает), `conflict_groups` (с чем не совместим), `conflict_mode`
(`detach` по умолчанию / `deny`); override-ключи `<slot>_*` и `<addon>_*` в секции оружия,
`parent_section` или родителя-контейнера; поиск полей независимый (можно смешивать источники);
группы регистронезависимы, через запятую; `deny` у любой стороны запрещает attach.
Код: `GetAddonConflictDesc`, `CollectAddonConflicts`, `RemoveChildAddonConflicts`,
`ResolveAddonConflictsBeforeAttach`, `CanAttachWithoutEviction` (`Weapon.cpp`; вики:13).

**Хранение в сейве.** `CWeapon::save/load` пишет дерево: секция и `addon_type`, слот, ориентация,
свой `id` и `parent_id`, `has_scope_texture`, `provided_slot_type`, `has_ort`,
`scope_dynamic_zoom`, наличие `ammo_mag_size`, `was_inited_in_default_slots`; плюс
`default_addons_was_loaded`. **Важно:** в серверной сущности `CSE_ALifeItemWeapon` и в
`net_Export` только старые `addon_flags` — поэтому дерево теряется при пересоздании оружия по
секции (`alife():clone_weapon`, упаковка офлайн-инвентаря отрядов `sim_squad_scripted.script`,
`xr_effects.script`) — вики:536-540. При загрузке аддон с исчезнувшей секцией/слотом/родителем
**отбрасывается** с логом, предмет пропадает (вики:542).

**Визуал.** `UpdateAddonsVisibility`/`UpdateHUDAddonsVisibility` (`Weapon.cpp:3280+`) — из
видимости костей оружия меняется только `wpn_scope` (скрывается, когда оружие «с прицелом»);
`attachment_system_offset_on_world_model = x,y,z,kren` — общий сдвиг корневых аддонов на
world-модели; после attach/detach обновляются модели аддонов, HUD/world-оффсеты, доступность
режимов прицеливания, данные для инвентарной иконки.

**Прицеливание через аддоны.** Кости аддона: `wpn_scope` (основная точка), `wpn_scope_2`
(вторичная → второй зум), `dot` (ЛЦУ; сама кость скрывается, включается второй зум).
Коррекции — в HUD-секции оружия: `aim_hud_correct_offset_pos/rot` (цепочка «первой линии» от
`slot_1`) и `aim_hud_correct_alt_offset_pos/rot`; `apply_anchor_transform = true` — учитывать
поворот якоря рук; `inverted_attachment` — не наследовать крен. Прицельные параметры читаются
из секции аддона, ставшего основным прицелом; признак оптики — само наличие ключа
`scope_texture` (даже `= none`).

**Магазины.** `slot_mag` + `ammo_mag_size` меняет ёмкость (патроны обнуляются; апгрейд
`ammo_class` на это время недоступен); `mag_type` → суффикс анимаций
`anm_reload_<mag_type>_N`; `grip_type` тактической рукояти → `anm_reload_<grip_type>_<mag_type>_N`;
если суффиксной анимации нет — следующая по приоритету, вплоть до `anm_reload_N`.

**Вес и цена.** Вес оружия += `inv_weight` всех аддонов (глушитель новой системы — один раз);
цена += цена основного прицела + цена глушителя; если оружие «с прицелом», но основного прицела
нет — берётся цена секции `wpn_addon_scope` (и только если задан `scopes`).

**Как аддон попадает в слот.** Три пути: контекстное меню (`ui/UIActorMenuInventory.cpp`, только
для слотов 2/3; все подходящие слоты, занятые — «заменить»; для `has_ort` — два пункта L/R;
имя слота — id локализации из `configs/text/<lang>/ui_st_inventory.xml`: `slot_1..slot_16` и
именованные); drag&drop/автовыбор — `DeterminateParentSlotForAddon` (жёсткий приоритет по
именам `slot_1..slot_5`, префиксам `plnk_`/`atch_` и типу аддона — вики:489-496); Lua —
`weapon_addon_attach(item)` (тот же автовыбор) и `weapon_addon_detach(section)`.

**Скрипты/NPC.** `gm_armament.script` выдаёт NPC оружие и аддоны отдельными предметами
(`wpn_x|addon1|addon2` в `misc/armament/*.ltx`), движок сам прикрепляет при взятии
(`on_after_take_scope`) через `CanAttachWithoutEviction` (без вытеснения и без конфликтов);
у актора автоприкрепления нет; у торговцев/механиков аддоны остаются товаром.
`CUIDragDropListEx:AddWeaponAttachments(weapon_section)` — список аддонов для редактора фракций.

**Чего в Lua API нет** (прямая цитата вики:669): списка аддонов дерева, слотов, `parent_id`,
проверки совместимости/конфликтов. Есть только: `weapon_addon_attach`,
`weapon_addon_detach`, `weapon_is_scope()`, `weapon_set_scope/weapon_get_scope`,
`weapon_in_grenade_mode`, `add_upgrade/install_upgrade/can_install_upgrade/has_upgrade/
iterate_installed_upgrades` (`script_game_object_script3.cpp:505-530`).

**Известные ограничения xray-схемы** (вики:780-792) — их в GWE не повторяем:
нумерованные слоты и кости `slot_N` строго подряд; кости без пробелов; повороты в радианах;
дефолты не проверяются; у вложенных слотов нет белого списка/`_world`/второй кости;
`dont_detachable` только для корневых; отказ в attach не показывается игроку; дерево теряется
при пересоздании/клонировании; аддон из сейва пропадает; тип крепления — просто `u16` без
реестра (значения > 65535 обрезаются: `99999 → 34463`); фиксированный список именованных слотов
в коде; `if`-цепочка автовыбора.

#### 3.4.2. GWE сейчас

Ничего из перечисленного. Есть: `ItemDef`/`WeaponStats` (`gwe-items/src/registry.rs`),
`UpgradeCatalog` (`upgrades.rs`), `EquipmentState` (слоты 0–13, `equipment.rs`), `WeaponDef`
как таковой отсутствует (только 5 полей `WeaponStats`), `AttachmentTree` нет, `gwe-lua-api`
не имеет `gwe.weapons.*`. В `plans/45-addon-plugin-api.md` §4.3 аттачи **не выделены** в
отдельный реестр (есть только «Оружие/патроны: `WeaponDef`/`AmmoDef`» и «Апгрейды») — это
пробел, который этот бриф закрывает (§4.2).

#### 3.4.3. Рекомендация для GWE: своя система аттачей

**Принцип.** Аттачи — это **данные + дерево на инстансе**, а не класс-иерархия. Всё, что в xray
захардкожено (имена слотов, числа типов, приоритеты автовыбора, `if` по `addon_type`), в GWE —
записи реестров плана 45 (`Registry<K,T>`/`TableRegistry`/`ExtensionPoint`) и поля LTX/TOML.

**Модель данных (предложение).**

```rust
// --- данные (реестры, read-only во время игры) ---
pub struct SocketDef {            // сокет оружия или аддона-контейнера
    pub id: SocketId,             // "slot_1", "mag", "dtk", ... (открытая строка, не enum)
    pub mount: MountTypeId,       // тип крепления (см. MountTypeRegistry)
    pub hud: Transform,           // позиция + HPB (радианы) на HUD-модели
    pub world: Option<Transform>, // отдельная трансформа для world-модели (не только корневые!)
    pub bone: Option<BoneRef>,    // привязка к кости (тогда hud/world = оффсет поверх кости)
    pub second_bone: Option<(BoneRef, Transform)>, // вторая копия (магазин в анимациях)
    pub whitelist: Option<Vec<SectionId>>,         // белый список (для любых слотов)
    pub required: bool,           // = dont_detachable_slots
    pub ui_label: Option<TextId>, // подпись в меню (slot_1..slot_N, slot_mag…)
}
pub struct MountTypeDef { pub id: MountTypeId, pub name: String, pub accepts: Vec<MountTypeId> }
pub struct AttachmentDef {
    pub section: SectionId, pub visual: AssetPath, pub visual_right: Option<AssetPath>,
    pub kind: AddonKindId,        // base_scope | colim_scope | lsa | attachment | silencer | <аддон>
    pub mount: MountTypeId,       // чем ставится
    pub provides: Vec<MountTypeId>,           // тип вложенных сокетов по умолчанию
    pub sockets: Vec<SocketDef>,              // вложенные сокеты: из конфига И/ИЛИ из костей slot_N
    pub weight: f32, pub cost: i64,
    pub mods: Vec<StatModifier>,              // влияние на статы (см. StatModifierRegistry)
    pub scope: Option<ScopeParams>,           // aim_point (кость/смещение), zoom, reticle, 3d_fov…
    pub laser: Option<LaserParams>,           // dot-кость, цвет, дальность
    pub mag_type: Option<Sym>, pub grip_type: Option<Sym>, pub mag_size: Option<u32>,
    pub occupy_groups: Vec<GroupId>, pub conflict_groups: Vec<GroupId>, pub conflict_mode: ConflictMode,
    pub hide_bones: Vec<BoneName>,            // обобщение «скрыть wpn_scope»
    pub inverted: bool,
}
// --- состояние (на инстансе оружия) ---
pub struct AttachmentTree { pub nodes: Vec<AttachNode>, pub defaults_spawned: bool }
pub struct AttachNode { pub id: AttachId, pub section: SectionId, pub parent: Option<AttachId>,
                        pub socket: SocketId, pub ort: Ort, pub children: Vec<AttachId> }
```

**Реестры (план 45 §4.3 + новые).**

| Реестр | Тип | Что хранит |
|---|---|---|
| `AttachmentRegistry` | `Registry<SectionId, AttachmentDef>` | аддоны (секции `[addon]` и наследники) |
| `MountTypeRegistry` | `TableRegistry<MountTypeId, MountTypeDef>` | типы креплений; `accepts` вместо строгого равенства чисел (пикатинни принимает weaver и т.п.); LTX-числа маппятся в id (`"0"`→`picatinny`) для совместимости |
| `SocketDefRegistry` | `Registry<SectionId, Vec<SocketDef>>` | сокеты оружий (или поле в `WeaponDef`) |
| `AutoSlotPolicyRegistry` | `ListRegistry<AutoSlotPolicy>` | политики автовыбора слота (`scope`, `laser`, `rail`, `default`) — **данные** вместо `DeterminateParentSlotForAddon` |
| `ConflictGroupRegistry` | `TableRegistry<GroupId, GroupDef>` | группы конфликтных зон (для диагностики/UI) |
| `HudAttachRegistry` | `Registry<SectionId, HudAttach>` | как аддон рисуется в руках (кость/сокет hud-модели, масштаб, скрытие) — связь с §3.5 |

**Резолвинг и установка.** `resolve_sockets(tree, addon_section) -> Vec<SocketCandidate>`
(путь слотов + свободен/занят/заменяем), порядок детерминированный; выбор — по политике из
`AutoSlotPolicyRegistry`; `can_attach(tree, addon, socket) -> Result<AttachPlan, AttachReject>`
с кодами отказа (`MountMismatch`, `NotInWhitelist`, `RequiredSocket`, `ConflictDeny`,
`NoFreeSocket`, `Occupied`, `UnknownSection`); `attach(plan)`, `detach(id)` (рекурсивно, дети →
предметы в инвентарь), `replace(id, addon)`. **Отказ показывать игроку** (тост/подсказка), а не
только в лог.

**Совместимость/конфликты.** `MountTypeRegistry.accepts` + `whitelist` + конфликтные зоны
(`occupy/conflict/mode`) — три уровня, каждый опционален. Override-ключи делаем **адресными**
(`<путь-слота>_conflict_groups`), а не «по имени слота на все уровни» (в xray это протекает —
вики:118).

**Влияние на статы.** Никаких «отдельных» ключей на каждый эффект: аддон даёт
`mods: Vec<StatModifier>` (`StatId::Dispersion`, `Recoil`, `ZoomFactor`, `ZoomInertion`,
`MagSize`, `Weight`, `ReloadSpeed`, `Silence`, `AimSpeed`, `LaserRange`, …); эффективные статы
оружия = `base(WeaponDef) + upgrades + attachments + condition` → кэш в `WeaponState`
(пересчёт на attach/detach/upgrade/condition). Это заменяет разбросанные `scope_zoom_factor`,
`silencer_*`, `ammo_mag_size` и т.п.

**Сокеты на модели.** При загрузке OGF искать кости `slot_1..slot_N` (подряд) и `addon_*`;
но сокеты **всегда** есть в данных (конфиг/`WeaponDef`), кость — лишь опциональный источник
трансформа (если кости нет — работает конфиг; в xray наоборот: нет кости → крепление к корню).
Вложенные сокеты аддона — из `AttachmentDef.sockets` (можно генерировать из костей при импорте
`import-xray`).

**Магазины/анимации.** `slot_mag` — обычный сокет с `mount = mag`; `mag_size` — модификатор;
`mag_type`/`grip_type` — селектор клипа перезарядки (в `HudProfile`, §3.5); `required = true`
для «неснимаемых».

**Визуал.** `hide_bones`/`show_bones` у аддона + правило по умолчанию (кость `wpn_scope`
скрывается, если оружие «с прицелом» — сохранить как поведение данных, а не кода).
`world_offset` — общий сдвиг корневых аддонов на world-модели как поле `WeaponDef`.

**Прицеливание.** Точка прицела/ЛЦУ — из `AttachmentDef.scope.aim_point`/`laser.dot`;
коррекции — из HUD-профиля оружия (§3.5); `apply_anchor_transform`/`inverted` — поля данных.

**Авто-оффсет прицела к центру экрана (`WPN_SCOPE`) — обязательное требование владельца.** В
`xray-16` — `CWeapon::get_aim_offset_to_center` (`Weapon.cpp:6093-6194`) и `calc_aim_addon_offset`
(`6195-6343`): для прицела-аддона собирается мировая цепочка `hud_transform` (HUD-предмет оружия,
обычно первый кадр idle) `→` поправка `hands_offset`/`correct_rot` `→` (опциональный поворот
`aim_z_rot`/`rotation_matrix`) `→` [`bone_name` на модели оружия `m_model_2`] `→` `addon_item_pos`
`→` локальная матрица кости `wpn_scope` модели прицела; цель — центр HUD-камеры на глубине 0.5 м
(`hud_cam.c + hud_cam.k * depth`); разница переводится в локальные координаты базовой матрицы
камеры, Z-компонента масштабируется `0.2 * coff`, при повороте компенсируется разница
«с поворотом/без»; результат пишется в `addon.calc_aim_offset/calc_aim_rot` (`wpn_scope_2` — во
второй/`calc_second_aim_*`; `dot` ЛЦУ получает ручную поправку). Прицел считается готовым
(`has_aim_offset`), когда кость найдена; при смене аддона/режима зума/привязок HUD оффсет
пересчитывается (`calc_aim_addon_offset` вызывается из `InitAddons`/`UpdateAddons...`), а сам HUD
при прицеливании сдвигается на этот оффсет так, чтобы `wpn_scope` оказался точно в центре экрана.
В GWE делаем **свою реализацию** (код xray-16 не переносим): отдельный крейт `gwe-viewmodel` —
`ViewModelRig`/`ScopeMount` (модель оружия + скиннинг/поза + аддон с `addon_item_pos`/опциональной
родительской костью + кость `wpn_scope`/`wpn_scope_2`), решатель `aim_offset_to_center` без
хрупкого `0.2*coff`-хакa: из позы скелета считается положение кости прицела в HUD/камера-пространстве
и подбирается локальный сдвиг/поворот рига так, чтобы точка кости проецировалась ровно в центр
кадра (NDC ≈ 0,0) при текущем HUD-FOV/аспекте (глубина — параметр `target_depth` с настраиваемым
множителем, чтобы не двигать оружие слишком близко/далеко); поддерживаются поправки прицела
(`aim_z_rot`, `correct_offset/rot`), вторичный `wpn_scope_2`, ЛЦУ `dot`, отсутствие кости
(оффсет = 0/фолбэк), плавный переход hip↔aim и инвалидация кэша при attach/detach/зуме/смене
профиля. Обязательные тесты: синтетические позы (`wpn_scope` в произвольных точках/под поворотом
камеры) — проекция кости в центр с точностью ≤1e-4 NDC; цепочка «оружие → родительская кость →
аддон → кость прицела»; второй зум; реальные OGF `GlobalWar/gamedata/meshes/dynamics/weapons/**`
с костью `wpn_scope` (читаются через `gwe-assets-xray`/`gwe-anim`, read-only); скорость расчёта и
нулевая цена при выключенном прицеливании. Результат входит в `WeaponState`/`HudRig` и
кэшируется; в сейвы/сеть идёт состояние прицеливания/режима, а не матрица (пересчёт при загрузке).

**Lua/аддоны.** `gwe.weapons.attach(weapon, section[, socket])`, `detach(weapon, attach_id)`,
`tree(weapon)`, `sockets(weapon)`, `can_attach(...)`, `conflicts(...)`;
хуки `on_attach_before` (можно отклонить/подменить сокет/добавить конфликт),
`on_attach_after`, `on_detach`, `on_conflict_resolved`; события `attachment_changed`.
Реестры доступны аддонам: `gwe.registry.attachments.*`, `gwe.registry.mounts.*`.

**Сейвы.** `AttachmentTree` внутри `ItemInstance` (секция `Items`/`Inventory`); версия + миграции;
при загрузке — валидация (секция, сокет, родитель, тип) и при ошибке **вернуть предмет в
инвентарь владельца** (в xray он пропадает), запись в лог `[attachments]` и событие
`attachment_dropped`. Для сети — репликация `AttachmentTree` как списка узлов (id/parent/socket/
section/ort) в `ItemInstance`-снапшоте; интенты `AttachIntent`/`DetachIntent`, сервер авторизует.

**Совместимость с контентом GW.** Парсер `LegacyAddonParser`: `use_attachment_system`,
`addon_slot_*_offset[_world|_2]`, `<slot>_addons`, `<addon>_scale/_offset`, `addon_type`,
`slot_type`/`provided_slot_type`/`slot_<N>`, `has_ort`/`visual_right`, `inverted_attachment`,
`dont_detachable_slots`, `attachment_*_groups/mode`, дефолты `slot_X` и ключи-пути
`slot_X.<addon>.<slot>…`. Старая схема (`scopes`, `silencer_name`, `scope_status`, `addon_flags`,
`scope_x/scope_y`) → `LegacyAddonAdapter` (один сокет `scope`/`silencer`/`launcher` с
`mount = legacy_*`), чтобы 90 % контента GW заработало без правок конфигов.

**Этапы (A0…A5, каждая — самостоятельная волна/план).**

| Этап | Содержание | Оценка |
|---|---|---|
| A0 | `AttachmentDef`/`SocketDef`/`MountTypeDef`, парсер LTX (включая legacy), реестры, диагностика/валидатор конфигов (`gwe-addon` отчёт) | S–M |
| A1 | `AttachmentTree` на инстансе, `resolve_sockets`, `can_attach/attach/detach/replace`, рекурсивный detach, юнит-тесты на конфигах GW (АКС-74У, RU-556, Гроза) | M |
| A2 | Конфликтные зоны, `required`-слоты, белые списки, вес/цена (агрегация), `hide_bones` | M |
| A3 | Статы через `StatModifierRegistry`, магазины (`mag_size`, `mag_type`, `grip_type`), прицелы/ЛЦУ/второй зум → связка с §3.3 | M–L |
| A4 | UI: контекстное меню/драг-дроп/экран сборки (`gwe-ui`), Lua (`gwe.weapons.*`), хуки/события, сейвы/сеть | M–L |
| A5 | Редактор (SDK-панель: сокеты/аддоны на модели, как Hud Tuner), `import-xray`, миграция контента, legacy-адаптер | M |

**Сложность/приоритет.** L (суммарно XL с UI и редактором) / **P0** (без аттачей не собрать
ни одно оружие GW). **Риски.** Объём данных: 89 худ-секций, десятки файлов
`configs/weapons/addons/**` (магазины, ДТК, рукояти, планки, прицелы, глушители) — нужен
автоматический отчёт по покрытию парсера; расхождение «кость vs конфиг»; конфликтные зоны в GW
используются пока в одном месте (Гроза) — не переусложнять; при замене `ItemDef` на инстансы
не сломать `gwe.items.*`.

### 3.5. HUD и руки игрока (детально)

#### 3.5.1. Как устроено в xray-16 / GlobalWar `[xray]`

**Риг рук — `player_hud`** (`player_hud.h/.cpp`). Это объект-«риг» от первого лица:

- `m_model` — анимированная модель рук (`IKinematicsAnimated`, секция рук с `visual`, например
  `actor_hud_05` или `player_hud_section` костюма);
- `m_model_2` / `m_model_3` — **статические** модели-«снимки» первого кадра `anm_idle_aim` и
  `anm_idle` (позы покоя: в прицеле и от бедра; нужны для расчёта точки прицела/ЛЦУ и пинка);
- `m_transform` (руки от HUD-камеры + инерция), `m_second_transform` (без инерции),
  `m_rest_transform` (с zoom-оффсетом);
- `m_ancors` — кости с префиксом `ancor_` (обычно `ancor_0`, `ancor_1`, …), это точки привязки
  предмета к рукам (`load_ancors`, `player_hud.cpp:1200-1207`);
- `m_attached_item` + `m_pool: map<section, attachable_hud_item*>` — кэш предметов;
- `attach_item/detach_item/detach_all_items/hot_reload_attached_weapon_hud`,
  `allow_activation`/`CheckCompatibility`, `set_bone_visible`, `tune(Ivector)`;
- `calc_transform(attach_slot_idx, offset, result, result2, result3)` (`player_hud.cpp:1778+`):
  `result = m_transform * bone(ancor[slot_idx]) * offset`; `result2` — то же на статичной
  позе прицеливания; `result3` — поза покоя для ЛЦУ (блендинг hip/aim по `zoom_factor`).

**Два рига — не про классы предметов.** `extern player_hud* g_player_hud[2]` — комментарий
`0 - right hand | 1 - left hand`; создаются оба в `Level.cpp:215-218`; обновляются одной и той
же HUD-камерой (`Actor.cpp:1324-1340`); активный `CHudItem` вешается в `[0]`, а второй предмет
(детектор) живёт в `[1]` (`Actor.cpp:1365-1398`, `WeaponMagazined.cpp:544-545`,
`Weapon.cpp:1983`); когда в `[1]` есть предмет — у `[0]` скрывается кость `l_clavicle`
(`Actor.cpp:1386`). **Положение рук при этом задаётся не ригом, а данными предмета**: у каждого
предмета своя HUD-секция, и в ней свои `hands_position/aim_hud_offset_*`. Поэтому «два худа,
чтобы развести пистолеты/детекторы и винтовки» — это исторический костыль: в текущем xray-16
разные классы предметов уже разводятся **своими HUD-секциями**, а второй риг нужен только
для одновременного второго предмета в руках. Второй риг использует `attach_place_idx = 1` —
это индекс якоря `ancor_1` и суффикс `_16x9` для анимаций offhand-предмета
(`player_hud.cpp:743, 977`).

**`attachable_hud_item`** (по предмету): `m_sect_name`, `m_visual_name`, `m_model` (модель
предмета), `m_model_2/m_model_3` (статические позы предмета), `m_attach_place_idx`,
`m_monolithic` (без `item_visual` — модель оружия используется как HUD-модель),
`m_measures: hud_item_measures`, `m_attach_offset`, `m_item_transform`, `hud_transform`,
`m_item_rest_transform`, `m_hand_motions: player_hud_motion_container` (анимации рук),
состояние пинка (`m_shot_aim_*`), `setup_firedeps`, `render`, `set_bone_visible`,
`calc_addon_aim_offset`, `set_rest_poses`.

**`hud_item_measures`** (`player_hud.h:47-90`) — что именно настраивается на предмет:

| Поле | Ключи LTX (из `player_hud.cpp:487-593`) | Смысл |
|---|---|---|
| `m_hands_attach[2]` | `hands_position[_16x9]`, `hands_orientation[_16x9]` | руки относительно HUD-камеры (базовое положение) |
| `m_item_attach[2]` | `item_position`, `item_orientation` | предмет относительно кости-якоря рук |
| `m_hands_offset[0..1][0]` | — (нули) | базовое состояние (hip) |
| `m_hands_offset[0..1][1]` | `aim_hud_offset_pos/rot[_16x9]` | прицеливание |
| `m_hands_offset[0..1][2]` | `gl_hud_offset_pos/rot[_16x9]` | прицеливание из подствольника |
| `m_hands_offset[0..1][3]` | `aim_hud_correct_offset_pos/rot[_16x9]` | коррекция прицела «первой линии» (цепочка от `slot_1`) |
| `m_hands_offset[0..1][4]` | `aim_hud_correct_alt_offset_pos/rot[_16x9]` | коррекция остальных прицелов |
| `m_fire_point_offset` + `m_fire_bone` | `fire_point`, `fire_bone` | точка вылета пули |
| `m_fire_point2_offset` + `m_fire_bone2` | `fire_point2`, `fire_bone2` | вылет из подствольника |
| `m_shell_point_offset` + `m_shell_bone` | `shell_point`, `shell_bone` | вылет гильзы |
| `m_inertion_params` | `inertion_*` (по `load_inertion_params`) | инерция/покачивание (pitch offsets, origin offset, tendto speed, min angle, `m_offset_LRUD[_aim]`) |
| `m_prop_flags` | `e_fire_point`, `e_fire_point2`, `e_shell_point`, `e_16x9_mode_now` | какие поля заданы / режим 16:9 |

Ассерты загрузки: `fire_bone` без `fire_point` (и наоборот) и `fire_bone2`/`shell_bone` —
ошибка (`player_hud.cpp:556-561`). Монолитная модель (`load_monolithic`) читает
`position`/`orientation`/`fire_point` из секции оружия.

**Анимации HUD** (ключи `anm_*` в HUD-секции; формат значения — `<анимация рук>,
<анимация оружия>, <скорость>`; вторая и третья части опциональны —
`gw-site/.../addons/howto/hud_animations.md:85-113`):
`anm_show`, `anm_hide`, `anm_idle`, `anm_idle_sprint`, `anm_idle_moving`,
`anm_idle_moving_crouch`, `anm_idle_aim`, `anm_idle_aim_start[_empty]`,
`anm_idle_aim_end[_empty]`, `anm_shots`, `anm_shots_aim`, `anm_shots_aim_scope`,
`anm_shots_last`, `anm_shots_aim_l`, `anm_shots_when_aim`, `anm_shots_when_aim_last`,
`anm_shots_last_aim_scope`, `anm_shots_aim_scope_w_gl`, `anm_shots_last_aim_scope_w_gl`,
`anm_reload`, `anm_reload_empty`, `anm_reload_misfire`, `anm_reload_<mag_type>[_N]`,
`anm_reload_<grip_type>_<mag_type>_N`, `anm_bore`, у подствольника — `*_w_gl`, `*_g`
(`WeaponMagazinedWGrenade.cpp:149-159`); выбор — `isHUDAnimationExist`/`WhichHUDAnimationExist`,
приоритеты поиска на последнем патроне/в зуме — `attachment_system.md:592-603`; случайные
варианты `name1..name8`; камера-тряска `anims/camera_effects/weapon/<anim>.anm` (`PlayCamAnim`);
скорость анимации масштабируется (`GwActorMotionFactor`, `reload_speed`/`draw_speed` —
`player_hud.cpp:85-100`); модель оружия при отсутствии своей анимации играет `idle`.

**Состояния предмета в руках** (`HudItem.h:20-26`): `EHudStates { eHidden, eIdle, eShowing,
eHiding, eBore }` + подсостояния `CWeapon::EWeaponSubStates { eSubstateReloadBegin,
eSubstateReloadInProcess, eSubstateReloadEnd }`; `PlayAnimIdle/PlayAnimBore/
PlayAnimIdleMoving/PlayAnimIdleSprint/PlayAnimIdleMovingCrouch`, `OnAnimationEnd(u32 state)`.

**Руки как часть костюма.** Секция рук задаётся костюмом (`player_hud_section`), без костюма —
`actor_hud_05`; модель кладётся в `dynamics/weapons/wpn_hand/...`, общие анимации рук —
`meshes/globalwar_weapons/wpn_hand_animations/*.omf`; скелет рук должен совпадать с базовым
`wpn_hand_01` (`hud_animations.md:116-136`).

**Пинок выстрела в прицеле.** `player_hud::apply_shot_aim_kick` + `attachable_hud_item::
shot_aim_kick_weight`: каждый кадр сравнивается кость-якорь (`ancor_0`) в текущей позе и в
статичной позе прицеливания (первый кадр `anm_idle_aim`) и модель рук сдвигается так, чтобы от
пинка осталась доля `factor`; окно `kick_time` + плавный возврат `kick_fade`; ключи
`shot_aim_hud_factor/kick_time/kick_fade` (+ override в секции прицела-аддона), cvar'ы
`hud_shot_aim_mode/factor/kick_time/kick_fade`; альтернатива — отдельные анимации
`anm_shots_aim_scope*` (`attachment_system.md:586-651`).

**Инерция/свободное покачивание.** `inertion_params` (см. выше), `EffectorBobbing`,
`EffectorZoomInertion`, `CameraLook`, `control_inertion_factor`, `crosshair_inertion`.

**Рендер HUD.** Отдельная HUD-камера: `Cameras().hud_camera_Matrix(trans)` в
`CActor::UpdateCL` (`Actor.cpp:1324-1334`), HUD-проход `g_player_hud[0]->render_hud(...)`
(`Actor.cpp:1742`), `hud_fov` в секции оружия (`hud_fov = 0.78`), `zoom_hide_crosshair`.

**Hud Tuner** (`player_hud_tune.h/.cpp`, `class CHudTuner : public xray::editor::ide_tool`):
окно редактора в игре (`-uidbg`, F10 → Tools → Hud Tuner), режимы `HUD_POS`, `HUD_ROT`,
`HUD_POS_AIM`, `HUD_ROT_AIM`, `HUD_POS_ALT_AIM`, `HUD_ROT_ALT_AIM`, `HUD_POS_COR_AIM`,
`HUD_ROT_COR_AIM`, `HUD_ALT_POS_COR_AIM`, `HUD_ALT_ROT_COR_AIM`, `HUD_POS_GL`, `HUD_ROT_GL`,
`ITEM_WRD_POS`, `ITEM_POS`, `ITEM_ROT`, `FIRE_POINT`, `FIRE_POINT_2`, `SHELL_POINT`,
`ARTEFACT_POINT_POS`, `ARTEFACT_POINT_ROT`; выбор предмета (`MAIN_ITEM`/`OFFHAND_ITEM`);
копирование в буфер как LTX-ключей (`[<худ-секция>]`), плюс тюнинг слотов
(`m_weapon_slots: map<slot, SlotTransform>`), `<аттач>_offset/_scale`,
`attachment_system_offset_on_world_model` (`hud_animations.md:70-83`).

#### 3.5.2. GWE сейчас

Вьюмодели/рук/HUD-рига нет вообще: `docs/player.md` — камера первого лица и физика игрока без
модели; `docs/render.md` не описывает HUD-проход; `gwe-ui::hud` — только 2D-виджеты
(`HudModel { hp, max_hp, stamina, max_stamina, ammo, max_ammo, money, damage_flash, popups,
hints, crosshair }`); `gwe-anim` умеет скелет/клипы/кросс-фейд/батч/стейт-машину (11 состояний:
`Idle, Walk, Run, WalkAim, RunAim, Fire, Reload, Hit, Death, Crouch, Jump`) и 2-костный IK
(`gwe-anim/src/ik.rs::solve_two_bone_ik`), но это **риг тела NPC**, а не HUD; `gwe-render` рисует
скиннингованные модели в world-батче; отдельной HUD-камеры/FOV/прохода нет. Заготовки
«hud-секций» в `gwe-configs`/`gwe-items` не читаются (кроме `hud_fov`/`hands_position` как
сырых ключей — парсера нет).

#### 3.5.3. Рекомендация для GWE: один HUD-риг, профили вместо второго худа

**Главный вывод.** Дублировать HUD не нужно и вредно. «Раздельное выравнивание рук для разных
классов предметов» — это **слои профилей**, а не второй риг:
`класс предмета → слот (main/offhand) → конкретный предмет`; все три — данные, эффективный
профиль = сумма дельт (base класса + дельта слота + дельта предмета). Один риг = один скиннинг
рук + один (или два) скиннинга предметов, один проход рендера.

**Модель данных.**

```rust
pub struct HudRig {                        // один на локального игрока
    pub hands: SkinnedModel,               // модель рук (из костюма/дефолта)
    pub hands_anim: AnimPlayer,            // проигрыватель анимаций рук
    pub rest_hip: StaticPose, pub rest_aim: StaticPose, // «снимки» позы покоя
    pub anchors: Vec<BoneId>,              // кости ancor_0..N
    pub camera: HudCamera,                 // матрица HUD-камеры + hud_fov
    pub slots: [Option<HudSlotState>; MAX_HUD_SLOTS], // main, offhand, … (открытый список)
    pub inertion: InertionState,
}
pub struct HudSlotState { pub item: ItemId, pub profile: EffectiveHudProfile, pub model: SkinnedModel,
                          pub anim: HudAnimState, pub anchor: u8, pub bone_mask: BoneMask,
                          pub kick: ShotKickState, pub monolithic: bool }
pub struct HudProfile {                    // per hud-секция предмета (данные)
    pub hands: [Transform; 5],             // Base, Aim, Gl, AimCorrect, AimAltCorrect
    pub item: Transform,                   // предмет относительно якоря
    pub anchor: u8, pub fire_point: Option<PointOnBone>, pub fire_point2: Option<PointOnBone>,
    pub shell_point: Option<PointOnBone>,
    pub anims: Map<HudAnimSlot, HudAnimDef>, // hands_clip, item_clip, speed, fallbacks
    pub inertion: InertionParams, pub hud_fov: f32, pub hide_crosshair_in_zoom: bool,
    pub aspect: Option<AspectId>,          // 16:9 / 4:3 профиль (вместо суффикса _16x9 в ключах)
}
pub struct HudClassProfile { pub kind: ItemKindClass, pub base: HudProfileDelta } // pistol, rifle, detector, knife, grenade, binocular, …
pub struct HudSlotProfile { pub slot: HudSlotId, pub delta: HudProfileDelta }     // main/offhand
```

**Порядок вычисления трансформа** (повторяет логику xray `calc_transform`, но с дельтами):
`hands_xform = hud_camera * inertion * profile.hands[state]` →
`anchor_xform = hands_xform * bone(anchors[profile.anchor])` →
`item_xform = anchor_xform * profile.item * slot_delta * class_delta * item_delta` →
`+ additive-слои (инерция, пинок)` → `+ IK-оверрайд` (опционально).
Статические позы покоя (`rest_aim`/`rest_hip`) нужны для точки прицела/ЛЦУ и для пинка —
считать один раз на смену клипа/аддонов (как `set_rest_poses` в xray).

**Слои поверх анимации (additive/override)** — то, что делает систему гибкой:

| Слой | Что делает | Аналог в xray |
|---|---|---|
| `AdditiveBoneDelta` | дельты костей поверх позы (инерция/покачивание/пинок/дыхание) | `inertion_params`, `apply_shot_aim_kick` |
| `PoseOverride` | жёсткая подмена позы (статические rest-позы, «прицеливание» без клипа) | `m_model_2/m_model_3`, `set_static_idle_pose` |
| `AttachDelta` | трансформы моделей аддонов в руках (прицел/магазин/ЛЦУ) | `addon_item_pos`, `calc_addon_aim_offset`, `update_hud_additional` |
| `BoneMask` | скрытие/показ костей (оружие/руки) | `set_bone_visible`, `wpn_scope` |
| `IKOverride` | доводка левой руки до цевья/рукояти (опционально) | в xray нет (только анимации) |

**Реестры.** `HudProfileRegistry: Registry<HudSectionId, HudProfile>`,
`HudClassProfileRegistry: Registry<ItemKindClass, HudClassProfile>`,
`HudSlotProfileRegistry: TableRegistry<HudSlotId, HudSlotProfile>`,
`HudAnimRegistry: Registry<HudAnimSlot, HudAnimDef>` (аддон может добавить свой слот анимации,
например `anm_idle_special`), `HudSlotRegistry: ListRegistry<HudSlotDef>` (main/offhand/…,
открытый список — чтобы аддон мог добавить слот, а не хардкодить два рига).

**Данные.** Парсер hud-секций: `item_visual`/`visual`, `hands_position[_16x9]`/`hands_orientation`,
`item_position`/`item_orientation`, `aim_hud_offset_pos/rot`, `gl_hud_offset_pos/rot`,
`aim_hud_correct_offset_pos/rot`, `aim_hud_correct_alt_offset_pos/rot`, `fire_bone/fire_point`,
`fire_bone2/fire_point2`, `shell_bone/shell_point`, `attach_place_idx`, `hud_fov`,
`zoom_hide_crosshair`, `anm_*`, `shot_aim_hud_*`, `inertion_*`, монолитный вариант
(`position`/`orientation`); суффикс `_16x9` → поле `aspect`. `HudClassProfile` — из полей
класса/вида (`kind`, `weapon_class`, `slot`, `animation_slot`, `single_handed`).
Патчи DLTX (план 45 §3.5) для правки оффсетов без копирования `w_*.ltx`.

**Куда ложится в `gwe-anim`.** Нужны: (a) `AnimPlayer` с двумя моделями и общим временем
(руки + предмет), со скоростью/фолбэками по имени слота; (b) additive-слой дельт костей;
(c) `PoseOverride`/статичные позы; (d) события клипов (`Shot`, `ReloadDone`, `ShowDone`,
`HideDone`, `HudAnimDone(slot)` — сейчас в `gwe-anim` есть `Shot/Footstep/ReloadDone/
DeathDone`); (e) HUD-батч в основном пайплайне рендера с общими шейдерами/освещением/тенями
и отдельным depth-слоем/диапазоном (см. требование об окружении ниже); (f) опционально IK левой руки
(`solve_two_bone_ik` уже есть). Скелеты рук GW (`wpn_hand_01`) — обычные OGF/OMF, читаются
`gwe-assets-xray` (проверено на NPC-моделях; для рук нужен только маппинг костей по имени).

**Окружение, тени и цена HUD-вьюмодели — обязательное требование владельца (2026-12-26).**
HUD/руки игрока должны визуально жить в мире: на модели худа (руки/оружие/аддоны) должны
работать **окружающее освещение и тени** — солнечные CSM-тени от существующего каскадного атласа
(модель принимает тени, как обычная геометрия), ambient/небо/`environment.ltx`, погода (туман/
дождь/мокрые поверхности/молнии/флеш), PBR-lite-материалы — чтобы игрок ощущался частью
окружения. При этом **не дублировать работу рендера и не ронять FPS**:
- **Один рендер-пайплайн, ноль копий.** HUD-вьюмодель рисуется теми же `world.wgsl`/skinned-
  пайплайнами, material-биндингами, CSM-атласом, `EnvironmentUniform`/погодными uniform'ами,
  что и мир; **никаких** отдельных шейдеров освещения/теней, второй карты теней, второго shadow-
  пасса, второй копии лайт-цикла/функций тумана/мокрых поверхностей. Допустим только отдельный
  **depth-слой/диапазон** (очистка depth для вьюмодели + draw) в том же цветовом таргете Primary,
  чтобы руки не резались геометрией мира; цвет не очищается, full-screen проходов не добавляется.
  Если HUD-FOV/камера отличаются от мировых — меняется только вершинная/локальная матрица
  вьюмодели; мировые позиции для CSM/света остаются валидными (вьюмодель привязана к камере
  игрока в мировых координатах, тени считаются по мировым координатам, не по экранным).
- **Тени только как приёмник по умолчанию.** Вьюмодель сэмплирует существующие CSM-каскады
  (receiver) и не добавляется в CSM-кастеры (иначе нужен был бы дублирующий shadow-проход ради
  самозатенения рук; при желании — позже опциональный отдельный дешёвый приём, не в v1).
- **Скиннинг/аплоад — существующий путь `gwe-anim`/`gwe-render`**, батчи рук+оружия+аддонов
  собираются по материалам (1–3 draw call'а), GPU-буферы переиспользуются/обновляются только
  при смене позы/аддонов; никаких per-frame аллокаций и повторной сборки пайплайнов.
- **Нулевая цена при выключенном/отсутствующем HUD:** нет активной вьюмодели → depth-слой/draw
  не записываются, кадр бит-в-бит и FPS как в обычном мире. При включённой вьюмодели — замер
  FPS/CPU/GPU до/после (обязательно в отчёте волны: сколько draw call'ов и мс добавилось, почему;
  бюджет — без заметной просадки FPS на factory/`--play`, цель ≤0.1–0.2 мс CPU и ≤0.3 мс GPU
  сверх кадра; при снижении — разбор причины: дополнительный depth-слой, скиннинг, кол-во draw
  call'ов, а не «магия»). Дефолт без вьюмодели не затрагивается.
- **Проверка визуала:** на реальных `factory`/`labx8` скриншоты с HUD в тени/на солнце/в тумане/
  дожде/грозе (HUD меняет яркость/затенённость при повороте к солнцу/в тени/под крышей), сравнение
  FPS с выключенной вьюмоделью; тесты/числа — в журнал плана и changelog.

**Ноги/тело текущего костюма в HUD — требование владельца (2026-12-26).** В виде от первого лица
должны быть видны **ноги и нижняя часть тела надетого костюма** (без костюма — стандартная модель
актёра); руки остаются отдельной HUD-моделью-ригом (`player_hud_section`). Как устроено в контенте:
у костюма в `configs/misc/outfit/*.ltx` есть `actor_visual` — модель **тела актора** в этом костюме
(напр. `stalker.ltx:8 actor_visual = actors\stalker_neutral\stalker_neutral_1.ogf`,
читается `CustomOutfit.cpp:102-103` в `m_ActorVisual`), `player_hud_section` — руки HUD и
`visual` — модель **предмета-костюма** для инвентаря/мира (`dynamics/outfit/...`), её для тела
использовать нельзя. Без костюма — `[actor] visual` (`creatures/actor.ltx`: `actors\stalker_hero\stalker_hero_1.ogf`).
Модели тела — скелет `bip01_*` (42 кости: `bip01`, `bip01_head`, `bip01_l_calf`, `bip01_*_finger*` и т.д.).
**Рекомендация (вариант лучше «прятать кости»):** не полагаться на `LL_SetBoneVisible` для
скиннинга — у skinned-меша вершины взвешены на несколько костей, скрытие кости не убирает
надёжно её треугольники (или ломает позу). Вместо этого:
- **`BodyRig` (вид от первого лица, отдельный от `HudRig` рук):** модель = `actor_visual` текущего
  эффективного костюма (с учётом апгрейдов/визуала), иначе `[actor] visual`; один скиннинг тела,
  корень у ног игрока (feet/капсула), привязан к позиции/рысканью игрока в мире.
- **Маска видимых частей — данные + предвычисление:** `BodyMask`/`VisibleParts` (пресет `LowerBody`:
  таз/бёдра/голени/стопы [+ низ живота]; скрыть голову/шею/грудь/плечи/руки/кисти). На загрузке
  OGF один раз строится **отфильтрованный индексный буфер/подсет** по доминирующей кости весов
  вершин (или по сабмешам/материалам, если модель сегментирована); в горячем пути — 0
  пересчётов, лишние вершины не скиннятся (index buffer их не ссылается). Порог/списки костей —
  дефолт по именам `bip01_*` + override в данных (`fp_hide_bones`/`fp_show_bones`, а при кривой
  топологии — опциональный `fp_visual`, отдельная FP-модель ног только как fallback-контент).
- **Анимация ног от первого лица:** отдельный стейт-набор `BodyAnimState` (`Idle/Walk/Run/Sprint/
  Back/Strafe/Crouch/Jump/Land`), скорость/фаза от фактической скорости игрока; переиспользовать
  клипы тела (`gwe-anim`) где возможно, при необходимости — свои FP-клипы/процедурная доводка;
  камера/оружие не наследуют наклон ног; корень — по земле, без «плавания» на ступенях/уклонах
  (сверка с капсулой/полом), приседание — через crouch-позу/высоту капсулы.
- **Рендер — в основном мире, без дублирования:** тело-ноги рисуются существующим
  skinned-пайплайном (`world.wgsl`/материалы/батчи) с **обычным depth-тестом мира** (стены/пол
  корректно перекрывают ноги; это не HUD-overlay-слой рук), получают **CSM-тени как приёмник**,
  ambient/небо/`environment.ltx`, туман/дождь/мокрые/молнии — как обычная геометрия мира
  (требование «окружение/тени» выше). Скрытые части не рисуются и не скиннятся. Тень от игрока:
  опционально в существующем shadow-пассе тем же пайплайном (полный скиннинг-прокси или нижняя
  часть) — без второй карты теней/нового пасса; по умолчанию v1 — receiver (каст — по замеру).
- **Нулевая цена / FPS:** нет активного тела (`hud_body=0`, вид не от первого лица, cutscene) —
  0 draw/0 скиннинга, кадр бит-в-бит. При включённом теле — 1–3 draw call'а по материалам,
  скиннинг только видимых вершин; замер FPS/CPU/GPU до/после обязателен (если FPS ниже —
  разбор: доп. скиннинг/индексы/тень, а не дублирование рендера); GPU-буферы кэшируются,
  обновляются по позе.
- **Сеть/сейвы/костюмы:** визуал тела — тот же `actor_visual`, что у удалённого игрока/NPC
  (единый образ костюма в мире и у себя); меняется при смене костюма/апгрейда (эффективный
  визуал), сохраняется как состояние экипировки (не поза). В мультиплеере — локальная косметика.
- **Альтернативы:** (A) «скрывать кости головы/рук на полной модели» — просто, но ненадёжно для
  skinned-мешей (общие веса, дыры/артефакты); (B) **рекомендуемый** `BodyRig` + `BodyMask` по
  весам/сабмешам + FP-анимация ног; (C) отдельная FP-модель ног на костюм — дублирование
  контента, только fallback/оверрайд; (D) единый риг тела+рук+оружия (без отдельного HUD-рига) —
  максимум консистентности, но IK/прицел/клиппинг/объём работ, не сейчас.

**Куда ложится в UI/настройки.** 2D-HUD (`hp/ammo/money/...`) остаётся в `gwe-ui::hud`;
вьюмодель — рендер-проход. Настройки — cvar'ы `gwe.cvars`: `hud_fov`, `hud_shot_aim_mode/factor/
kick_time/kick_fade`, `hud_inertion_scale`, `hud_bob`, `hud_sway`, `hud_offhand_enabled`
(план 40). `zoom_hide_crosshair` → скрытие перекрестия в UI.

**Редактор (SDK).** Аналог Hud Tuner, но в `gwe-sdk` (ImGui-оверлей, план 31): режимы Base/Aim/
GL/AimCorrect/AimAltCorrect/ItemPos/ItemRot/FirePoint/FirePoint2/ShellPoint/Anchor,
переключатель слота (main/offhand) и класса, ползунки с шагом `0.0005`, «скопировать как
LTX-ключи» (`![секция]`-патч), «сохранить в пользовательский профиль», пауза, отладочная
визуализация точек/костей (`draw_fp`, `draw_fd`, `draw_sp`, `draw_bones`, `draw_center` —
как в `CHudTuner`). В релизной сборке — только чтение профилей.

**Хуки/аддоны.** `on_hud_attach(item, slot)`, `on_hud_detach`, `on_hud_anim(slot_name)`,
`on_hud_pose(state)`; аддон может регистрировать `HudProfile`/`HudAnimSlot`/`HudSlotDef` и
добавлять `AttachDelta` к своим моделям, но **не** подменять риг целиком (это и есть лекарство
от «двух худов»). Регистры — `gwe.registry.hud.*`.

**Сейвы/сеть.** Профили — данные, в сейв не идут. В сейве: `hud { active_item, offhand_item,
anchor, anim_state }` (секция `HUD` в 44A уже есть). Сеть: `active_item/offhand_item`
реплицируются (что в руках видно другим), позиция/анимации рук — локальная косметика
(предсказывается клиентом).

**Альтернативы и почему не они.**

| Вариант | Плюсы | Минусы | Вердикт |
|---|---|---|---|
| **A. Один риг + слои профилей (class→slot→item)** | нет дублирования кода/скиннинга; один проход; дешёвый; расширяемо; прямо отвечает на задачу «раздельно выравнивать классы» | нужна дисциплина профилей и кэш эффективных оффсетов | **рекомендуется** |
| B. Два рига (main/offhand), как в xray | буквальное совпадение с xray; легко переносить контент | два одинаковых скиннинга/прохода, дублирование логики, конфликты за кости (`l_clavicle`), и **не решает** задачу «разные классы» (её решают только профили) | нет; offhand делать слотом внутри одного рига |
| C. Один риг + два «ручных» слота (LeftHand/RightHand) с разными якорями и профилями | честно моделирует две руки; совместимо с `ancor_0/ancor_1`; без второго прохода | чуть сложнее анимации (в xray руки — один скелет с обеими руками) | **рекомендуется вместе с A** |
| D. Всё в рантайме, без конфигов | удобно в SDK | нельзя в релизе; ломает моддинг | только как SDK-оверлей |

**Этапы (H0…H5).**

| Этап | Содержание | Оценка |
|---|---|---|
| H0 | `HudProfile`/парсер hud-секций, `HudRig` с одним слотом, статичная поза, HUD-камера/проход/FOV, рендер рук+предмета **в основном пайплайне** с окружением/CSM-тенями (receiver) и depth-слоем, без дублирования шейдеров/теневых проходов; замер FPS/CPU/GPU с HUD и без | M |
| H1 | Анимации: `AnimPlayer` (руки+предмет), `anm_*` (show/hide/idle/idle_aim/shots/reload/bore), события клипов, стейт-машина `Hidden/Idle/Showing/Hiding/Bore/Reload/...`, привязка к `CHudItem`-аналогу; сохранение нулевой цены без активной вьюмодели | M–L |
| H2 | Aim/GL/AltAim, статические rest-позы, пинок (`shot_aim_hud_*`), инерция/покачивание, второй зум | M |
| H3 | Offhand (детектор), `HudClassProfile`/`HudSlotProfile`, `AttachDelta` (аддоны в руках), `BoneMask` | M |
| H4 | Редактор в SDK (аналог Hud Tuner), копирование LTX, cvar'ы, профили пользователя | M |
| H5 | Свои руки/костюм (`player_hud_section`-аналог), IK левой руки, additive-слои/эмоции | M |

**Сложность/приоритет.** L (H0–H3 — ядро) / **P0** (без вьюмодели игра не выглядит шутером).
**Риски.** HUD-вьюмодель в `gwe-render`: своя камера/near-plane, depth-слой перед UI-пасом, но
**без** дублирования шейдеров/освещения/теневого прохода (см. требование об окружении) и без
просадки FPS (замер до/после; при снижении — разбор причины);
скелеты/анимации GW рассчитаны на `wpn_hand_01` — маппинг костей по имени обязателен;
производительность (скиннинг рук+предмет каждый кадр — дёшево, но не в world-батче и без аллокаций);
большой объём контента (89 худ-секций) — нужен автоматический отчёт парсера о нераспознанных
ключах; совместимость с `gwe-anim` state-машиной (не смешивать HUD-состояния с состояниями
тела NPC).

### 3.6. Детекторы, артефакты, аномалии, зоны

**Как в xray-16** `[xray]`

| Механизм | Где | Суть |
|---|---|---|
| Базовая зона | `CustomZone.h/.cpp` (`CCustomZone : CSpaceRestrictor, Feel::Touch`) | `EZoneState { eZoneStateIdle, eZoneStateAwaking, eZoneStateBlowout, eZoneStateAccumulate, eZoneStateDisabled, eZoneStateMax }` (`CustomZone.h:81-87`), `EZoneFlags` (blowout wind/light/particles, idle light, secondary hit, `eSpawnBlowoutArtefacts`, `eAffectPickDOF`, …), `m_eHitTypeBlowout`, `m_fSecondaryHitPower`, `m_fHitImpulseScale`, `SwitchZoneState/OnStateSwitch/BlowoutState/AffectObjects/Affect(SZoneObjectInfo*)`, таймеры частиц/света/звука, `SZoneObjectInfo::f_time_affected` |
| Конкретные аномалии | `AnomalousZone` (`alife_anomalous_zone.cpp`), `AmebaZone`, `Mincer`, `TorridZone`, `MosquitoBald`, `GraviZone`, `NoGravityZone`, `RadioactiveZone`, `FryupZone`, `HairsZone`, `TeleWhirlwind`, `ZoneVisual`, `ZoneCampfire`, `zone_effector` | у каждой свои `Affect`/хит/эффекты/звуки; часть экспортирует Lua (`HairsZone_script.cpp`, `MosquitoBald_script.cpp`, `mincer_script.cpp`) |
| Артефакты | `Artefact.h/.cpp` (`CArtefact : CHudItemObject, CPHUpdateObject`) + подклассы (`GraviArtifact`, `BastArtifact`, `BlackGraviArtifact`, `MercuryBall`, `ThornArtifact`, `ZudaArtifact`, `RustyHairArtifact`, `DummyArtifact`, `GalantineArtifact`, `BlackDrops`, `FadedBall`, `ElectricBall`, `Bolt`, `BottleItem`, `Needles`), `artefact_activation.cpp` (`SArtefactActivation`) | `CanTake()`, `ActivateArtefact()`, `UpdateCL`, анимация активации, физика (`CPHUpdateObject`) |
| Детекторы | `CustomDetector.h/.cpp` (`CCustomDetector : CHudItemObject`, `CAfList m_artefacts`, `EDetectorFastModes`, `ToggleDetector/HideDetector/ShowDetector`), `SimpleDetector`, `AdvancedDetector` (`CUIArtefactDetectorAdv`), `EliteDetector` | детектор — предмет в руках/слоте; в xray он висит в offhand-риге (`g_player_hud[1]`), при прицеливании прячется (`WeaponMagazined.cpp:1172-1184`), болт — в `BOLT_SLOT` (`CustomDetector.cpp:57-65`) |
| Артефакты в аутфите | `CustomOutfit.h:52` (`m_artefact_count`), `prop_artefact` (апгрейд слота), `attachable_item.cpp` | число слотов артефактов у костюма, артефакт как прикрепляемый предмет |
| Влияние на состояние | `CActorCondition::GetZoneMaxPower(ALife::EInfluenceType)` / `(EHitType)` (`ActorCondition.h:119-120`), `ALife::EInfluenceType` | типы влияния зон и «макс. мощность» для защиты/визуализации |

**GWE сейчас.** `gwe-configs` читает `ZoneDef` (`configs/zones/*`), `gwe-alife`/`gwe-sim` знают
«зоны» только как данные; `FoliageField`/`WaterField` — поля замедления (`docs/gameplay.md` §11),
к аномалиям не относятся. Нет: зон-аномалий, артефактов, детекторов, эффектов, респавна
артефактов в зонах.

**Рекомендация для GWE**

1. **`ZoneVolume`** — сущность/компонент: `shape: VolumeShape` (box/sphere/cylinder/convex),
   `kind: ZoneKindId` (реестр), `state: ZoneState { Idle, Awake, Blowout, Accumulate, Disabled }`,
   `influence: InfluenceType` (радиация/пси/ожог/электро/хим/теле/гравитация/удар),
   `hit: HitDesc` (тип/мощность/импульс), `timings: ZoneTimings` (awake/blowout/accumulate/idle в
   тиках), `power: f32` (0..1), `artefact_spawn: Option<SpawnTableRef>`,
   `effector: Option<EffectId>`, `sound/particles: AssetRef`.
2. **Тик** — фаза `sim/zones`: сбор объектов через broadphase overlap (`overlap_sphere` уже в
   `gwe-physics`), переходы состояний по таймерам, применение `hit`/влияния к
   `ActorCondition` (§3.1) через `apply_hit`; порядок — по id, детерминированно.
3. **`Artefact`** — предмет с `passive_mods: Vec<StatModifier>` (радиация/защиты/регенерация),
   `active: bool`, `activation: Option<ActivationDef>`, `can_take`; нахождение в зоне/на поясе
   даёт модификаторы через `StatModifierRegistry`; взятие/активация — действия.
4. **`Detector`** — предмет в слоте `detector`/offhand: `DetectorDef { range, kinds, ui,
   beep_rate_fn }`, сканирование — запрос к пространственному индексу артефактов/аномалий;
   HUD-виджет/звук (`beep`), болт (`BOLT_SLOT`) — метаемый предмет, детонирующий аномалию (§3.7).
5. **Реестры:** `ZoneKindRegistry`, `ZoneStateMachineRegistry` (свои зоны-аддоны),
   `ArtefactRegistry`, `DetectorRegistry`, `InfluenceTypeRegistry`.
6. **Рестрикторы** — `RestrictorVolume` с хуками `on_area_enter/on_area_exit` (аналог
   `space_restrictor` + скриптовых колбэков), привязка к смарт-террейнам и квестам.
7. **Сейвы/сеть.** Состояние зон (state, timer, power) и артефактов (позиция/активность/слот) —
   в `World`/`Items`; в сети — события (`zone_blowout`, `artefact_taken`) + состояния зон для
   клиентов (или детерминированный пересчёт).

**Сложность/приоритет.** M / **P1**. **Риски.** Производительность broadphase на 569 смартах и
сотнях зон; детерминизм состояний зон в сети; эффекторы/частицы требуют рендера.

### 3.7. Физические объекты, гранаты, взаимодействие

**Как в xray-16** `[xray]`

| Механизм | Где |
|---|---|
| Физ. предметы | `physic_item.h/.cpp` (`CPhysicItem`), `PhysicsShellHolder`, `PhysicsSkeletonObject`, `PHSkeleton`, `PHSoundPlayer` |
| Гранаты и взрывы | `Grenade.h/.cpp` (`CGrenade`), `RGD5.h`, `F1.h`, `Explosive.h/.cpp` (`CExplosive`), `DelayedActionFuse.cpp`, `ExplosiveRocket`, `Missile`, `RocketLauncher`, `CustomRocket` |
| Ящики/тайники | `InventoryBox.h/.cpp` (`CInventoryBox`), `MPPlayersBag` |
| Разрушаемые объекты | `BreakableObject.h/.cpp`, `DestroyablePhysicsObject`, `PHDestroyable`, `PHDestroyableNotificate`, `CarDamageParticles` |
| Двери | `doors.h`, `doors_actor.cpp`, `doors_door.cpp`, `doors_manager.cpp` |
| Лестницы/укрытия | `ClimableObject.h/.cpp`, `smart_cover_object.h/.cpp` |
| Стационарные орудия | `WeaponStatMgun.h/.cpp`, `holder_custom.h/.cpp`, `ActorMountedWeapon.cpp` |
| Свет/лампы/прожекторы | `HangingLamp`, `searchlight`, `Torch.h/.cpp` (`CFlashlight`), `torch_script.cpp` |
| Болт | `Bolt.h/.cpp` (`CBolt`), слот `BOLT_SLOT` |
| Lua | `PhysicObject_script.cpp`, `holder_custom_script.cpp`, `smart_cover_object_script.cpp` |

**GWE сейчас.** Статические объекты `level.spawn` (`gwe-app/statics.rs`), `WorldItem` + подбор
(`items_app.rs`), `gwe-physics` (Rapier: dynamic body/box/sphere/capsule/trimesh в контракте
`BodyDesc`), но в `WorldSim` только кинематические капсулы и статический тримеш
(`docs/gameplay.md` §12). Нет гранат, взрывов, дверей, лестниц, ящиков, стационарных орудий,
болта.

**Рекомендация.** `Throwable` (граната/болт): динамическое тело + `Fuse`/`Impact` → `Explode`
(`apply_hit` по радиусу + импульс + частицы/звук); `ExplosionRegistry` (профили взрыва);
`InventoryBox` как контейнер (3.2); `Door { state: Open/Closed/Locked, anim, collider }` с
действием `use`; `UsableRegistry` (двери/рычаги/ящики/оружия на станке); болт — предмет с
`Throwable { activates_zones: true }`; стационарные орудия — `MountedWeapon` (привязка камеры
и ввода, `InputSink`). **Сложность/приоритет.** M / **P1** (гранаты — ближе к P0 для боя).
**Риски.** Динамические тела в `WorldSim` (сейчас их нет — контракт физики расширять),
детерминизм взрывов, синхронизация в сети.

### 3.8. Торговля

**Как в xray-16** `[xray]`

| Механизм | Где | Суть |
|---|---|---|
| Сделка | `trade.h` (`CTrade`, `SInventoryOwner`, `TransferItem(item, buying, free)`, `GetItemPrice(item, buying, free)`) | покупка/продажа/передача предметов |
| Коэффициенты | `trade_factors.h` (`CTradeFactors(friend_factor, enemy_factor)`) | цена зависит от отношения (друг/враг) |
| Параметры | `trade_parameters.h/.cpp` (`CTradeParameters`), `trade_factor_parameters.h`, `trade_bool_parameters.h`, `trade_action_parameters.h` | buy/sell, флаги, факторы по типам |
| Ассортимент | `purchase_list.h/.cpp` (`CPurchaseList::process(owner, name, count, probability)`, `deficit`) | закупка NPC по списку с вероятностью и дефицитом |
| Деньги | `player_account.h/.cpp`, `account_manager.cpp` | кошелёк игрока/NPC |
| Цена по состоянию | `CInventoryItem::Cost()`, `m_condition` | износ влияет на цену |
| Lua | `script_game_object_trader.cpp`, `script_game_object_script_trader.cpp` | `buy`, `sell`, `get_price`, `trader_*` |

**GWE сейчас.** `gwe-items::trade` — `TradeDb` (70 торговцев, 6596 позиций, 120 724 вайтлиста),
`TradeMarket` (`quote/buy/buy_with_limit/sell/sell_with_condition/restock/stock/set_stock/
max_weight/register_trader`), `DiscountDef`, `gwe.trade.*`, 34-я волна.

**Рекомендация.** (1) Цена = `base * factor(relation/goodwill) * factor(rank) * factor(condition)
* factor(quantity)` — вынести в `TradeFactorRegistry` (данные + хук `on_trade_price`, уже
назван в плане 45 §4.1/§4.3); (2) лимиты торговца: деньги, вес, количество; (3) инстансы
предметов (§3.2) — цена с учётом апгрейдов/аддонов/состояния (вес/цена аддонов — §3.4);
(4) сервисы техника: `RepairService` (`repair_type` из конфига GW, стоимость по состоянию),
`InstallUpgrade` (апгрейд-дерево, §3.3), `DetachUpgrade`; (5) ассортимент по времени/рангу/
квестам; (6) события `on_trade_buy/sell`; (7) UI торговли (`gwe-ui`). **Сложность/приоритет.**
M / **P1**. **Риски.** Формулы цен GW в конфигах неочевидны (скидки/коэффициенты) — нужны
тесты на эталонных парах; переход на инстансы ломает текущие `gwe.trade.*` тесты — сохранить
совместимый слой.

### 3.9. Диалоги и инфопорции

**Как в xray-16** `[xray]`

| Механизм | Где | Суть |
|---|---|---|
| Диалог | `PhraseDialog.h/.cpp` (`CPhraseDialog`), `Phrase.h/.cpp` (`CPhrase`), `PhraseDialogDefs.h` | граф фраз, `to`-переходы, приоритеты |
| Условия/действия | `PhraseScript.h/.cpp` (`CPhraseScript`) | прекондиции, скриптовые условия/действия фразы |
| Менеджеры | `PhraseDialogManager.cpp` (`CPhraseDialogManager`), `AI_PhraseDialogManager.cpp` (`CAI_PhraseDialogManager`) | активный диалог у NPC, фразы-реплики, `actor_communication.cpp` |
| Инфопорции | `InfoPortion.h/.cpp` (`CInfoPortion`), `InfoDocument.h/.cpp` (`CInfoDocument`) | `has_info`/`give_info`/`disable_info` — persistent-флаги мира |
| Профили | `profile_store.cpp` (`CProfileStore`), `profile_data_types.h`, `character_desc*.xml` | профиль NPC: диалоги, отношения, стартовое снаряжение |
| Данные | `configs/gameplay/dialogs*.xml`, `character_dialogs*.xml` | `dialog`/`phrase`/`precondition`/`action`/`has_info` |
| Lua | `PhraseDialog_script.cpp` (`dialog_manager`), `xr_dialogs.script`, `dialogs.script` (GW) | запуск диалогов из логики |

**GWE сейчас.** `gwe-dialogs` — `DialogDb` (87 XML, 841 диалог, 4445 фраз, 0 ошибок / 78
предупреждений), `DialogCondition`/`DialogAction`, `DialogSession` (граф, доступность,
`to`-переходы, детерминированный лог), `DialogHost`/`ScriptedHost`, `gwe.dialogs.*`
(предикаты/действия с лимитом 128), `dialog_app.rs` + `gwe-ui::dialog`.

**Рекомендация.** (1) Инфопорции — `InfoPortionRegistry` + persistent-состояние (`InfoSet`) в
мире и в `gwe-save`; `has_info/give_info/disable_info` → Lua + события; (2) действия диалога
→ реальные эффекты (`give_item`, `take_item`, `add_money`, `start_quest`, `set_relation`,
`unlock_article`, `open_trade`) через `EffectRegistry` (§3.10); (3) предикаты —
`DialogPredicateRegistry` (расширяемо аддонами/квестами), вместо жёсткого списка; (4) связь
с озвучкой (§3.16) и камерой (опционально); (5) хуки `on_dialog_open/on_phrase_chosen/
on_dialog_close`. **Сложность/приоритет.** M / **P1**. **Риски.** Семантика X-Ray-условий
(`has_info`/`pda_has_news`/… ) неполная — 78 warnings в парсере; действия должны быть
идемпотентны и сохраняться.

### 3.10. Задания, квесты, стори-логика, триггеры

**Как в xray-16** `[xray]` + `[GW-скрипт]`

| Механизм | Где | Суть |
|---|---|---|
| Задача | `GameTask.h/.cpp` (`SGameTaskObjective`, `CGameTask`), `GameTaskDefs.h` | `ETaskState`, `ETaskType` (сюжетные/дополнительные), `m_Title/m_Description`, `m_ReceiveTime/m_FinishTime/m_TimeToComplete`, `m_Objectives`, `SetTaskState`, `UpdateState` |
| Менеджер | `GametaskManager.h/.cpp` (`CGameTaskManager`) | `GetTaskCount(state, type)`, `GetTaskIndex`, выдача/завершение/провал, привязка к карте |
| Цели и награды | `GameTask_script.cpp` | `add_complete_info/func`, `add_on_complete_info/func`, `add_fail_info/func`, `set_map_location/set_map_object_id/set_map_hint/change_map_location/create_map_location/remove_map_locations`, `set_article_id/set_article_key`, `set_icon_name`, `set_type` |
| Стори-логика | `xr_logic.script`, `xr_conditions.script`, `xr_effects.script`, `xr_actions.script`, `xr_info.script`, `xr_state.script` (GW) | схемы секций/логика NPC и объектов, предикаты и эффекты (в GW — 99 КБ + 151 КБ) |
| Квесты GW | `gw_tasks.script` (208 КБ), `xr_reach_task.script`, `xr_meet.script`, `xr_gulag.script`, `xr_help_wounded.script`, `xr_gather_items.script`, `xr_box.script`, `state_mgr_pri_a15.script`, `state_mgr_scenario.script` | задания, цели, сценарии, таймеры |
| События/триггеры | `xr_motivator.script`, `xr_effects.script`, `space_restrictor` + колбэки, `GameObject` callbacks (`RegisterScriptCallback`) | вход в зону, смерть NPC, взятие предмета, диалог |

**GWE сейчас.** Системы квестов нет (только Lua-таблицы модулей). План 45 §4.4 намечает
`QuestRegistry`/`TaskObjectiveRegistry`/`QuestRewardRegistry`/`TaskFunctorRegistry`.

**Рекомендация для GWE**

1. **Данные.** `QuestDef { id, title: TextId, description: TextId, kind: Story|Additional,
   objectives: Vec<ObjectiveDef>, on_complete: Vec<EffectRef>, on_fail: Vec<EffectRef>,
   time_limit: Option<u64>, article: Option<ArticleId>, map_spots: Vec<MapSpotDef>,
   prerequisites: Vec<ConditionRef> }`; `ObjectiveDef { kind: ObjectiveKindId (Reach|Kill|Fetch|
   Use|Talk|Smarts|Custom), target: TargetRef, count, map_hint: Option<TextId>, conditions,
   on_complete: Vec<EffectRef> }`; `EffectRef`/`ConditionRef` — ссылки на `EffectRegistry`/
   `ConditionRegistry` (открытые, данные + Lua-функции + нативные).
2. **Состояние.** `QuestLog` (активные/завершённые/проваленные, прогресс целей, таймеры) —
   в мире и в `GWESAVE` (секция `Quests`), детерминированно по тикам.
3. **События.** `QuestSystem` подписан на типизированные события мира (`entity_killed`,
   `item_taken`, `item_used`, `area_enter/exit`, `dialog_done`, `npc_talked`, `trade_done`,
   `time_passed`) и двигает цели; хуки `on_quest_given/objective_progressed/completed/failed`.
4. **Триггеры.** `TriggerVolume`/`AreaRegistry` (план 45 §4.5) — вход/выход/использование,
   `StoryObjectRegistry` (стори-ид объектов, §3.13).
5. **UI.** Журнал заданий (PDA-вкладка, §3.11), маркеры на карте, уведомления
   (`HudModel.popups` уже есть), подсказки цели.
6. **Lua.** `gwe.quests.give(id)`, `status(id)`, `complete(id)`, `fail(id)`, `progress(...)`,
   `gwe.quests.register(def)` (аддоны), события `quest_given/completed/failed`.
7. **Совместимость с GW-контентом.** `gw_tasks.script` и `xr_effects`/`xr_conditions` не
   переносим; но `EffectRegistry`/`ConditionRegistry` делаем **именованными** (id-строка),
   чтобы импортировать семантику `xr_effects`/`xr_conditions` скриптовым адаптером (как
   `LegacyAddonAdapter` для аттачей).

**Сложность/приоритет.** L / **P1**. **Риски.** Объём: 208 КБ `gw_tasks.script` — это сотни
квестов; нельзя обещать паритет «в один заход»; нужна подсистема эффектов/условий до квестов;
конфликт имён инфопорций/стори-ид с аддонами — неймспейсы `addon.<id>.*`.

### 3.11. PDA: карта, контакты, рейтинг, энциклопедия, статистика, достижения

**Как в xray-16** `[xray]` + `[GW-скрипт]`

| Механизм | Где | Суть |
|---|---|---|
| PDA-предмет | `PDA.h/.cpp` (`CPda : CInventoryItemObject, Feel::Touch`) | `m_active_contacts`, `UpdateActiveContacts`, `ActiveContactsNum`, `ActivePDAContacts`, `AureliusContacts(alive, enemies)` |
| Карта | `map_manager.cpp`, `map_location.cpp` (`CMapLocation`, `ELocationFlags`), `map_spot.cpp` (`CMapSpot`, `CMapSpotPointer`), `map_script.cpp`, `LevelFogOfWar`, `UIZoneMap`, `level_map_locations.cpp` | точки на карте (актор, NPC, задачи, торговцы, трупы, тайники), маршруты, туман войны |
| Энциклопедия | `encyclopedia_article.h/.cpp` (`CEncyclopediaArticle`), `encyclopedia_article_defs.h` | статьи, `article_id`/`article_key`, открытие по инфопорции/квесту |
| Новости | `game_news.cpp` (`CGameNews`), `zone_surge_news.script` (GW) | новости PDA, привязанные к событиям |
| Статистика | `actor_statistic_mgr.h/.cpp` (`CActorStatisticMgr`), `actor_statistic_defs.h`, `xr_statistic.script` | счётчики (убийства, найденные предметы, …) с сохранением |
| Ранг/репутация | `character_rank.h`, `character_reputation.h`, `relation_registry.h` (`GetRankRelation`, `GetReputationRelation`) | ранг/репутация влияют на отношение |
| Достижения | `gw_achievements_*.script` (5 файлов: `defs`, `main`, `sources`, `store`, `ui`), `dxr_achievements.script` | `[GW-скрипт]`: условия, счётчики, хранилище, UI |
| Радио | `trx_radio.script`, `ui_pda_radio_tab.script`, `axr_radio_in_heli.script` | `[GW-скрипт]` радиостанция в PDA |
| Слои карты | `features/pda_map_layers.md` (наземный/подземный слой + PDA Map Editor) | `[xray]`+`[GW-скрипт]` |

**GWE сейчас.** Нет PDA, нет карты, нет статей/статистики/достижений; `gwe-ui` даёт
декларативные экраны, `gwe.cvars` — настройки; `gwe-alife` — смарты/отряды (для контактов
данных хватает).

**Рекомендация.** Собрать PDA как набор подсистем с реестрами (план 45 §4.1 прямо называет
`PdaTabRegistry: ListRegistry<T>`):

1. **Карта**: `MapLayer` (наземный/подземный/свои), `MapSpot { kind, target: EntityId/QuestId,
   label: TextId, icon, discovered: bool, priority }`, `FogOfWar` (маска/полигоны),
   `MapMarkerRegistry`; координаты — из позиций ECS/уровня; `discovered` — по событиям
   (`area_enter`, `quest`, `dialog`, `trade`).
2. **Контакты**: живые NPC/отряды в радиусе (из ALife/онлайн-пузыря), отношение (3.12),
   статус (жив/ранен/враг) — вычислимое, не хранимое.
3. **Энциклопедия**: `ArticleDef { id, title: TextId, text: TextId, icon, group }` +
   `ArticleRegistry`; открытие — `give_info`/квест/подбор предмета; состояние в сейве.
4. **Статистика**: `StatRegistry` (ключи + инкремент/максимум) + счётчики мира; `ProfileStat`
   (в профиле игрока, вне сейва).
5. **Достижения**: `AchievementRegistry` (условия/счётчики/категории/источники событий),
   хранилище в профиле/сейве, хуки `on_achievement_unlocked`; в GW это скрипт — в GWE лучше
   движковая подсистема + данные, чтобы работало в любой сборке.
6. **Новости**: `NewsItem { id, text: TextId, when, source, read: bool }` — по событиям.
7. **Радио**: канал как UI-вкладка + плейлист (`AudioBank`/`gwe-sound`), опция вкл/выкл.
8. **UI**: вкладки через `PdaTabRegistry` (`ListRegistry`), экран на `gwe-ui`.
9. **Хуки/Lua**: `gwe.pda.*` (`open_tab`, `add_spot`, `discover_article`, `stat_add`,
   `news_push`), события `pda_open`, `map_spot_discovered`, `article_unlocked`.

**Сложность/приоритет.** L / **P1** (карта и журнал заданий — раньше энциклопедии/достижений).
**Риски.** Карта требует проекции координат уровня/слоёв (см. `pda_map_layers.md`); объём UI;
не дублировать данные: маркеры/контакты — вычисляемые, а не хранимые в сейве.

### 3.12. Фракции, отношения, войны

**Как в xray-16** `[xray]`

| Механизм | Где | Суть |
|---|---|---|
| Фракции | `character_community.h/.cpp` (`CHARACTER_COMMUNITY`, `COMMUNITY_DATA { id, index, name }`, `CIni_IdToIndex`), `monster_community.h/.cpp` | список фракций из конфига, принадлежность NPC |
| Отношения | `relation_registry.h/.cpp` (`RELATION_REGISTRY`) | `GetRelationType/SetRelationType`, `GetAttitude`, `GetGoodwill/SetGoodwill/ForceSetGoodwill/ChangeGoodwill`, `GetCommunityGoodwill/SetCommunityGoodwill/ChangeCommunityGoodwill`, `GetCommunityRelation/GetDefaultCommunityRelation/SetCommunityRelation`, `GetRankRelation`, `GetReputationRelation`, `ClearRelations`, `ClearRelationsOfRemoved`, `ResetRelationsToDefault` |
| События отношений | `relation_registry_actions.cpp`, `relation_registry_fights.cpp`, `ERelationAction` (`FIGHT_HELP_HUMAN`, `FIGHT_HELP_MONSTER`, …), `Action(from, to, action, hit_type, health_lost)`, `FIGHT_DATA` | помощь в драке, удар, убийство меняют отношение |
| Ранг/репутация | `character_rank.h/.cpp`, `character_reputation.h/.cpp` | значения ранга/репутации персонажа |
| Данные | `configs/game_relations.ltx` (`GAME_RELATIONS_SECT`), `configs/misc/factions*` | матрица отношений фракций по умолчанию |
| GW | `sim_tables_faction_names.script` (595 КБ), `ui_pda_factions_tab.script`, `ui_mm_faction_select.script`, `gw_faction_editor/` + `configs/faction_editor_config.ltx`, `warfare_presets/` | `[GW-скрипт]` редактор фракций, войны, пресеты |
| События GWP | `relation_on_before_action` (упомянуто в `relation_registry.h:86-87`) | точка перехвата для плагинов |

**GWE сейчас.** Отношений нет; `gwe-classes`/`gwe-configs` дают классы и конфиги; в
`gwe-alife` 48 фракций из `squad_descr.ltx` (по `docs/gameplay.md` §4). `sim_tables_faction_names`
— скрипт GW, не движок.

**Рекомендация.** `CommunityRegistry` (из `game_relations.ltx`/фракционных конфигов);
`RelationState { personal: Map<(CharId,CharId), Goodwill>, community: Map<(CommunityId,
CommunityId), Goodwill>, community_to_char: Map<(CommunityId, CharId), Goodwill>,
rank: Map<CharId, i32>, reputation: Map<CharId, i32> }`; `relation(a, b) -> RelationType
{Friend, Neutral, Enemy}` (порог по goodwill); `RelationAction` (`HelpInFight`, `Hit`,
`Kill`, `Steal`, …) → изменение + хук `on_relation_action` (можно отменить); влияние на:
AI-восприятие (кто враг — `enemy_manager`/`danger`), торговлю (факторы), диалоги (условия),
ALife-сквады (враги/союзники, `sim_squad`), квесты. Сейвы: `Relations` секция; сеть:
изменения — события, матрица фракций — данные. **Сложность/приоритет.** M / **P1**.
**Риски.** Матрица фракций GW большая (595 КБ таблиц) — импорт в данные, а не в код;
производительность: персонализированные отношения — разреженная карта, чистить при удалении
NPC (`ClearRelationsOfRemoved`).

### 3.13. ALife: онлайн/оффлайн, сквады, смарт-террейны, спавн, стори-ид, рестрикторы

**Как в xray-16** `[xray]`

| Механизм | Где | Суть |
|---|---|---|
| Симулятор | `alife_simulator.h/.cpp` (`CALifeSimulator`), `alife_update_manager.cpp` (`CALifeUpdateManager`), `alife_time_manager.cpp` (`CALifeTimeManager`) | офлайн-симуляция, игровое время |
| Онлайн/оффлайн | `alife_switch_manager.h/.cpp` (`CALifeSwitchManager`, `switch_online/offline`, `m_switch_distance`) | переключение объектов между онлайн-уровнем и офлайн-симулятором |
| Выброс/переспавн | `alife_surge_manager.cpp` (`CALifeSurgeManager`), `alife_time_skip.cpp` | выброс, миграция/переспавн объектов |
| Спавн | `alife_spawn_registry*.cpp` (`CALifeSpawnRegistry`, `alife_spawn_registry_header.cpp`), `xrServer_process_spawn.cpp`, `Level_network_spawn.cpp` | `all.spawn`/`level.spawn`, спавн/деспавн, `CSE_ALife*` |
| Граф/регистры | `alife_graph_registry.cpp`, `alife_object_registry.cpp`, `alife_level_registry.h`, `alife_group_registry.cpp`, `alife_story_registry.h` (`CALifeStoryRegistry`), `alife_schedule_registry.h` (`CALifeScheduleRegistry`) | граф уровней, объекты, группы, story-id, расписания |
| Смарты | `alife_smart_terrain_registry.h/.cpp`, `alife_smart_terrain_task.cpp` (`CALifeSmartTerrainTask`), `alife_online_offline_group.cpp` | смарт-террейны, задачи, онлайн/оффлайн-группы |
| Отряды | `alife_group_abstract.cpp`, `alife_combat_manager.cpp`, `alife_communication_manager.cpp`, `alife_interaction_manager.cpp`, `squad_hierarchy_holder.cpp`, `agent_*_manager.cpp` (движки поведения сквадов: corpse/enemy/explosive/location/member/memory) | бои/коммуникации/взаимодействия сквадов, менеджеры агентов |
| Торговцы/мозги | `alife_trader.cpp`, `alife_trader_abstract.cpp`, `alife_human_brain_save.h`, `alife_human_object_handler.cpp`, `alife_monster_brain*.cpp` | офлайн-торговля, сохранение мозгов, инвентарь |
| Скрипты GW | `sim_smart.script`, `smart_terrain.script`, `sim_squad.script`, `sim_squad_scripted.script`, `gulag_general.script`, `xr_gulag.script`, `surge_manager.script`, `sim_tables_*`, `move_mgr.script`, `xr_reach_task.script` | смарты, сквады, гулаги, выбросы, задачи |

**GWE сейчас** (по `docs/gameplay.md` §4, план 45 §4.5): вариант **A** — упрощённый ALife
уровня: `AlifeWorld` (`Occupying` → `Idle` → `Moving` по графу `spawns/all.spawn`, 5999 вершин,
14 833 ребра, 35 уровней), `SmartTerrain` (конфиги), `SquadTemplate` (1408 шаблонов
`squad_descr.ltx`, 48 фракций), `SimBoard` (назначение террейна `trade/rest/outpost/generic`,
джобы `idle/guard/patrol/sleep/trade`, `dwell_factor`), `GameGraph` (Dijkstra), `spawn`
(22 081 объект `all.spawn`, 569 `smart_terrain`, 575 `smart/*.ltx`), онлайн-пузырь
`ONLINE_RADIUS_M = 120` (`alife_bridge.rs`), `gwe.alife.*`, секция снапшота 4 `Alife`.
Нет: story-id, jobs-провайдеров, переключения онлайн/оффлайн с сохранением состояния,
выброса (surge), расписаний, переходов уровней, связи с квестами.

**Рекомендация для GWE**

1. **`StoryObjectRegistry`** — story-id ↔ сущность (объект/отряд/NPC/предмет), используется
   квестами и логикой (`get_object_by_story_id`); сохраняется в `Alife`.
2. **Jobs смартов.** `JobTypeRegistry` + `JobProviderRegistry` (план 45 §4.5): смарт
   генерирует задачи (патруль/охрана/сон/торговля/…) с параметрами из `smart/*.ltx`;
   отряд выбирает ближайший подходящий смарт; задачи сохраняются.
3. **Онлайн/оффлайн.** `switch_online(id)`/`switch_offline(id)`: при уходе в офлайн —
   сохранить состояние (позиция на графе, инвентарь/вооружение, здоровье, задачи, story-id);
   при возврате — восстановить (спавн по шаблону + состояние). Онлайн-агент получает
   `AgentBrain`/схемы (§3.14).
4. **Выброс (surge).** `SurgeManager` + событие `surge_started/surge_ended` (в GW —
   `surge_manager.script`): миграция/переспавн, влияние на зоны/артефакты; вынести в
   реестр/данные, чтобы работало без скрипта.
5. **Время/расписания.** `AlifeTime` (игровое время, множитель, сутки) + `ScheduleRegistry`
   (активность NPC/отрядов по времени суток).
6. **Переходы уровней.** `LevelLinkRegistry` (план 45 §4.5): точки перехода, прибытие,
   перенос инвентаря/актора, `level_changer`-аналог.
7. **Рестрикторы/зоны** — как объёмы (§3.6) с хуками входа/выхода.
8. **Детерминизм/сейвы/сеть**: ALife-состояние уже в секции 4; для сети — только
   наблюдаемые события (спавн/деспавн/выброс) и состояния онлайн-агентов.

**Сложность/приоритет.** L / **P1** (онлайн/оффлайн с состоянием и jobs — нужны для живого
мира; story-id — раньше квестов). **Риски.** Объём данных `all.spawn`/`smart/*.ltx` и
производительность; «вариант A» сознательно упрощён — расширение до полноценного ALife
потребует решения владельца о глубине (см. §4.3).

### 3.14. AI-схемы и поведение NPC/монстров

**Как в xray-16** `[xray]` + `[GW-скрипт]`

| Механизм | Где | Суть |
|---|---|---|
| Планировщики действий | `action_planner.h/.cpp`, `action_planner_action.h`, `property_evaluator.h`, `action_management_config.h`, `stalker_planner.cpp`, `stalker_property_evaluators.cpp` | иерархические планировщики (решения → действия → оценки свойств), аналог GOAP-подхода |
| Боевые/опасности | `stalker_combat_planner/actions`, `stalker_danger_planner`, `stalker_danger_in_direction_*`, `stalker_danger_by_sound_*`, `stalker_danger_grenade_*`, `stalker_danger_unknown_*`, `stalker_danger_property_evaluators`, `stalker_death_planner/actions`, `stalker_search_planner/actions`, `stalker_kill_wounded_*`, `stalker_get_distance_*`, `stalker_low_cover_*`, `danger_manager`, `danger_object*`, `danger_location*`, `danger_cover_location*`, `danger_explosive*` | угрозы, укрытия, добивание раненых, поиск |
| Восприятие/память | `memory_manager`, `visual_memory_manager`, `sound_memory_manager`, `hit_memory_manager`, `enemy_manager`, `vision_client`, `sound_perception`, `Actor_Feel`, `GlobalFeelTouch` | зрение/слух/память/враги |
| Движение | `stalker_movement_manager_base/smart_cover`, `stalker_movement_params`, `movement_manager*.cpp`, `patrol_path_manager`, `detail_path_manager`, `level_path_manager`, `game_path_manager`, `moving_objects*`, `dynamic_obstacles_avoider`, `static_obstacles_avoider`, `space_restriction*` | пути, патрули, обход препятствий, рестрикторы |
| Укрытия | `cover_manager`, `cover_evaluators`, `cover_point`, `smart_cover*` (`smart_cover_object`, `smart_cover_loophole`, `smart_cover_animation_planner/selector`, `smart_cover_transition`, `smart_cover_default_behaviour_planner`, `stalker_movement_manager_smart_cover`) | обычные и «умные» укрытия с точками обзора |
| Прицеливание | `sight_manager`, `sight_control_action`, `sight_action`, `aimers_weapon`, `aimers_bone`, `aimers_base` | куда и как смотрит/целится NPC |
| Обращение с предметами | `object_handler`, `object_handler_planner*`, `object_handler_planner_weapon/missile`, `object_actions`, `object_property_evaluators`, `item_manager` | взять/убрать/использовать оружие, аптечку, детектор |
| Отряды/сквады | `agent_manager*` (`agent_corpse_manager`, `agent_enemy_manager`, `agent_explosive_manager`, `agent_location_manager`, `agent_member_manager`, `agent_memory_manager`), `alife_combat_manager`, `alife_communication_manager`, `alife_interaction_manager` | групповое поведение, роли, приказы |
| Монстры | `CustomMonster`, `CustomMonster_VCPU`, `ai_monster_space.h`, `rat_state_manager`, `rat_states`, `steering_behaviour*` | конечные автоматы монстров, стаи, флокинг |
| Скриптовые схемы GW | 46 файлов `xr_*`: `walker`, `camper`, `patrol`, `sleeper`, `meet`, `remark`, `animpoint`, `smartcover`, `combat`, `combat_camper`, `combat_ignore`, `combat_zombied`, `combat_monolith`, `danger`, `wounded`, `help_wounded`, `corpse_detection`, `gather_items`, `box`, `reach_task`, `gulag`, `sound`, `detector`, `zones`, `eat_medkit`, `state`, `statistic`, `abuse`, `death`, `hit`, `hear`, `cover`, `campfire_point`; движок схем — `xr_logic.script`, `xr_danger.script`, `move_mgr.script`, `state_mgr*.script` (`state_mgr`, `state_mgr_animation`, `state_mgr_animstate`, `state_mgr_bodystate`, `state_mgr_direction`, `state_mgr_goap`, `state_mgr_mental`, `state_mgr_movement`, `state_mgr_native`, `state_mgr_pri_a15`, `state_mgr_scenario`, `state_mgr_smartcover`, `state_mgr_weapon`) | `[GW-скрипт]` — секции `[logic]`/`[smart_terrain]`/`[spawn]` + предикаты/эффекты; «стейт-машины» GW |

**GWE сейчас.** `gwe-ai::scheme` — 8 семейств (`walker`, `camper`, `patrol`, `sleeper`, `combat`,
`meet`, `follow`, `mob_home`), селекторы (`DistanceLe/Ge`, `HpPctBelow`, `DamagedRecent`,
`HeardRecent`, `EnemySeen`, `TimerElapsed`, `Always`), `LogicDb` (правила переключения, LTX),
`SchemeRuntime`; `gwe-goap` (`WorldState` 256 булевых + 16 чисел, `Domain`, `Planner` с
time-slice, `GoalSelector`, домен `sim::npc`: идти/драться/лечиться/перезарядка/сближение);
`gwe-ai::AgentBrain`, LOD-тиры `Full/Reduced/Offline`; `gwe-sim/combat.rs` — восприятие
«срезом» (`COMBAT_SENSE_STRIDE = 10`, LOS-бюджет), паника, оповещение отряда; `gwe-nav` A*;
`gwe-app/npc.rs` (декоративные NPC), `sim_view.rs`. Нет: памяти/опасностей, smart covers,
монстров, интеракций (помощь раненым, обыск трупов, сбор предметов), прицеливания, обхода
динамических препятствий, `animpoint`/`remark`/`gulag`, `xr_logic`-совместимых секций,
`state_mgr`-аналога (анимационные состояния NPC как данные).

**Рекомендация для GWE**

1. **Схемы.** Расширить `SchemeRegistry` (план 45 §4.6): добавить семейства `animpoint`,
   `remark`, `wounded`, `help_wounded`, `corpse_detection`, `gather_items`, `box`, `gulag`,
   `danger`, `combat_ignore`, `zombied`, `campfire`; параметры — из секций GW (`[walker@...]`,
   `[smart_terrain]`, `[logic]`), `LogicDb` уже читает LTX.
2. **Восприятие/память/опасности.** `SightRegistry`/`PerceptionRegistry`, `MemoryRegistry`
   (видел/слышал/получил удар — с временем и позицией), `DangerManager` (объект/направление/
   звук/граната/неизвестно), `enemy_filter`-хук (кто враг — из отношений §3.12).
3. **Движение.** Патрули/пути (`patrol_path_manager`-аналог), обход препятствий (static/
   dynamic), укрытия (`CoverPoint`, `CoverEvaluator`, smart covers с точками обзора и
   переходами), прицеливание (`SightTarget`).
4. **Монстры.** `MonsterBrain` (FSM/GOAP по типу), стаи (`SteeringBehaviour`: cohesion/
   separation/alignment — в xray есть, у GWE пока нет), `rat_state_*`-аналог.
5. **Интеракции.** `Interaction` (взять/обыскать/помочь/собрать/открыть) как действия GOAP-
   домена + анимации (§3.15) + звук (§3.16).
6. **`state_mgr`-аналог.** Анимационные/боевые состояния NPC (`bodystate`, `animstate`,
   `weapon`, `mental`, `movement`) — данные + переходы по событиям; `SchemeHookPoint`
   (`on_enter/on_leave/on_tick`) для аддонов.
7. **Совместимость.** `xr_logic`-адаптер: секции `[logic]`/`[spawn]`/`[smart_terrain]` из
   конфигов GW → `LogicDb`; предикаты `xr_conditions`/`xr_effects` → `ConditionRegistry`/
   `EffectRegistry` (§3.10) по именам.
8. **Производительность.** Всё в бюджетах (`PlanBudget`, `SCHEME_EVAL_STRIDE`,
   `SCHEME_EVENT_BUDGET` уже есть), LOD-тиры; детерминизм (per-agent SplitMix64).

**Сложность/приоритет.** L / **P1** (боевые/опасности/укрытия — после базовых схем и
восприятия). **Риски.** Объём GW-скриптов (46 схем, 20+ `state_mgr`) — не переносить, а
выборочно покрывать; производительность на 1000 агентах (`docs/gameplay.md` §1.3: узкое место —
физика, но схемы/планирование тоже растут).

### 3.15. Анимации, стейт-машины, переходы

**Как в xray-16** `[xray]`

| Механизм | Где | Суть |
|---|---|---|
| Менеджер анимаций NPC | `stalker_animation_manager*.cpp` (`stalker_animation_manager`, `_update`, `_offsets`, `_callbacks`, `_impl`), `stalker_animation_pair`, `stalker_animation_data`, `stalker_animation_state` | выбор/смешивание клипов по состояниям (full body, torso, head, legs) |
| Слои | `stalker_animation_torso.cpp`, `stalker_animation_head.cpp`, `stalker_animation_legs.cpp`, `stalker_animation_global.cpp` | отдельные слои: ноги/торс/голова |
| Скриптовые анимации | `stalker_animation_script.h/.cpp`, `animation_script_callback.cpp` | скрипт задаёт последовательность/условия анимаций |
| Смешивание/экстраполяция | `poses_blending.cpp` (`SPosesBlending`), `pose_extrapolation.cpp` | блендинг поз, предсказание |
| Root motion | `animation_movement_controller.h/.cpp` | перемещение модели по анимации |
| Реакции на удар | `character_hit_animations.h/.cpp`, `character_hit_animations_params.h` | hit-анимации по направлению/кости |
| Смерть | `death_anims.h/.cpp`, `death_anims_predicates.cpp` | выбор анимации смерти по условиям |
| IK | `ik_limb_state`, `IKLimbsController`, `IKFoot`, `ik_foot_collider`, `ik_calculate_data`, `ik_object_shift` | IK ног/конечностей, шаг по рельефу |
| Интерактивные анимации | `interactive_animation.h/.cpp`, `interactive_motion.h/.cpp`, `smart_cover_transition_animation.cpp` | обыск, открытие, взаимодействие с объектами |
| Звук по костям | `moving_bones_snd_player.h/.cpp` | звуки шагов/экипировки от костей |
| Камера-анимации | `cam_anm_tool.h/.cpp`, `PostprocessAnimator` | `cam_anm_*` (тряска/эффекты камеры) |
| HUD-анимации | `player_hud*.cpp`, `HudItem.cpp`, `WeaponMagazined*.cpp` | см. §3.5 |

**GWE сейчас.** `gwe-anim`: `skeleton.rs` (иерархия), `clip.rs` (`AnimationClip`), `pose.rs`
(сэмплирование, кросс-фейд `DEFAULT_FADE_TIME = 0.2 с`, матрицы скиннинга), `batch.rs`
(параллельный батч), `state.rs` (автомат 11 состояний, приоритет, события `Shot`, `Footstep`,
`ReloadDone`, `DeathDone`, `MAX_EVENTS = 4`, `dt` ≤ 0.25 с), `ik.rs` (`solve_two_bone_ik`);
OMF-декодер, `stalker_animation.omf` (990 моций, декодируется нужное); нет root motion,
слоёв, additive, скриптовых анимаций, интерактивных, hit/death, звука по костям, `cam_anm`,
HUD-анимаций (§3.5).

**Рекомендация.** (1) `AnimLayer` (full-body / torso override / head look-at / additive) и
`PoseOverride`; (2) `RootMotion` (для death/hit/интеракций); (3) `AnimationScript` —
скриптовая последовательность (аналог `stalker_animation_script`) с событиями и колбэками;
(4) `HitReaction` (по кости/направлению/силе) и `DeathAnim` (по условиям); (5)
`InteractiveAnimation` (ящик/дверь/обыск/станок) — с привязкой к `Interaction` (§3.14) и
предмету; (6) `BoneSoundPlayer` (шаги/экипировка); (7) `cam_anm`-аналог для камеры/HUD;
(8) события анимаций — единый `AnimEvent { clip, name, time }` → `EventBus`. Всё — в `gwe-anim`,
с батчем и без аллокаций в кадре.

**Сложность/приоритет.** M–L / **P1**. **Риски.** Слои/блендинг усложняют `pose.rs`; root
motion конфликтует с «позиция из ECS» — нужен явный контракт (анимация двигает модель, ECS
подтверждает); совместимость с `state.rs` (11 состояний) — расширять, не ломая тесты.

### 3.16. Звук, радио, озвучка как геймплей

**Как в xray-16** `[xray]` + `[GW-скрипт]`

| Механизм | Где | Суть |
|---|---|---|
| Звуки NPC | `sound_player.h/.cpp` (`CSoundPlayer`), `sound_collection_storage.h/.cpp`, `ai_sounds.cpp` | коллекции звуков по событиям (idle/attack/pain/death/hit/…), приоритеты, кулдауны |
| Восприятие звука | `sound_perception.cpp` (`CSoundPerception`), `sound_memory_manager` | NPC слышат шаги/выстрелы/крики, запоминают |
| Эмбиент уровня | `level_sounds.h/.cpp` (`CLevelSoundManager`), `script_sound*` | звуковые зоны/эмбиент/скриптовые звуки |
| Звук по костям | `moving_bones_snd_player.cpp`, `PHSoundPlayer.cpp` | шаги/экипировка/физика |
| HUD-звуки | `HudSound.h/.cpp`, `hud_sound` в `system.ltx` | звуки HUD-событий (перезарядка, пустой магазин, …) |
| Оружие | `snd_shoot/1/2`, `snd_silncer_shot*`, `snd_reload[_empty]`, `snd_draw/holster`, `snd_empty`, `snd_reload_misfire`, `sound_layers/` (GW) | варианты и слои звука оружия |
| Lua | `script_sound_script.cpp`, `xr_sound.script`, `xr_hear.script`, `xr_zones_sound.script` | проигрывание звуков, слух NPC, звуки зон |
| Радио | `trx_radio.script`, `ui_pda_radio_tab.script`, `axr_radio_in_heli.script` | `[GW-скрипт]` радио |

**GWE сейчас.** `gwe-audio` (контракт), `gwe-audio-cpal` (бэкенд), `gwe-sound`, `audio_app.rs`
(OGG-банк, шаги/выстрелы/эмбиент, 32 голоса, `docs/audio.md`). Нет: звуковых событий как
геймплея (восприятие NPC), коллекций звуков NPC, слоёв оружия, озвучки диалогов, радио,
HUD-звуков.

**Рекомендация.** (1) `SoundEvent { id, pos, loudness, kind: Step|Shot|Speech|Impact|… }` —
испускается при шагах/выстрелах/ударах и потребляется `SoundPerception` NPC (слух/память,
§3.14) и квестами (`heard_sound`); (2) `SoundCollectionRegistry` (наборы по событию/типу NPC
из `sound_*` конфигов) + `SoundPlayer` с приоритетами/кулдаунами; (3) озвучка диалогов —
`VoiceId` у фразы, воспроизведение в UI-диалоге + субтитры; (4) слои оружия и варианты
(`snd_shoot1/2/3`) — из `WeaponDef`/`ShotEvent`; (5) HUD-звуки (перезарядка/пустой/крит.
состояние) — через `gwe-ui`/`gwe-sound`; (6) радио — UI-вкладка + плейлист (3.11); (7) звуковые
зоны уровня (`level_sounds`); (8) 3D-затухание/окклюзия — в аудио-бэкенде.

**Сложность/приоритет.** M / **P1**. **Риски.** Бюджет голосов (32) при 1000 NPC; приоритеты
звуков — отдельная логика; озвучка требует контента.

### 3.17. Транспорт

**Как в xray-16** `[xray]`

| Механизм | Где | Суть |
|---|---|---|
| Машины | `Car.h/.cpp` (`CCar`), `CarScript.cpp`, `CarInput`, `CarWheels`, `CarDoors`, `CarLights`, `CarSound`, `CarWeapon`, `CarCameras`, `CarExhaust`, `CarDamageParticles`, `car_memory` | физика колёс, двери, фары, оружие, камера, звук |
| Посадка/управление | `ActorVehicle.cpp`, `holder_custom.h/.cpp`, `ActorMountedWeapon.cpp` | актор садится/управляет, переключение ввода и камеры |
| Вертолёты | `Helicopter.h/.cpp`, `Helicopter2.cpp`, `HelicopterWeapon.cpp`, `HelicopterMovementManager.cpp`, `helicopter_script.cpp` | полёт, оружие, скрипты |
| Lua | `CarScript.cpp`, `ph_car.script` (GW), `helicopter_script.cpp` | управление из скриптов |

**GWE сейчас.** Нет (физика — только капсулы и статический тримеш; контракт суставов
`JointDesc` пока не описан, `docs/gameplay.md` §11).

**Рекомендация.** Низкий приоритет (P2). Заложить: `Vehicle { body, wheels, seats, engine,
input }`, `VehicleSeat`, `InputSink` (переключение управления игрок ↔ транспорт),
физика — raycast-vehicle или суставы Rapier (потребует расширения `gwe-physics`). Вертолёты —
отдельно (кинематический полёт + скрипты). **Сложность.** XL / **P2**. **Риски.** Физика
транспорта — отдельный большой проект; сеть (вождение) — предсказание/реконсиляция.

### 3.18. Сейвы, загрузка, скриптовые события и колбэки

**Как в xray-16** `[xray]`

| Механизм | Где | Суть |
|---|---|---|
| Сейв мира | `alife_storage_manager.h/.cpp` (`CALifeStorageManager::save/load`), `saved_game_wrapper.cpp`, `saved_game_wrapper_script.cpp`, `Level_SLS_Save.cpp`/`Level_SLS_Load.cpp`/`Level_SLS_Default.cpp`, `xrServer_perform_sls_save/load` | сохранение ALife/уровня/объектов, слоты `.scop`/`.sav` |
| Сериализация объектов | `net_Save`/`net_Load` (в `GameObject`, `CInventoryItem`, `CWeapon::save/load`, `CSE_ALife*`), `NET_Packet` | бинарная запись состояния объектов |
| Lua-биндеры | `script_binder.h/.cpp` (`CScriptBinder`), `script_binder_object*`, `xr_motivator.script`, `xr_meet.script`, … | биндер объекта: `reinit/update/reload`; вход/выход в онлайн |
| Колбэки | `RegisterScriptCallback` (X-Ray callbacks: `actor_binder:update`, `on_game_load`, `on_game_save`, `npc_on_*`, `item_on_*`), `script_game_object*.cpp` | хуки скриптов на события движка |
| GWP API | `addon_event_bus.h/.cpp` (`EBuiltin`: `ServerObjectOnRegister`, `ServerObjectOnUnregister`, …), `addon_callbacks`, `addon_data_bus`, `addon_user_data`, `addon_storage`, `addon_timers`, `addon_object_events`, `addon_objects` | шина событий, хранилище, таймеры, user-data (в GWE — план 45) |
| Скриптовые действия | `script_entity_action`, `script_action_wrapper`, `object_handler_planner`, `script_action_planner*` | планировщики/действия на Lua |

**GWE сейчас.** План 44: `gwe-save` (контейнер `GWESAVE\0` v1, секции, writer/reader `r_u8`…),
44A `save_app` — секции `World/Sim/Player/HUD/Weather/Lua/Actor/Inventory/Equipment/Trade/
Dialogs/Items` (459 556 Б, save 12.25 мс, load 4.90 мс на factory 1000 агентов), 44B/44C
`gwe.save.*`, 44D меню сохранений/слоты/F5/F9/автосейв (`docs/saves.md`); Lua-хуки `gwe.save.*`
есть, но движок их пока не зовёт (`docs/lua_api.md:1472`). Осталось 44E (сеть/`ObjectId`/
dedicated на `GWESAVE`/миграции). События: `gwe.on`/`gwe.events` (именованные), `gwe.command`
(один таймер), `gwe.net` (RPC/события). Нет: единого реестра секций сейва, типизированных
хуков жизненного цикла (спавн/офлайн/онлайн/смерть/взят предмет), `data_bus`-хранилища,
`user_data` на сущностях, `BinderRegistry`, `timer_bus`.

**Рекомендация для GWE**

1. **Довести 44E** (сеть/`ObjectId`/dedicated/миграции) — это уже в очереди.
2. **`SaveRegistry`**: каждая подсистема регистрирует свою секцию (`world`, `sim`, `actor`,
   `inventory`, `items`, `equipment`, `weapons`, `attachments`, `zones`, `alife`, `quests`,
   `pda`, `relations`, `dialogs`, `trade`, `hud`, `audio`, `addons`) с версией и функцией
   миграции; `GWESAVE`-секции — из реестра, а не из `match` по имени; неизвестные секции
   аддонов сохраняются (уже решено в 45).
3. **Типизированные хуки/события** (аналог `RegisterScriptCallback` + GWP): `on_game_save`,
   `on_game_load`, `on_before_save`, `on_after_load`, `on_entity_spawn`, `on_entity_offline`,
   `on_entity_online`, `on_item_taken`, `on_item_dropped`, `on_item_used`, `on_damage`
   (`on_damage_calc`), `on_death`, `on_dialog_open/choose/close`, `on_quest_*`, `on_trade_buy/sell`,
   `on_zone_enter/exit`, `on_attachment_changed`, `on_weapon_fire`, `on_hud_*`, `on_surge`;
   каждый хук — `HookPoint`/`EventBus` плана 45, с `protected call` и лимитами.
4. **`Storage`/`DataBus`** (план 45 §4.1): именованные ключи (persistent/сессионные) +
   `user_data` на сущностях (для аддонов) — без глобальных таблиц в Lua.
5. **`BinderRegistry`** (план 45 §4.6): колбэки на объект по классу/секции (`spawn`, `update`,
   `offline`, `online`, `destroy`, `save`, `load`) — аналог `script_binder`.
6. **Таймеры**: `timer_bus`/`gwe.timer.*` (сейчас один таймер через команду —
   `docs/lua_api.md:1467`), с привязкой к владельцу (снимаются при `on_unload`).
7. **Совместимость.** Слой `addons.*` (план 45 API-6) — отдельный встроенный аддон-адаптер;
   `xr_motivator`-семантика — через `BinderRegistry` + именованные события.

**Сложность/приоритет.** M (после 44E — S/M) / **P0** (без реестра секций и хуков не
сохранить всё новое: аттачи, квесты, отношения, зоны). **Риски.** Ломка существующего
`GWESAVE` — только аддитивные секции + версии; хуки из Lua могут падать/зацикливаться —
protected call, лимиты, снятие при `on_unload` (правило аддонов).

---

## 4. Итоговый план

### 4.1. Волны и зависимости

Порядок учитывает, что **аттачи и HUD-риг зависят от инстансов предметов и статов оружия**,
а квесты/торговля/отношения — от инфопорций и эффектов. Ниже — волны (план на каждую волну
по образцу 44/45; буквы — подэтапы, см. §3.3–3.5, §3.18).

| Волна | Что | Зависит от | Оценка |
|---|---|---|---|
| **W-1. Фундамент данных и актора** | 3.2 инстансы предметов (`ItemInstance`, `ItemTable`), вес/лимит; 3.1 `ActorCondition` + `apply_hit` + модификаторы + еда; 3.18 `SaveRegistry`/хуки (минимальный набор) | 44E (для сети), API-1b/API-2 плана 45 (реестры) | 2–3 волны |
| **W-2. Оружие и HUD-риг** | 3.3 `WeaponDef`/`WeaponState`, `ShotManager`→ввод/звук/трассеры/UI; 3.5 H0–H1 (`HudRig`, профили, анимации, HUD-проход) + **`gwe-viewmodel`: авто-оффсет `aim_offset_to_center` по `wpn_scope`** | W-1 | 2–3 волны |
| **W-3. Аттачи** | 3.4 A0–A3 (данные/дерево/конфликты/статы/магазины/прицелы + авто-оффсет прицела/`wpn_scope_2`/`dot`) + 3.5 H2–H3 (aim/GL/offhand/`AttachDelta`) | W-2, W-1 | 2–3 волны |
| **W-4. Мир: зоны, артефакты, детекторы, гранаты** | 3.6, 3.7 (гранаты/взрывы/двери/ящики/болт) | W-1 (урон/условия), физика динамических тел | 2 волны |
| **W-5. Логика мира: квесты, диалоги, инфопорции, триггеры** | 3.10 (`QuestRegistry`, `EffectRegistry`, `ConditionRegistry`, `StoryObjectRegistry`), 3.9 (инфопорции/действия) | W-1, W-4 (объёмы), 3.13 story-id | 2–3 волны |
| **W-6. Социум: торговля+, отношения, ALife+** | 3.8 (факторы/сервисы техника), 3.12 (`RelationRegistry`), 3.13 (jobs/онлайн-оффлайн/surge/время/переходы) | W-5 (эффекты/инфо), W-1 (инстансы) | 2–3 волны |
| **W-7. PDA и представление** | 3.11 (карта/контакты/энциклопедия/статистика/достижения/новости/радио) | W-5, W-6 | 2 волны |
| **W-8. AI-расширение** | 3.14 (опасности/память/укрытия/интеракции/монстры), 3.15 (слои/root motion/интерактивные анимации), 3.16 (звуковые события/колбэки/озвучка) | W-4, W-5, W-6 (отношения), W-2 (оружие) | 2–3 волны |
| **W-9. Редакторы и полировка** | 3.4 A5 (редактор сокетов), 3.5 H4–H5 (Hud Tuner, свои руки), 3.17 транспорт (P2) | W-3, W-2 | 1–2 волны |

**Сквозные требования (в каждой волне):** реестры и патчи по плану 45 (никаких закрытых enum
в точках расширения); сейвы (`GWESAVE`-секции + версии/миграции); сеть (интенты/события,
серверный авторитет); Lua API + RU/EN-документация (`gwe-site`/`docs/lua_api*.md` — по
правилам проекта); тесты детерминизма; отчёт о покрытии контента GW.

**Критический путь:** `ItemInstance` → `WeaponState` → `AttachmentTree` → `HudRig`. Всё
остальное — параллелизуемо.

### 4.2. Пробелы в API аддонов (gaps)

Найдено при анализе. Папки `plans/addon_api_ideas/` в репозитории нет (проверено), поэтому список
ниже — заготовка для плана 45 (при желании владельца его можно вынести в отдельный файл):

1. **Аттачи** — в §4.3 плана 45 нет реестров `AttachmentRegistry`/`MountTypeRegistry`/
   `AutoSlotPolicyRegistry`/`ConflictGroupRegistry`, нет хуков `on_attach_*` и Lua
   `gwe.weapons.attach/detach/tree/sockets/can_attach`. В xray-16 Lua API для дерева аддонов
   вообще отсутствует (вики:669) — в GWE это надо сделать сразу.
2. **HUD-профили** — нет реестров `HudProfileRegistry`/`HudClassProfileRegistry`/
   `HudSlotProfileRegistry`/`HudAnimRegistry`/`HudSlotRegistry`, хуков `on_hud_*`, Lua
   `gwe.hud.*`/`gwe.registry.hud.*` (сейчас `docs/lua_api.md:1466` — `gwe.hud.*` нет).
3. **Статы/модификаторы** — нет `StatId`/`StatModifierRegistry`/`StatFormulaRegistry`/
   `ConditionRegistry` (в 45 §4.3 есть только `StatFormulaRegistry` в скобках).
4. **Квесты/эффекты/условия** — в 45 §4.4 названы реестры, но нет `EffectRegistry`/
   `ConditionRegistry` с именованными id (нужны для совместимости с `xr_effects`/
   `xr_conditions` и для диалогов/квестов/зон).
5. **Инфопорции** — `InfoPortionRegistry` в 45 §4.4 под вопросом («в `DialogHost`/`pstor`?») —
   нужен явный persistent-`InfoSet`.
6. **События/хуки жизненного цикла** — в 45 §5 перечислены, но нужно явно добавить
   геймплейные: `on_damage_calc`, `on_condition_changed`, `on_weapon_fire`, `on_attachment_*`,
   `on_hud_*`, `on_zone_enter/exit`, `on_quest_*`, `on_trade_*`, `on_relation_action`,
   `on_surge`, `on_entity_offline/online`.
7. **`timer_bus`/`gwe.timer.*`** — сейчас один таймер (1467) — нужен реестр таймеров с
   владельцем.
8. **`BinderRegistry`** — в 45 §4.6 есть, но без семантики `script_binder` (`update/offline/
   online/save/load`).
9. **`Storage`/`user_data`** на сущностях — в 45 §4.1 `DataBus`/`Storage` есть, но нет
   привязки к инстансу предмета/оружия (аддону нужно хранить своё на конкретном предмете).
10. **Реестры зон/артефактов/детекторов/взрывов** — в 45 нет (`ZoneKindRegistry`,
    `ArtefactRegistry`, `DetectorRegistry`, `ExplosionRegistry`, `ThrowableRegistry`).
11. **PDA** — `PdaTabRegistry` в 45 §4.1 назван; нет `MapMarkerRegistry`, `ArticleRegistry`,
    `StatRegistry`, `AchievementRegistry` (в §4.4 `AchievementRegistry`/`ProfileStatRegistry`
    есть — добавить `ArticleRegistry`/`NewsRegistry`).
12. **Отношения/фракции** — в 45 нет `CommunityRegistry`/`RelationRegistry`.
13. **ALife** — в 45 §4.5 есть `StoryObjectRegistry`/`JobTypeRegistry`/`JobProviderRegistry` —
    добавить `SurgeManager`-хук и `ScheduleRegistry`.
14. **Совместимость с xray-контентом** — нет описанного `LegacyAddonParser`/адаптеров
    (`use_attachment_system`, `xr_logic`-секции, `xr_effects`/`xr_conditions`, `addon_type`).

### 4.3. Открытые вопросы владельцу

> **Решения владельца получены 2026-12-26** (ниже — вопрос и утверждённый ответ).

1. **Объём совместимости с контентом GW.** ✅ **Полный парситет всех ключей LTX** (оружие,
   апгрейды, аттачи, аутфиты/костюмы, зоны, торговля, диалоги) — не только «новый формат + импорт».
2. **Глубина ALife.** ✅ **Нужен полноценный онлайн-оффлайн ALife** (как в xray: мозги, расписания,
   переключение с сохранением состояния, выброс/офлайн-джобы); вариантом A (только отряды + смарты +
   джобы) не ограничиваемся — для сталкера это критично.
3. **Достижения/статистика/радио.** ✅ **Движковые подсистемы** (работают без скриптов; скрипты
   могут расширять через реестры/хуки). Нужны все три.
4. **Сон/голод/жажда.** ✅ **На скриптах**; движок даёт только сытость/бустеры/эффектор, как xray.
5. **Оружие: сколько реализма.** ✅ **Функционал как в xray-16**: `misfire`, износ/`condition`,
   ремонт (`repair_type`) и трёхстадийная перезарядка (см. §3.3/§3.8).
6. **HUD: offhand и «свои руки» по костюмам.** ✅ **Нужно всё**, `HudSlotRegistry` сразу с двумя
   слотами (правая/левая рука): offhand-детектор в левой руке и отдельные руки/профили по костюмам
   (§3.5 H3/H5). **Дополнительное пожелание (H2, задел):** брать в руки разные предметы/оружие —
   два пистолета, пистолет + обрез и т.п.; схема перезарядки для второй руки будет продумана в
   отдельной волне.
7. **Транспорт.** ✅ **Потом, отдельным планом**; возможно, собственная система GWE.
8. **Приоритет P0/P1.** ✅ Порядок W-1…W-9 одобрен (аттачи + HUD раньше квестов и PDA).
9. **Неймспейсы инфопорций/стори-ид/групп конфликтов.** ✅ Формат `addon.<id>.*` утверждён.
10. **Мультиплеер и HUD.** ✅ Позиции рук/анимации — только локальные (косметика); в руках видно
    другим игрокам по `active_item`.

**Дополнительное требование владельца (оптимизации, 2026-12-26):** при реализации чего-либо сразу
закладывать оптимизации — кэш/инвалидацию, LOD, инстансинг/батчи, пространственные запросы,
dirty/событийные обновления, бюджеты и параллелизм. У xray-16 много оптимизаций, но при большом
числе NPC FPS проседает из-за однопоточного кода кадра — GWE должен со временем быть лучше xray-16
и лучше держать нагрузку за счёт многопоточности; каждый этап подтверждает это замерами
FPS/CPU/GPU/памяти и масштабированием (см. `plans/README.md`, правило оптимизаций).

### 4.4. Риски

| Риск | Влияние | Митигация |
|---|---|---|
| Ломка существующего Lua API (`gwe.items.*`, `gwe.inventory.*`, `gwe.trade.*`, `gwe.actor.*`) при переходе на инстансы | высокая | совместимый слой (секции ↔ инстансы), версия секций сейва, тесты-эталоны |
| Два пути урона (`combat.rs` и `apply_hit`) | высокая | единая точка `apply_hit`, `combat.rs` делегирует |
| Объём парсеров контента GW (89 худ-секций, десятки addon-файлов, 208 КБ квестов, 595 КБ таблиц фракций) | высокая | автоматический отчёт покрытия, `import-xray`, legacy-адаптеры, итеративное покрытие |
| Детерминизм и сеть (зоны, взрывы, ALife, HUD-косметика) | средняя | фиксированный шаг, per-agent RNG, серверный авторитет, события вместо состояния |
| Производительность (broadphase зон, 1000 NPC, звук 32 голоса, скиннинг HUD) | средняя | бюджеты, LOD, батчи, профилировщик (`gwe-profiler`) |
| `ShotManager` уже покрыт тестами на детерминизм | средняя | оставить `ShotWeaponConfig` как дефолт, аддитивные поля |
| Большой объём работы (W-1…W-9) | высокая | волны с приёмкой, P0 → P1 → P2, «не делать XL-домены (транспорт) до P0» |
| Расползание HUD-профилей (class/slot/item/aspect) | средняя | один эффективный профиль с кэшем, отчёт о нераспознанных ключах |
| Плагинная совместимость (GWP/xray-16) | не касается напрямую | GWE имеет свой ABI (план 45), но имена событий/хуков стоит согласовать с gw-site-словарём |

### 4.5. Что уже есть в GWE и работы не требует

- **Мир/симуляция**: `WorldSim` (60 Гц, ECS, физика капсул, навигация `level.ai`, GOAP,
  LOD-тиры, детерминизм, снапшоты `GWESNAP` v2), `gwe-headless`.
- **Классы и конфиги**: `gwe-classes` (69 `CSE_*`, CLSID/алиасы, `is_a`), `gwe-configs`
  (952 файла, 17 133 секции, `CreatureDef`/`ZoneDef`/`TradeDef`/`UpgradeDef`/`SpawnSectionDef`).
- **Предметы/торговля/экипировка/апгрейды/диалоги**: `gwe-items` (`ItemRegistry`, `Inventory`,
  `items_from_spawn`, `TradeDb`/`TradeMarket`, `EquipmentDb`/`EquipmentState`,
  `UpgradeCatalog`), `gwe-dialogs` (`DialogDb`, `DialogSession`, `DialogHost`),
  `gwe.trade.*`, `gwe.dialogs.*`, `gwe.actor.*`, `gwe.items.*`, `gwe.inventory.*`.
- **ALife вариант A**: `AlifeWorld`, `SmartTerrain`, `SquadTemplate`, `SimBoard`, `GameGraph`,
  `spawn` (all.spawn/level.spawn), онлайн-пузырь, `gwe.alife.*`.
- **AI**: `gwe-ai` (схемы 8 семейств, селекторы, `LogicDb`, `SchemeRuntime`), `gwe-goap`,
  `gwe-sim/combat.rs` (восприятие/LOS/лечение/паника), `gwe-nav`.
- **Анимации**: `gwe-anim` (скелет/клипы/поза/кросс-фейд/батч/стейт-машина 11 состояний/IK
  2-bone), OMF/OGF декодеры.
- **Стрельба (симуляционная половина)**: `gwe-sim/src/shots/` (`ShotManager`, отказы, разброс/
  отдача, хитскан, урон через бой, события/статистика, снапшот-секция 8).
- **Сейвы**: `gwe-save` + `save_app` (44A–44D), слоты/меню/автосейв/`gwe.save.*`.
- **Сеть**: `gwe-net`/`gwe-net-udp`/`gwe-net-session` (22A–23C: репликация, предсказание,
  интенты/события, dedicated, кооп-сценарий, реконнект, LAN-обнаружение).
- **UI/аудио/ввод/консоль**: `gwe-ui` (в т.ч. `hud`, `dialog`, `save_menu`, `console`),
  `gwe-ui-xray`, `gwe-sound`/`audio_app`, `gwe-input`, `gwe.cvars`/консоль (план 40).
- **Рендер** (для HUD-прохода — каркас есть: RHI/wgpu, пассы, `bullet_fx`, скиннинг).
- **Инфраструктура аддонов**: `gwe-registry`, `gwe-addon` (VFS-слои, discovery/semver, data-
  патчи, `import-xray`), `gwe-plugin-sdk` (C ABI v1) — план 45 API-0/API-1a.

---

## 5. Ограничения и что не проверялось

1. **Читалось точечно, не построчно.** Для больших файлов (`Weapon.cpp` 6840 строк,
   `player_hud.cpp` 1870, `Actor.cpp` 2362, `EntityCondition.cpp`, `alife_*.cpp`) читались
   заголовки, ключевые фрагменты и поиск по символам; полное поведение (особенно формулы
   урона/брони, `HitOutfitEffect`, `ConditionHit`, зоны, планировщики) не восстанавливалось.
2. **Вики использована как вторичный источник.** Утверждения из `gw-site` (`attachment_system.md`,
   `conflict_zones.md`, `hud_animations.md`, `slots.md`, `pda_map_layers.md`) не всегда
   перепроверены по коду xray-16 (например, исключение костей `addon_*` из анимаций в
   `SkeletonMotions.cpp`/`SkeletonAnimated.cpp` — по вики, код не открывал).
3. **GWE-статусы** взяты из `docs/*` и `plans/*` (актуальность — на 2026-12-25/26) и
   выборочной проверки крейтов (`gwe-items`, `gwe-ui`, `gwe-anim`, `gwe-sim`, `gwe-app`,
   `gwe-alife`, `gwe-ai`, `gwe-dialogs`); поведение тестов не перепроверялось (сборка не
   запускалась — правило проекта «сборку движка не запускать»).
4. **Не читал** (по объёму/времени): `gwe-configs` (детально, поля `ZoneDef`/`UpgradeDef`),
   `gwe-alife` (код, только по `docs/gameplay.md`), `gwe-sim/sim.rs` (код), `gwe-app/main.rs`,
   `plans/45` целиком (читал §4 и оглавление), `plans/44` (только оглавление и `docs/saves.md`),
   `docs/net.md`/`docs/ui.md`/`docs/audio.md`/`docs/architecture.md` (заголовки/точечно).
5. **Сетевые режимы xray-16** (`game_cl_*`/`game_sv_*`, артефакт-хант и др.) не анализировались —
   вне объёма (см. §1.1).
6. **Формулы** (урон, броня, цены, радиация) описаны по ключам и классам, а не по точной
   математике: для точных значений нужны отдельные тесты-эталоны на конфигах GW.
7. **Количество фич в матрице** (218 строк) — оценка; часть строк объединяет несколько
   родственных механизмов.
8. **`plans/addon_api_ideas/gaps_*.md`** — папки `plans/addon_api_ideas/` в репозитории нет
   (проверено); список gaps приведён в §4.2 этого документа.
