# HUD-профили, руки/слоты и метаданные ЛЦУ (план 48, волна 2C-2)

Типизированные данные HUD первого лица в `crates/gwe-items/src/hud/`:
профили рук по `player_hud_section`, два слота рук (`HudSlot::Right`/`Left`),
реальные `hud_item_measures` (5 состояний рук, `_16x9`-варианты, якоря
`ancor_N`, `hud_fov`), активный предмет/аддон на слот и метаданные ЛЦУ
(`LaserConfig`) с толерантным парсером реальных конфигов GlobalWar.

Модуль строго аддитивный: `attachment/**` (`AttachmentDef`, `LaserParams`,
`HudAttach`, `AttachmentRegistries`, legacy-парсер и его 49+ тестов),
`gwe-app`, `gwe-render` и шейдеры не изменялись. В `lib.rs` добавлена только
строка `pub mod hud;` и пункт в документации модуля. Данные — plain-old-data
без GPU/движка/UI: анимации, перезарядка, боевая логика, Lua, сейвы и сеть не
реализуются (см. §9).

## 1. Модель данных

Файлы: `types.rs` (слоты, состояния, `HudMeasures`, якоря, профили),
`laser.rs` (`LaserConfig`), `state.rs` (активный предмет/аддон и состояние
слотов).

### Слоты и состояния рук

* `HudSlot` — `Right` (0, `g_player_hud[0]`, `ancor_0 = lead_gun`) и
  `Left` (1, `g_player_hud[1]`, `ancor_1 = l_hand`): `index()`,
  `from_index()`, `as_str()`, `parse()`, `other()`, `ALL`, `COUNT`.
* `HudHandState` — пять состояний `hud_item_measures::m_hands_offset[2][5]`:

| Состояние | Индекс | Ключи конфига (`<prefix>_pos` / `_rot`, + `_16x9`) |
|---|---|---|
| `Normal` | 0 | нет (в движке всегда ноль) |
| `Aim` | 1 | `aim_hud_offset_pos/rot` |
| `GrenadeLauncher` | 2 | `gl_hud_offset_pos/rot` |
| `Correct` | 3 | `aim_hud_correct_offset_pos/rot` |
| `AltCorrect` | 4 | `aim_hud_correct_alt_offset_pos/rot` |

`HudOffset { pos, rot }` — сырые значения конфига (`pos` — метры, `rot` —
радианы; `item_orientation` — градусы, как в `player_hud.cpp::update`).

### `HudMeasures`

`hands_attach` (`hands_position`/`hands_orientation`), `item_attach`
(`item_position`/`item_orientation`), `hands: [HudOffset; 5]`, плюс
дополнительные ключи GW: `alt_aim_offset` (`aim_hud_offset_alt_*`, старая
схема), `lean_offset` (`lean_hud_offset_*`), `lowered_offset`
(`lowered_hud_offset_*`), `base_offset` (`base_hud_offset_*`),
`reload_hands_attach` (`hands_position_reload`/`hands_orientation_reload`),
`fire_bone`/`fire_point`, `fire_bone2`/`fire_point2`, `shell_bone`/`shell_point`,
`shell_dir`, `freelook_z_offset_mul`, `widescreen` (какой вариант выбран),
`has_16x9` (в секции есть `_16x9`-вариант), `key_count` (сколько ключей
разрешено, `is_empty()` = 0). Методы: `hand_offset(state)`,
`hand_offset_pos/rot(state)`, `has_fire_point/fire_point2/shell_point`.

Выбор варианта как в движке (`hud_item_measures::load`): при `widescreen = true`
сначала `<key>_16x9`, затем `<key>`; при `false` — наоборот. Значения ищутся с
учётом наследования (`[wpn_x_hud]:hud_base`, `[actor_hud_05]:actor_hud`), поэтому
нули из `[hud_base]` видны всем секциям. `hud_fov`, `weapon_hud`,
`hud_fov_addition_modifier` — это FOV-масштаб рук/вьюмодели; отдельного
`hud_scale` в GW нет, масштаб аддона живёт в `HudAttach::scale`
(`<addon>_scale`).

### Профили и якоря

* `HudAnchor { index, bone }` — `ancor_N = <кость>` (в GW: `ancor_0 = lead_gun`,
  `ancor_1 = l_hand` у `[actor_hud]`, наследуются всеми профилями рук).
* `HudProfileKind` — `Hands` (`[actor_hud*]`), `Weapon` (`*_hud`, `hud_base`),
  `Generic`.
* `HudProfileDef` — запись HUD-секции: `section`, `kind`, `visual`
  (`visual` рук или `item_visual` оружия), `visual_left`, `left_section`
  (отдельная секция левой руки: `player_hud_section_left`/`left_hud_section`),
  `monolithic` (`visual` без `item_visual`), `position`/`orientation` рук,
  `anchors`, `measures: Option<HudMeasures>`, `attach_place_idx`,
  `zoom_hide_crosshair`, `fov`, `fov_addition`, `base`. Методы: `is_hands()`,
  `is_weapon()`, `anchor(index)`, `anchor_for_slot(slot)`, `anchor_count()`,
  `measures_or_default()`.
* `HudHandsBinding` — привязка секции актёра/костюма к секциям рук:
  `section`, `right` (`player_hud_section`), `left`
  (`player_hud_section_left`; `None` = та же секция, что правая). Методы:
  `right_or_same()`, `left_or_same()`, `section_for(slot)`, `is_empty()`.
* `HudRigProfile` — бандл оружия/предмета: `section`, `hud_section`, `visual`,
  `visual_left`, `monolithic`, `measures`, `fov` (`hud_fov`), `weapon_hud`,
  `fov_addition`, `hands_section`, `anchors`, `attach_place_idx`,
  `zoom_hide_crosshair`, `laser_status`. `with_hands(&HudProfileDef)` добавляет
  секцию рук и её якоря; `anchor_for_slot(slot)`, `hand_offset(state)`.

### Активный предмет и состояние слотов

* `HudActiveAddon { section, hud: HudAttach, laser: Option<LaserConfig> }` —
  переиспользует `attachment::HudAttach` (visual, bone, scale, hide/show
  bones), не дублирует его. `HudActiveAddon::from_attach`, `with_laser`,
  `with_hud`, `visual()`, `scale()`, `is_laser()`.
* `HudActiveItem { section, hud_section, visual, addons }` — предмет в слоте:
  `with_hud_section/with_visual/with_addons`, `push_addon` (замена по секции),
  `addon(section)`, `remove_addon`, `addon_count()`, `laser()`, `has_laser()`.
* `HudSlotState` — состояние одного слота: `new(slot)`, `slot()`,
  `set(item) -> Option<HudActiveItem>` (возвращает прежний), `clear()`,
  `snapshot()`, `is_empty()`, `item_section()`, `addon(section)`.
* `HudRigState` — два независимых слота (`right`, `left`): `slot(slot)`,
  `slot_mut`, `right()`, `left()`, `set(slot, item)`, `clear(slot)`,
  `clear_all()`, `is_empty()`, `active_slots()`, `snapshot() ->
  HudRigSnapshot { right, left }`. Задел H2 (два пистолета / пистолет + обрез):
  слоты хранят разные предметы со своими аддонами; перезарядки второй руки и
  боевой логики нет.

## 2. Реестры (`registry.rs`)

Все записи — в `gwe_registry::Registry<String, T>` с владельцами, порядком,
политикой конфликтов (`Override` по умолчанию, `Deny` -> `RegistryError::Duplicate`)
и очисткой по владельцу (API-2a):

| Реестр | Ключ | Запись |
|---|---|---|
| `HudSlotRegistry` | `player_hud_section` | `HudProfileDef` (руки) |
| `HudHandsBindingRegistry` | секция актёра/костюма | `HudHandsBinding` |
| `HudProfileRegistry` | HUD-секция оружия | `HudProfileDef` (оружие) |
| `HudRigRegistry` | секция оружия/предмета | `HudRigProfile` |
| `LaserRegistry` | секция оружия/аддона | `LaserConfig` |

`HudRegistries` — бандл всех пяти:

* `empty()`, `from_parsed(&ParsedHud)`, `from_configs(root: &Path)` — данные
  конфигов регистрируются как `Owner::Builtin("gwe-items")`;
* `counts() -> HudCounts { slot_profiles, hands_bindings, hud_profiles, rigs,
  lasers, anchors, measures, wide_16x9 }`;
* `validate() -> Vec<String>` (до 128 сообщений): битые привязки рук, профиль
  рук без visual, отсутствующая `left_section`, HUD-профиль без visual,
  rig на несуществующую HUD-секцию / без visual, некорректный `LaserConfig`
  (`min_pixels > max_pixels`, отрицательные/NaN значения);
* `remove_owner(&Owner) -> HudOwnerRemoval` (сколько снято по реестрам);
* `into_hub(&RegistryHub)` — имя `gwe-items.hud`;
* доступы: `slots()/slots_mut()`, `bindings()/bindings_mut()`,
  `profiles()/profiles_mut()`, `rigs()/rigs_mut()`, `lasers()/lasers_mut()`;
* разрешение: `hands_profile(section)`, `binding(section)`,
  `hands_for(outfit_or_actor, slot)` (привязка -> прямой ключ -> правая
  секция), `hands_section_for(...)`, `profile(hud_section)`, `rig(section)`,
  `rig_by_hud_section(hud_section)`, `laser(section)`,
  `rig_with_hands(weapon, hands)`, `resolve_item(section) -> HudActiveItem`
  (rig -> HUD-профиль -> `<section>_hud`), `resolve_addon(&AttachmentRegistries,
  section) -> HudActiveAddon` (переиспользует `AttachmentRegistries::hud_attach`,
  иначе строит `HudAttach` из `AttachmentDef`, лазер — из `LaserRegistry` или
  `AttachmentDef::laser`).

## 3. ЛЦУ: `LaserConfig`

`LaserConfig` расширяет данные ЛЦУ поверх существующего `LaserParams`
(`attachment::types`) и не ломает его: `from_params(section, &LaserParams)` и
`to_params() -> LaserParams` — мост; `AttachmentDef::laser: Option<LaserParams>`
и `LaserTrim` в `gwe-viewmodel` не тронуты.

| Поле | Ключ конфига | Дефолт (как в `Weapon.cpp`) |
|---|---|---|
| `dot_bone` | `laser_dot_bone` | `dot` (`LASER_DOT_BONE`, константа движка `DOT`) |
| `enabled` | `laser_status` (или `addon_type = lsa`) | `false` (`dot()`/lsa — `true`) |
| `color` | `laser_color` (3 или 4 числа, alpha игнорируется) | `[1.0, 0.0, 0.0]` |
| `range` | `laser_range` | `20000.0` |
| `glow_texture` | `laser_glow_texture` | `None` -> `glow\glow_torch_r2` |
| `glow_radius` | `laser_glow_radius` | `0.1` |
| `brightness` | `laser_brightness` | `1.0` |
| `beam` | `laser_beam` | `false` |
| `min_pixels` | `laser_min_pixels` | `2.0` |
| `max_pixels` | `laser_max_pixels` | `48.0` |
| `attenuation` | `laser_attenuation` | `1.0` |

`is_valid()` проверяет конечность/неотрицательность и `min_pixels <= max_pixels`.
`LASER_KEYS` — список понимаемых ключей; неизвестные `laser_*` игнорируются без
предупреждения (задел на будущий контент), некорректные значения — предупреждение.

### Покрытие реальных конфигов GW

В конфигах GW **нет** `laser_color/range/beam/glow_*/brightness/*_pixels/attenuation`
— есть только:

* `laser_status = true` у оружия (38 секций с учётом наследования; 31 секция
  объявляет ключ сама) -> `LaserConfig` с `enabled = true` и дефолтами движка;
* 11 аддонов, наследующих `[lsa]` (`lsa_1` .. `wpn_lsa_11_and_light`, у каждого
  свой `visual`) -> `LaserConfig::dot(section)` (`enabled = true`, `dot`, красный,
  `range = 20000`). Шаблон `[lsa]` без собственного `visual` не считается
  записью ЛЦУ.

Итого `LaserRegistry`: **49** записей, разобрано **38** ключей `laser_*`
(все — `laser_status`). Нюанс конфигов GW: у `lsa_1..` эффективный
`addon_type` становится `base_scope`, потому что база `picatinny_slot_type`
идёт в списке наследования после `lsa` и перекрывает `addon_type = lsa`
(движок применяет базы по порядку, побеждает последняя — `xr_ini.cpp`
`DltxInsertItem`). Парсер ЛЦУ считает аддон лазерным, если секция наследует
`lsa` (или имеет `addon_type = lsa`) и объявляет собственный `visual`.

## 4. Парсер реальных конфигов (`parser.rs`, `measures.rs`, `sections.rs`)

`HudParser { widescreen, max_warnings }` (по умолчанию `widescreen = true`,
128 предупреждений) и `ParsedHud::load(root)` (толерантно: отсутствующий root
-> пустой результат с одним предупреждением). Читаются read-only через
`gwe-assets` (`LtxFile`, `#include` и `[section]:base` разворачиваются как в
движке):

* `configs/creatures/actor.ltx` (`[actor] player_hud_section`, семейство
  `[actor_hud*]`), `configs/mp/mp_actor.ltx`;
* `configs/misc/outfit/*.ltx` (`player_hud_section` костюмов, в т.ч. наследуемый
  из `outfit_base`);
* `configs/defines.ltx` (`[hud_base]`);
* `configs/weapons/**/*.ltx` (кроме `weapons.ltx`, `weapon_sounds.ltx`,
  `weapon_upgrades.ltx`, `upgrades_properties.ltx` и каталогов `sound_layers`,
  `upgrades`).

Секции всех файлов сливаются по имени (поздние файлы перекрывают ключи), значения
ищутся с наследованием баз на этапе чтения (`hud_base` и `actor_hud` видны из
других файлов). `configs/creatures/actor_Lite.ltx` (альтернативный lite-конфиг)
не загружается. Строки `;`-комментариев срезаются парсером LTX, поэтому
`0,0,0;-0.053,...` читается как `0,0,0` (как в движке).

`ParsedHud { hands, profiles, rigs, bindings, lasers, actor_hud, warnings,
stats }`, поиск: `hands_profile`, `profile`, `rig`, `rig_by_hud_section`,
`laser`, `binding`. `HudParserStats`: `files`, `sections_scanned`,
`hands_profiles`, `hands_bindings`, `player_hud_section_refs`,
`player_hud_section_left_refs`, `weapon_hud_refs`, `hud_profiles`, `rigs`,
`measures_sections`, `hand_states`, `anchors`, `wide_16x9_keys`,
`wide_16x9_sections`, `fov_keys`, `laser_sections`, `laser_keys`, `warnings`,
`load_ms`.

Толерантность: битые `_pos/_rot`-пары (`1,2`, `abc`), `fire_point`, `shell_dir`,
`position`, `orientation`, `laser_color`, `laser_range`, `laser_*` -> запись в
`warnings` и нулевое/дефолтное значение, паники нет; `hud_fov`/`weapon_hud`/
`hud_fov_addition_modifier` с нечисловым значением молча дают `None`; неизвестная
`hud`-секция у оружия -> предупреждение; неизвестные `laser_*` ключи
игнорируются; предупреждения ограничены `max_warnings`.

### Покрытие реальных конфигов GW

`C:\Games\stalker\GW\GlobalWar\gamedata\configs`, тест
`real_configs_hud_coverage` (`cargo test --offline -p gwe-items --test hud_profiles -- --nocapture`):

| Метрика | Значение |
|---|---|
| LTX-файлов | 282 |
| секций (после merge) | 1798 |
| профилей рук (`[actor_hud*]`) | 117 |
| привязок актёр/костюм -> руки | 296 |
| секций с `player_hud_section` | 246 |
| `player_hud_section_left` | 0 (в GW нет разных рук для костюма) |
| секций оружия с `hud = ...` (с наследованием) | 376 |
| HUD-секций оружия (`*_hud` / `hud_base` / ссылки `hud`) | 294 |
| rig-профилей оружия | 376 |
| секций с `hud_item_measures` | 294 |
| разрешённых состояний рук (aim/gl/correct/alt) | 626 |
| якорей (`ancor_N`, с наследованием) | 234 (117 x 2) |
| `_16x9`-ключей разрешено | 2319 |
| профилей с `_16x9`-вариантами | 294 |
| rig-профилей с `hud_fov`/`weapon_hud`/`hud_fov_addition_modifier` | 180 |
| секций с метаданными ЛЦУ | 49 (11 LSA-аддонов + 38 оружий) |
| разобрано ключей `laser_*` | 38 (`laser_status`) |
| предупреждений парсера | 0 |
| время загрузки | ~113 мс |

`HudRegistries::from_configs`: slot_profiles 117, hands_bindings 296,
hud_profiles 294, rigs 376, lasers 49, anchors 234, measures 294,
wide_16x9 294; `validate()` — 0 диагностик.

Примеры реальных значений: `[actor_hud]` — `visual =
dynamics\weapons\wpn_hand\wpn_hand_01`, `position = -0.044,-0.156,0.100`,
`orientation = -0.5,1.0,-2.0`, `ancor_0 = lead_gun`, `ancor_1 = l_hand`;
`[actor_hud_05]:actor_hud` — `wpn_hand_no_outfit` (позиция/якоря наследуются);
`outfit_novice_base` -> `player_hud_section = actor_hud_05`; `[wpn_groza]` ->
`hud = wpn_groza_hud`, `hud_fov_addition_modifier = 0.22`, `item_visual =
dynamics\weapons\wpn_groza\wpn_groza_hud.ogf`, aim-оффсет
`-0.07, 0.0095, -0.0465`, `fire_bone = wpn_body`, `shell_point = 0,0,-0.11`,
`shell_dir = 0,1,0`; `wpn_ak74m_n`/`wpn_svd_m1` -> `hud_fov = 0.78`,
`wpn_svd_m1` -> `hud_fov_addition_modifier = -0.2`; `wpn_m4_butcher` ->
`laser_status = true` -> `LaserConfig` с дефолтами движка.

## 5. API (кратко)

```rust
use gwe_items::attachment::AttachmentRegistries;
use gwe_items::hud::*;

let parsed = ParsedHud::load(Path::new(r"C:\Games\stalker\GW\GlobalWar"));
let mut regs = HudRegistries::from_parsed(&parsed);

// Руки костюма/актёра: правый и левый слот (левый = тот же профиль по умолчанию).
let hands = regs.hands_for("outfit_novice_base", HudSlot::Right)?;
let anchor = hands.anchor_for_slot(HudSlot::Right); // Some("lead_gun")

// Профиль оружия с якорями рук и measures.
let rig = regs.rig_with_hands("wpn_groza", "actor_hud_05")?;
let aim = rig.hand_offset(HudHandState::Aim);
let fov = rig.fov; // None; fov_addition = Some(0.22)

// ЛЦУ.
let laser = regs.laser("lsa_1")?; // enabled = true, dot, red, range 20000
let params = laser.to_params();   // обратно в attachment::LaserParams

// Активный предмет/аддон в двух слотах.
let mut state = HudRigState::new();
let mut item = regs.resolve_item("wpn_groza")?;
let attachments = AttachmentRegistries::from_configs(root);
item.push_addon(regs.resolve_addon(&attachments, "lsa_1")?);
state.set(HudSlot::Right, item);
state.set(HudSlot::Left, HudActiveItem::new("wpn_obrez"));
let snap = state.snapshot(); // { right: Some(..), left: Some(..) }

// Регистрация/переопределение аддоном и очистка скоупа.
let mut ctx = Ctx::addon(addon_id);
regs.slots_mut().register("actor_hud_custom", HudProfileDef::new("actor_hud_custom", HudProfileKind::Hands), &mut ctx)?;
regs.remove_owner(&Owner::addon(addon_id));
```

Константы: `DEFAULT_LASER_*`,
`LASER_KEYS`; методы `LaserConfig::new/dot/from_params/to_params/is_valid/
glow_texture_or_default/with_*`; `ParsedHud::load/parse_files/parse_files_with`;
`HudParser::new/parse`.

## 6. Тесты

* `cargo test --offline -p gwe-items` — **66 passed, 0 failed**:
  18 юнит-тестов (6 прежних `attachment` + 12 новых `hud`: дефолты/конверсия/
  валидность `LaserConfig` (4), слоты/состояния/якоря/привязки (3),
  `HudRigState`/`HudActiveItem`/`HudActiveAddon` (2), реестры/override/
  скоуп/`validate` (3)); прежние интеграционные `attachments` 9,
  `attachments_legacy` 5, `equipment` 7, `items` 5, `registry` 5, `trade` 12;
  новые `tests/hud_profiles.rs` 5 (реальное покрытие GW, реестры реальных
  конфигов, фикстура профилей/привязок/measures/16x9, толерантность к битым
  значениям и отсутствующему root, реестры/владелец/override/состояние слотов).
* `cargo test --offline -p gwe-registry` — зелёный (не менялся).
* Тесты реальных конфигов пропускаются с сообщением `skip: no real configs at
  ...`, если `C:\Games\stalker\GW\GlobalWar\gamedata\configs\creatures\actor.ltx`
  недоступен.

## 7. Ограничения

* Нет анимаций (`anm_*`-алиасы не парсятся), перезарядки, боевой логики,
  свечения/билбордов, физики луча — только данные; `LaserTrim` и солвер
  прицеливания остаются в `gwe-viewmodel`/`gwe-app`.
* Нет Lua/UI/сейвов/сети/событий; `Value`-проекций и `Patchable` для
  HUD-записей нет (патчи — через `Registry::inner_mut()`/перерегистрацию).
* Кости якорей и `dot` берутся из конфига как имена; проверка их наличия в
  скелете — задача импорта моделей (`gwe-assets-xray`/`gwe-viewmodel`).
* `actor_Lite.ltx` (lite-вариант актёра) не загружается; MP-актёр
  (`mp_actor.ltx`) даёт привязку `mp_actor -> actor_hud`.
* Разные секции рук для костюма поддержаны ключами `player_hud_section_left` /
  `left_hud_section` и полем `left_section` профиля, но в реальных конфигах GW
  их нет — левый слот использует секцию правой руки.
* `_16x9`-варианты разрешаются на этапе парсинга под флаг `HudParser::widescreen`
  (по умолчанию `true`); оба варианта одновременно не хранятся.
* `hud_material_N`, `anm_*`, `movement_layer_N`, `animation_slot`, инерция
  (`inertion_*`) и `shot_aim_hud_*` не разбираются (вне рамок волны 2C-2).
* `HudRegistries` — отдельный бандл; `AttachmentRegistries` и его `AttachmentCounts`
  не расширялись, чтобы не менять публичный API и 49+ тестов.