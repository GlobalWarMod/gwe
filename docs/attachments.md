# Аттачи: модель данных, реестры, дерево и legacy-парсер (план 47, направление B)

Ядро системы аттачей в `crates/gwe-items/src/attachment/` (этапы A0–A2 брифа 46 §3.4.3):
данные, реестры на `gwe-registry`, дерево на инстансе оружия, правила установки,
конфликтные зоны, дефолтные аддоны, агрегация веса/цены и парсер реальных LTX-конфигов GW.
Без UI, рендера, Lua, сейвов, сети и боевой интеграции статов. Существующие
`ItemDef`, `ItemRegistry`, `WeaponStats` не изменены — модуль строго аддитивный
(`lib.rs`: добавлена только строка `pub mod attachment;`).

## 1. Модель данных

Файлы: `types.rs` (идентификаторы, перечисления, `SocketDef`, `SlotConflict`, `LegacyMapping`),
`defs.rs` (`AttachmentDef`, `MountTypeDef`, `WeaponSockets`, `DefaultAddon`, `HudAttach`,
`AutoSlotPolicy`, `PolicyStep`).

Идентификаторы — открытые строки-алиасы (`SectionId`, `SocketId`, `MountTypeId`, `GroupId`,
`BoneName`, `AssetPath`, `Sym`, `TextId`); `AttachId = u32` — детерминированный id узла дерева
(с 1, внутри дерева не переиспользуется).

| Тип | Назначение |
|---|---|
| `AttachmentDef` | аддон: `section`, `visual`/`visual_right`, `kind` (`AddonKind`: `base_scope`, `colim_scope`, `lsa`, `attachment`, `silencer`, `Other`), `mount` (`slot_type`), `provides` (`provided_slot_type`, 0..1), `sockets` (вложенные сокеты из `slot_<N>` и `slot_<N>_*`), `weight`, `cost`, `mods`, `scope`, `laser`, `mag_type`, `grip_type`, `mag_size`, `occupy_groups`, `conflict_groups`, `conflict_mode`, `hide_bones`, `show_bones`, `inverted`, `has_ort`, `name_id`, `addon_overrides`, `legacy` |
| `SocketDef` | сокет оружия/контейнера: `id`, `mount`, `hud: Transform` (pos + HPB в радианах), `world`, `bone`, `second_bone` (`_offset_2`), `whitelist`, `required`, `ui_label`, `conflict: SlotConflict` |
| `MountTypeDef` | тип крепления: `id`, `name`, `accepts: Vec<MountTypeId>`, `legacy_code: Option<u16>`; «свой» mount всегда принимается |
| `WeaponSockets` | сокеты оружия: `sockets`, `defaults`, `slot_overrides`, `addon_overrides`, `addon_adjust` (`<addon>_scale/_offset`), `world_offset` (`attachment_system_offset_on_world_model`), `parent_section`, `use_attachment_system`, `legacy_weapon` (`scopes`, `silencer_name`, `*_status`, `addon_flags`, иконные оффсеты, `laser_status`) |
| `ScopeParams` | `has_scope_texture` (сам факт ключа `scope_texture`, даже `= none`), `scope_texture`, `aim_bone`/`second_aim_bone` (по умолчанию `wpn_scope`/`wpn_scope_2`), `aim_point`, `zoom_factor`, `zoom_factor_alt`, `zoom_steps`, `zoom_dynamic`, `nightvision`, `alive_detector`, `inertion_factor`, `min_zoom_k`, `reticle_sfp`, `fov_3d`, `zoom_3d`, `lense_fov`, `aim_z_rot`, `correct_offset/rot` |
| `LaserParams` | `dot_bone` (`dot`), `enabled`, `color`, `range`, `beam` |
| `StatModifier` | `stat: StatId` (`Dispersion`, `Recoil`, `ZoomFactor`, `ZoomInertion`, `MagSize`, `Weight`, `ReloadSpeed`, `Silence`, `AimSpeed`, `LaserRange`, `HitPower`, `BulletSpeed`, `FireDistance`, `Other`), `op: ModOp` (`Add`/`Mul`/`Set`), `value` — **только данные**, в бой не интегрировано |
| `LegacyMapping` | `source` (`AttachmentSystem`/`OldScheme`/`Registered`/`Unknown`), `raw_slot_type`, `raw_provided_slot_type`, `raw_nested`, `raw_slot_type_truncated`, `inherited` |

Типы креплений. Числовой `slot_type` движка отображается в id: `0` → `picatinny`, `1` → `weaver`,
`2` → `dovetail`, `3` → `g3`, `65534` → `unused`, `65535` → `none`, любое другое число → `legacy_<N>`
(`legacy_133`, `legacy_92`, ...). Значения > 65535 обрезаются как в движке (`99999` → `34463`).
Старая схема даёт отдельные mount'ы `legacy_scope`, `legacy_silencer`, `legacy_launcher`.
Встроенная таблица: `picatinny` принимает `weaver`; остальные — только себя. Сравнение вместо
жёсткого равенства чисел: `AttachmentRegistries::accepts(socket_mount, addon_mount)`.

## 2. Реестры

`registry.rs`. Все записи — в `gwe_registry::Registry` / `ListRegistry` с владельцами, порядком,
политикой конфликтов и data-патчами (как API-2a в `entry_registry.rs`):

| Реестр | Ключ | Запись |
|---|---|---|
| `AttachmentRegistry` | секция аддона | `AttachmentDef` |
| `MountTypeRegistry` | mount id | `MountTypeDef` |
| `SocketDefRegistry` | секция оружия | `WeaponSockets` |
| `AutoSlotPolicyRegistry` | (список) | `AutoSlotPolicy` |
| `ConflictGroupRegistry` | group id | `ConflictGroupDef` |
| `HudAttachRegistry` | секция аддона | `HudAttach` (visual, visual_right, bone, scale, hide/show bones, use_ortho_visual) |

`AttachmentRegistries` — бандл всех шести:

* `empty()` — пустые реестры; `with_builtins()` — плюс встроенные mount'ы и 4 политики автовыбора
  (`scope`, `lsa`, `plnk`, `default`) как `Owner::Builtin("gwe-items")`;
* `from_parsed(&ParsedAttachments)` — регистрирует распарсенные данные как builtin (mount'ы кодов,
  аддоны, сокеты оружий, HUD-записи, группы конфликтов);
* `from_configs(root: &Path)` — `ParsedAttachments::load(root)` + `from_parsed`;
* `counts() -> AttachmentCounts`, `validate() -> Vec<String>` (диагностика конфигов: неизвестные
  mount'ы, битые whitelist/дефолты, незарегистрированные группы; до 128 сообщений);
* `remove_owner(&Owner) -> OwnerRemoval` — снятие всего, что добавил аддон (builtin остаётся);
* `into_hub(&RegistryHub)` — имя `gwe-items.attachments`;
* `accepts()`, `attachment()`, `weapon()`, `mount()`, `owner_of()`, `attachment_value/mount_value/weapon_value`.

Ключи нормализуются в нижний регистр. Переопределение чужой записи идёт по политике `Registry`
(`Override` по умолчанию, конфликт пишется в `conflicts()`); `Deny` возвращает `RegistryError::Duplicate`.
`value.rs` даёт `Value`-проекции (`attachment_value`, `mount_type_value`, `socket_value`,
`weapon_sockets_value`) для `PatchLayer::apply_record("<registry>", "<id>", ...)` и реализует
`Patchable` для `AttachmentDef`, `MountTypeDef`, `WeaponSockets`, поэтому работает и прямой
`Registry::patch(id, op, ctx)` (патч типа, ломающий тип поля, отклоняется с `PatchError`, запись не
меняется). Поля проекции: `kind`, `mount`, `provides`, `weight`, `cost`, `has_ort`, `inverted`,
`mag_type`, `grip_type`, `mag_size`, `occupy_groups`, `conflict_groups`, `conflict_mode`,
`hide_bones`, `show_bones`, `sockets` (у mount'а — `name`, `accepts`, `legacy_code`; у оружия —
`use_attachment_system`, `sockets`, `defaults` строками `key=section[|ort]`, `world_offset`).

## 3. Правила установки и коды отказа

`rules.rs`: `can_attach` / `can_attach_with(..., AttachOptions)` → `Result<AttachPlan, AttachReject>`.

`AttachOptions`: `player()` (по умолчанию: замена и вытеснение разрешены), `no_evict()` (замена да,
вытеснение нет), `npc()` (слот должен быть свободен, конфликты любого режима запрещены — аналог
`CanAttachWithoutEviction`).

Порядок проверок: секция аддона и оружия → существование сокета → mount (`accepts`) → whitelist →
занятость (при `!allow_replace` → `Occupied`) → конфликтные зоны → требуемость вытесняемых слотов.

| Код (`AttachReject::code()`) | Когда |
|---|---|
| `unknown_section` | аддон или оружие не зарегистрированы |
| `unknown_socket` | сокета нет (корневого или вложенного у контейнера) |
| `mount_mismatch` | mount сокета не принимает mount аддона |
| `not_in_whitelist` | сокет имеет whitelist и секции в нём нет |
| `ort_not_supported` | запрошен `Ort::Right` у аддона без `has_ort` |
| `occupied` | сокет занят, а замена запрещена (`!allow_replace`) |
| `conflict_deny` | у новой стороны или конфликтующей узел `ConflictMode::Deny` |
| `conflict_not_detachable` | конфликтующий узел стоит в требуемом корневом слоте (`dont_detachable_slots`) |
| `conflict_not_allowed` | конфликты есть, но вытеснение выключено (`!allow_evict`) |
| `required_socket` | попытка `detach` корневого узла из обязательного слота (замена разрешена) |
| `no_free_socket` | автовыбор слота не нашёл ни одного подходящего |
| `unknown_node` | нет узла с таким `AttachId` |

Конфликтные зоны (`conflict.rs`). Дескриптор узла (`occupy`, `conflict`, `mode`) ищется по полям
независимо по цепочке: секция родителя-контейнера (вложенные аддоны) → секция оружия →
`parent_section` оружия → сама секция аддона (`attachment_*`). Внутри секции `<slot>_*` сильнее
`<addon>_*`. Пустое значение — тоже override (пустой список / режим `detach`). Конфликт симметричный:
`a.conflict ∩ b.occupy` или `a.occupy ∩ b.conflict`. При сканировании исключаются предки целевого
сокета и заменяемое поддерево; из списка вытеснения убираются узлы, у которых предок уже в списке
(`filter_evictions`). План несёт `replace` (заменяемый узел) и `evict` (вытесняемые поддеревья).

## 4. Дерево и операции

`tree.rs`: `AttachmentTree { nodes, defaults_spawned }`, `AttachNode { id, section, parent, socket,
ort, children, from_defaults }`, `SocketPath { parent: Option<AttachId>, socket }` (корень оружия —
`parent: None`), `AttachedItem` (снятый узел-предмет). `AttachmentTree::from_nodes` восстанавливает
дерево с продолжением нумерации.

`ops.rs`:

* `resolve_sockets(regs, weapon, tree, addon)` — все достижимые сокеты в детерминированном порядке:
  корневые в порядке конфига, затем вложенные в порядке дерева (узел, затем его дети).
  `SocketCandidate { path, mount, depth, occupied, can_attach, reject, replace, evict }`.
  Вложенные сокеты контейнера: явные из `AttachmentDef.sockets` плюс синтетический `slot_1` из
  `provided_slot_type` для конструктивных аддонов (`attachment`/прочие) — прицелы, ЛЦУ и глушители
  получают вложенные сокеты только если они объявлены в конфиге.
* `auto_select_slot(regs, weapon, tree, addon, options)` — выбор по `AutoSlotPolicyRegistry`:
  первая подходящая политика (`PolicyMatch`: `HasScopeTexture`, `Kind`, `SectionPrefix`, `Any`),
  шаги по порядку (`RootSocket`, `NestedSocketInPrefix`, `NestedSocket`, `OccupiedRootSocket`,
  `OccupiedNestedInPrefix`, `LastFreeRoot`, `LastFreeNested`); побеждает первый шаг с пригодным
  кандидатом. Встроенные политики — данные вместо `if`-цепочки `DeterminateParentSlotForAddon`.
* `attach(regs, weapon, tree, &plan)` — снимает заменяемый узел с детьми, затем вытесняемые
  поддеревья, затем вставляет новый узел; `AttachOutcome { node, replaced, evicted, detached, .. }`.
* `attach_to(...)` (явный сокет + `ort`), `attach_auto(...)` (автослот + `ort`).
* `detach(regs, weapon, tree, id)` — рекурсивно, дети первыми (пост-порядок), возвращает
  `DetachOutcome { detached }`; корневой узел из обязательного слота — `required_socket`.
* `replace(regs, weapon, tree, id, addon, ort)` — замена в том же сокете; при отказе старый узел и
  его дети остаются на месте. В обязательном слоте замена разрешена (слот не остаётся пустым).
* `spawn_defaults(regs, weapon, tree)` — дефолтные аддоны (`SpawnDefaultAddons`): один раз на дерево
  (`defaults_spawned`), корневые `slot_X = section` (нужен свободный сокет и прохождение whitelist),
  затем вложенные `slot_X.addon.slot_Y = section[|left|right]` по полному пути, циклами до остановки
  роста. Как в движке, дефолты идут в обход `can_attach`: несовпадение mount'а — предупреждение
  `MountMismatch`, конфликты не проверяются. Отчёты: `DefaultSpawnReport { spawned, warnings,
  already_spawned }`, коды `AttachWarning` (`mount_mismatch`, `default_section_missing`,
  `default_socket_missing`, `default_path_missing`, `default_slot_occupied`,
  `default_not_in_whitelist`).
* `ort`: `Ort::Left` по умолчанию, `Ort::Right` только при `has_ort`; `inverted` (`inverted_attachment`)
  и `hide_bones`/`show_bones` хранятся как данные для будущего рига/HUD.

## 5. Агрегация (вес, цена, «с прицелом»)

`stats.rs` — аддитивно к существующим хелперам:

* `attachment_weight(regs, tree)` — сумма `inv_weight` всех установленных аддонов (каждый узел один раз).
* `is_scoped(regs, weapon, tree)` — правило движка: есть аддон с `scope_texture`; или в корневом
  слоте с нулевым креном стоит аддон, у которого `addon_type` не `silencer`/`attachment`; или такой
  слот держит `attachment` с ребёнком не `attachment`/`silencer`.
* `main_scope_node` — первый узел с `scope_texture`, иначе первый `base_scope`/`colim_scope`, иначе
  первый scope-подобный в корневом слоте с нулевым креном. `silencer_node` — первый `silencer`.
* `attachment_cost` — к цене прибавляются только основной прицел и глушитель; цена прицела
  добавляется лишь при непустом `scopes` у оружия; если оружие «с прицелом», но основного прицела
  нет — берётся цена секции `scopes` (`wpn_addon_scope`) как `fallback_scope`.
* `hidden_weapon_bones` — `["wpn_scope"]`, пока оружие считается с прицелом (правило движка как данные).
* `stat_modifiers` / `attachment_stats` → `AttachmentStats { weight, cost, mods, scoped, main_scope,
  silencer, hidden_bones, node_count }`.

## 6. Интеграция с предметами

`state.rs`: `WeaponAttachmentState { weapon, tree }` — обёртка над деревом конкретного оружия
(`with_defaults`, `sockets`, `can_attach`, `attach`, `attach_auto`, `detach`, `replace`,
`spawn_defaults`, `weight`, `cost`, `is_scoped`, `stats`). `AttachmentStateStore` — состояния по
непрозрачному id экземпляра предмета (`BTreeMap`, детерминированный обход): `ensure`, `get`,
`get_mut`, `insert`, `remove`, `with_defaults`. `ItemRegistry`/`ItemDef`/`WeaponStats` не тронуты.

## 7. Legacy-парсер GW

`legacy.rs` (`LegacyAttachmentParser`, `ParsedAttachments`, `LtxFile`, `ParserStats`),
`legacy_util.rs` (чистые хелперы), `legacy_weapon.rs` (секции оружия).

Вход — `&[LtxFile]` (`LtxFile::parse` для фикстур, `LtxFile::load(&AssetRoot, path)` и
`ParsedAttachments::load(root)` для реальных конфигов; `#include` и `[section]:base` разворачиваются
через `gwe-assets`). `ParsedAttachments::load(root)` читает `configs/weapons/weapon_addons.ltx`,
`weapon_scopes.ltx`, `weapon_silencers.ltx`, `weapon_launchers.ltx` (с их include) и все остальные
`*.ltx` под `configs/weapons/**` кроме `weapons.ltx`, `weapon_ammo.ltx`, `weapon_sounds.ltx`,
`weapon_upgrades.ltx`, `upgrades_properties.ltx` и каталогов `upgrades`, `sound_layers`, `addons`.

Маппинг GW → модель:

| GW / xray | GWE |
|---|---|
| `[addon]`-наследник с `visual` | `AttachmentDef`, `legacy.source = AttachmentSystem` |
| `class = WP_SCOPE/WP_SILEN/WP_GLAUN` с `visual` | `AttachmentDef`, `OldScheme`, mount `legacy_scope`/`legacy_silencer`/`legacy_launcher` |
| `addon_type` | `kind` (`AddonKind`, пусто → `base_scope`) |
| `slot_type` | `mount` (число → id, >65535 обрезается, флаг `raw_slot_type_truncated`) |
| `provided_slot_type` | `provides` (+ `raw_provided_slot_type`) |
| `slot_<N> = <тип>` | вложенный сокет `slot_<N>` + `legacy.raw_nested` |
| `slot_<N>_occupy/conflict_groups/_mode` | `SocketDef.conflict` вложенного сокета |
| `<addon>_occupy/conflict_groups/_mode` в секции | `addon_overrides` (контейнер/оружие) |
| `attachment_occupy/conflict_groups/_mode` | поля `AttachmentDef` |
| `has_ort`, `visual_right` | `has_ort`, `visual_right` |
| `inverted_attachment` | `inverted` |
| `inv_weight`, `cost`, `inv_name` | `weight`, `cost`, `name_id` |
| `ammo_mag_size`, `mag_type`, `grip_type` | `mag_size`, `mag_type`, `grip_type` (+ мод `MagSize`) |
| `scope_texture` (даже `none`), `scope_zoom_factor`, `scope_zoom_factor_alt`, `scope_zoom_steps`, `scope_dynamic_zoom`, `scope_nightvision`, `scope_alive_detector`, `scope_inertion_factor`, `min_zoom_k`, `scope_reticle_sfp`, `3d_fov`, `3d_zoom_factor`, `scope_lense_fov`, `aim_z_rot` | `ScopeParams` (aim-кости по умолчанию `wpn_scope`/`wpn_scope_2`) |
| `laser_color/range/beam/status` или `addon_type = lsa` | `LaserParams` (`dot`), `dot` добавляется в `hide_bones` |
| `use_attachment_system` | `WeaponSockets.use_attachment_system` |
| `addon_slot_<name>_offset` | корневой сокет `slot_<name>`: `slot_type, x,y,z, H,P,B [, кость [, кость2]]`; нумерованные 1..N строго подряд до первого пропуска, затем именованные `bh, mag, dtk, grip, sight, tac_grip, cover, cev_up, cev_down` (список — данные `LEGACY_NAMED_SOCKETS`) |
| `addon_slot_<name>_offset_world` | `SocketDef.world` (6 чисел) |
| `addon_slot_<name>_offset_2` | `SocketDef.second_bone` (только если в строке слота есть вторая кость) |
| `parent_section` | слоты/whitelist берутся из `parent_section`, если в своей секции нет `addon_slot_1_offset` |
| `<slot>_addons` | `SocketDef.whitelist` (пусто/`none` → открыт) |
| `dont_detachable_slots` | `SocketDef.required` (только корневые) |
| `slot_X = section` | `DefaultAddon` корневой |
| `slot_X.addon.slot_Y = section[|left|right]` | `DefaultAddon` вложенный (путь) |
| `<addon>_scale`, `<addon>_offset` | `AddonAdjust` (`offset_allowed` — секция в whitelist оружия) |
| `attachment_system_offset_on_world_model` | `world_offset` (`x,y,z,kren`) |
| `scopes`, `scope_status`, `silencer_name`, `silencer_status`, `grenade_launcher_name`, `grenade_launcher_status`, `addon_flags`, `scope_x/y`, `silencer_x/y`, `grenade_launcher_x/y`, `laser_status` | `LegacyWeaponInfo` |
| старая схема | сокеты `scope`/`silencer`/`launcher` с mount `legacy_scope`/`legacy_silencer`/`legacy_launcher`: `scope` — только без `use_attachment_system`, `silencer`/`launcher` — всегда при наличии ключей (WP_SILEN/WP_GLAUN остаются на старой схеме) |

Толерантность: любая ошибка → предупреждение (`ParsedAttachments::warnings`, по умолчанию ≤128),
паники нет; отсутствующий root → пустой результат с одним предупреждением. `none`/пустая строка слота
отменяет слот молча; строка с <7 полями или нечисловыми значениями — предупреждение; `_world` не из
6 чисел — предупреждение и `None`; `_2` без второй кости — предупреждение; неизвестная секция в
дефолте — предупреждение, дефолт отбрасывается (в движке был бы `R_ASSERT`); неизвестное имя в
`dont_detachable_slots` — предупреждение; конфликтный override с неизвестной целью — предупреждение.
Пробелы вокруг запятых в списке костей допускаются (движок бы обрезал) — осознанно толерантнее.

### Покрытие реальных конфигов GW

`C:\Games\stalker\GW\GlobalWar\gamedata\configs`, тест `real_configs_parse_coverage`
(`cargo test --offline -p gwe-items --test attachments_legacy -- --nocapture`):

| Метрика | Значение |
|---|---|
| LTX-файлов | 220 |
| секций (после merge) | 992 |
| аддонов новой системы | 233 |
| аддонов старой схемы | 55 |
| секций оружия | 336 |
| оружий с `use_attachment_system` | 273 |
| оружий только со старой схемой | 63 |
| корневых сокетов | 1238 |
| вложенных сокетов (в секциях аддонов) | 10 |
| дефолтных аддонов | 236 |
| сокетов с whitelist | 9 |
| обязательных слотов (`dont_detachable_slots`) | 159 |
| аддонов с `ScopeParams` | 244 |
| аддонов с `LaserParams` | 1 |
| `has_ort` | 1 |
| `inverted_attachment` | 3 |
| конфликтных групп | 1 (`groza_upper_handle_space`) |
| предупреждений парсера | 0 |
| время загрузки | ~69 мс |

`AttachmentRegistries::from_configs`: attachments 288, mounts 74 (9 встроенных + 65 legacy-кодов),
weapon_sections 336, sockets 1238, defaults 236, policies 4, conflict_groups 1, hud_attach 288,
`validate()` — 0 диагностик.

## 8. API (кратко)

```rust
use gwe_items::attachment::*;

let parsed = ParsedAttachments::load(Path::new(r"C:\Games\stalker\GW\GlobalWar"));
let mut regs = AttachmentRegistries::from_parsed(&parsed);

let mut state = WeaponAttachmentState::with_defaults(&regs, "wpn_m4_ru556");
let candidates = state.sockets(&regs, "kobra");            // resolve_sockets
let plan = state.can_attach(&regs, "kobra", &SocketPath::root("slot_1"))?;
let out  = state.attach_auto(&regs, "kobra", Ort::Left)?;   // автослот по политикам
let det  = state.detach(&regs, out.node)?;                  // рекурсивно, дети первыми
let stats = state.stats(&regs);                             // вес, цена, scoped, mods, скрытые кости

let mut ctx = Ctx::addon(addon_id);
regs.attachments_mut().register("my_addon", AttachmentDef::new("my_addon"), &mut ctx)?;
regs.mounts_mut().patch("picatinny", PatchOp::Merge(...), &mut ctx)?;
regs.validate();
```

Свободные функции: `parse_legacy_addons(&[LtxFile])`, `load_legacy_attachments(root)`,
`resolve_sockets`, `auto_select_slot`, `can_attach`, `attach`, `attach_to`, `attach_auto`, `detach`,
`replace`, `spawn_defaults`, `resolve_socket_def`, `occupant`, `attachment_weight`,
`attachment_cost`, `is_scoped`, `main_scope_node`, `silencer_node`, `hidden_weapon_bones`,
`stat_modifiers`, `attachment_stats`, `descriptor_for`, `node_descriptor`, `scan_conflicts`,
`filter_evictions`, `conflict_groups_between`, `attachment_value`, `mount_type_value`,
`socket_value`, `weapon_sockets_value`.

## 9. Тесты

* `cargo test --offline -p gwe-items` — 49 тестов зелёные: 6 юнит-тестов модуля (маппинг кодов,
  парсинг дефолтных ключей, вложенные сокеты, `AddonKind::is_scope_like`, `Value`-roundtrip сокета и
  аддона), 9 интеграционных `tests/attachments.rs` (фикстура в стиле GW: поля парсера, реестры —
  owner/override/patch/PatchLayer/scope-очистка/hub, дефолты и рекурсия, attach/detach/replace,
  required, все коды отказа, конфликтные зоны detach/deny/not_detachable/no_evict, порядок
  `resolve_sockets`, вес/цена/scoped/кости/моды, `AttachmentStateStore`), 5 интеграционных
  `tests/attachments_legacy.rs` (реальные конфиги GW: покрытие, реестры+validate, конфликтный сценарий
  Грозы, авто-аттач и статистика RU-556, толерантность к битым строкам) и прежние 29 тестов
  (`equipment` 7, `items` 5, `registry` 5, `trade` 12) без изменений.
* `cargo test --offline -p gwe-registry` — зелёный (не менялся).
* Тесты реальных конфигов сами пропускаются с сообщением `skip: no real configs at ...`, если
  `C:\Games\stalker\GW\GlobalWar\gamedata\configs\weapons` недоступен.

## 10. Ограничения

* Сокеты вложенных аддонов в GW берутся из костей модели `slot_N`; парсер LTX костей не видит.
  В данные попадают только явные `slot_<N>`/`slot_<N>_*` (10 шт. в GW) и синтетический `slot_1` из
  `provided_slot_type` у конструктивных аддонов. Полный список вложенных сокетов появится после
  импорта скелетов (`import-xray`, A5).
* `laser_*` ключей в GW нет (только `laser_status` у оружия); `LaserParams` заполняются из
  `addon_type = lsa` (1 аддон) и из данных, зарегистрированных аддонами.
* `ScopeParams` создаётся и для конструктивных аддонов, у которых в секции есть `scope_zoom_factor`
  или `3d_*` (в GW таких много: 244 из 288). Признак «это прицел» — `ScopeParams::is_scope()`
  (`has_scope_texture`, `zoom_steps`, `zoom_dynamic`, `nightvision`, `alive_detector`, `reticle_sfp`).
* Старая схема: сокеты `scope`/`silencer`/`launcher` создаются как обычные снимаемые сокеты
  (`required = false`), т.е. поведение движка «без `use_attachment_system` аддон нельзя снять»
  осознанно не воспроизводится; старые иконные оффсеты и статусы сохранены в `LegacyWeaponInfo`.
* `fallback_scope` (цена `wpn_addon_scope`, когда оружие «с прицелом», но основного прицела нет)
  практически недостижим: `main_scope_node` всегда находит узел, если `is_scoped` истинно; правило
  оставлено как защита от рассинхрона данных.
* `mods` из парсера — производные от ключей (`Weight`, `Silence`, `ZoomFactor`, `ZoomInertion`,
  `MagSize`, `LaserRange`), а не боевые эффекты.
* Слоты оружия с `parent_section` берут только строки слотов и whitelist; `<addon>_scale/_offset`,
  дефолты и `dont_detachable_slots` из `parent_section` не читаются (как в движке).
* Нет сериализации дерева (сейвы/сеть), нет событий/хуков, нет Lua/UI.

## 11. Что осталось (следующие этапы)

* **A2/A3**: `StatModifierRegistry` и расчёт эффективных статов (`WeaponState`), магазины и
  анимации перезарядки (`mag_type`/`grip_type`), связка с `HudProfile`/`HudAttachRegistry` и
  `gwe-viewmodel` (цепочка `wpn_scope`, `aim_z_rot`, `inverted`, `dot`), скрытие костей в риге.
* **A4**: UI (контекстное меню, drag&drop, экран сборки) с показом причины отказа игроку, Lua
  (`gwe.weapons.attach/detach/tree/sockets/can_attach/conflicts`), хуки `on_attach_before/after`,
  `on_detach`, `on_conflict_resolved`, событие `attachment_changed`, сейвы (версия + миграции,
  валидация при загрузке, возврат предмета в инвентарь, `attachment_dropped`) и сеть
  (`AttachIntent`/`DetachIntent`).
* **A5**: SDK-редактор сокетов, `import-xray` (кости `slot_N`/`addon_*` → `SocketDef`), миграция
  контента, полный legacy-адаптер старых аддонов.
* Диагностика: отчёт `gwe-addon` по покрытию парсера (сейчас счётчики доступны через `ParserStats` и
  `validate()`).
