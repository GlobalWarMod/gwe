# 46-матрица. Детальная пофичевая матрица «xray-16 → GWE»

> **Статус на 28.12.2026 — Реализовано** · [Сводка](README.md#status) · `becdfb2`
>
> Матрица 218 возможностей завершена как исторический срез. Строки о story-id, прицеливании и второй руке обновлены по существу в 47, 48, 50 и 96.
>
> **Границы реализации**
>
> Дерево обвесов представлено в данных. Полная интеграция с HUD, сюжетные и социальные системы остаются открытыми.
>
> Проверено по [`viewmodel/solver.rs:343`](../crates/gwe-viewmodel/src/solver.rs#L343), [`app/viewmodel_app/hands.rs:1020`](../crates/gwe-app/src/viewmodel_app/hands.rs#L1020).

Спутник [46-xray16-gameplay-brief.md](46-xray16-gameplay-brief.md) (§2 — сводка по доменам,
§3 — разбор). Столбцы:

- **Фича** — что умеет движок/контент.
- **xray-16** — файлы/классы/ключи как доказательство (`[GW-скрипт]` / `[GW-конфиг]` — фича
  скриптов/конфигов мода, не движка).
- **GWE** — `ЕСТЬ` / `ЧАСТИЧНО` / `НЕТ` / `НЕ БЕРЁМ` + крейт/функция.
- **Увер.** — `В` (читал код/конфиг), `С` (по вики/имени/списку), `Н` (предположение).
- **Рекомендация** — что и как делать в GWE (своя реализация).
- **С** — сложность `S`/`M`/`L`/`XL`; **П** — приоритет `P0`/`P1`/`P2`.

Всего строк: 218.

## 3.1. Персонаж / актор (14)

| № | Фича | xray-16 | GWE | Увер. | Рекомендация | С | П |
|---|---|---|---|---|---|---|---|
| 1 | Здоровье/смерть | `EntityCondition::ChangeHealth`, `m_fLastChanceHealth`; `Agent`-аналог | ЧАСТИЧНО: `gwe-sim/combat.rs` `Agent::hp`, `combat_kill` | В | `ActorCondition.hp` + единый `apply_hit` | S | P0 |
| 2 | Раны по костям | `Wound.h/.cpp` (`CWound`, `AddWound`, `ConditionHit`), `ActorCondition_script` `wound_for_each` | НЕТ | В | `Wound { bone, kind, size, blood }` (визуал/кровотечение) | M | P1 |
| 3 | Кровотечение | `ChangeBleeding`, `UpdateWounds`, `m_condition_flags` (`eCriticalBleedingSpeed`) | НЕТ | В | `ActorCondition.bleeding` + тик | S | P1 |
| 4 | Радиация | `ChangeRadiation`, `UpdateRadiation`, `GetZoneMaxPower` | НЕТ | В | `ActorCondition.radiation` + зоны (3.6) | S | P1 |
| 5 | Пси-здоровье | `ChangePsyHealth`, `UpdatePsyHealth` | НЕТ | В | `ActorCondition.psy` | S | P1 |
| 6 | Стамина/сила | `ChangePower`, `GetPower`, `CActorCondition` | ЧАСТИЧНО: `HudModel.stamina` статична | В | расход/реген по движению, штрафы | S | P0 |
| 7 | Сытость | `ChangeSatiety`, `UpdateSatiety` | НЕТ | В | `ActorCondition.satiety` + еда (3.2) | S | P1 |
| 8 | Алкоголь | `ChangeAlcohol` | НЕТ | В | `ActorCondition.alcohol` | S | P2 |
| 9 | Мораль | `ChangeEntityMorale`, `SetEntityMorale` | НЕТ | В | `ActorCondition.morale` (влияет на AI) | S | P2 |
| 10 | Бустеры (временные модификаторы) | `EBoostParams` (`boost_health_restore`…`boost_wound_immunity`), `ApplyBooster_script`, `BoosterForEach` | НЕТ | В | `Booster` + `StatModifierRegistry` | S | P1 |
| 11 | Иммунитеты/броня | `CHitImmunity`, `hit_immunity.cpp`, `BoneProtections.cpp`, `HitOutfitEffect` | ЧАСТИЧНО: `gwe-items::Protection` из конфигов, не применяется | В | `apply_hit`: иммунитеты → броня по кости → тип урона | M | P0 |
| 12 | Аутфиты/шлем/рюкзак | `CustomOutfit`, `CHelmet`, `CBackpack`, `ExoOutfit`, `ScientificOutfit`, `MilitaryOutfit`, `StalkerOutfit` | ЧАСТИЧНО: `EquipmentState` (слоты 0–13) | В | `OutfitDef` + модификаторы + особые правила классов | M | P0 |
| 13 | Слоты артефактов у аутфита | `CustomOutfit::m_artefact_count`, `prop_artefact` | НЕТ | В | `OutfitDef.artefact_slots` | S | P1 |
| 14 | Постпроцесс-эффекторы | `ActorEffector` (`CEffectorPP`), `SleepEffector`, `EffectorFall/Shot/ZoomInertion/Bobbing`, `PostprocessAnimator` | НЕТ | В | `EffectId` + источники (радиация/пси/сон/удар), рендер — отдельно | M | P1 |

## 3.2. Инвентарь и предметы (10)

| № | Фича | xray-16 | GWE | Увер. | Рекомендация | С | П |
|---|---|---|---|---|---|---|---|
| 15 | Инстансы предметов | `CInventoryItem` (`m_condition`, save/load), `CInventoryItemObject` | ЧАСТИЧНО: `Inventory` — стеки `{section, count}` | В | `ItemInstance` (`ItemId`, condition, upgrades, attachments, ammo, uses, user_data) | M | P0 |
| 16 | Слоты экипировки | `Inventory.h` (`CInventory`, `CInventorySlot`), `KNIFE_SLOT`, `INV_SLOT_2/3`, `GRENADE_SLOT`, `BOLT_SLOT`, `SlotIsPersistent`, `BlockSlot` | ЕСТЬ: `slot_from_config`/`slot_name` 0–13, `EquipmentState` | В | `SlotDef` + правила совместимости | S | P0 |
| 17 | Рюкзак и вес | `Inventory::Ruck`, `additional_inventory_weight` | ЧАСТИЧНО: `Inventory::total_weight` | В | `max_weight` + модификаторы + штраф скорости | S | P0 |
| 18 | Пояс/артефакты | `Inventory::Belt`, `attachable_item.cpp` | НЕТ | С | слоты пояса (`OutfitDef.artefact_slots`) | S | P1 |
| 19 | Быстрое переключение | `inventory_quickswitch.cpp` (`GetPriorityGroup`, `ActivateNextItemInActiveSlot`) | НЕТ | В | quick-switch по слотам/приоритетам | S | P1 |
| 20 | Контейнеры/ящики | `CInventoryBox`, `MPPlayersBag` | НЕТ | В | `InventoryBox` + контейнер в `ItemInstanceTable` | M | P1 |
| 21 | Использование расходников | `eatable_item.cpp` (`SetRemainingUses`), `medkit.cpp`, `antirad.cpp`, `FoodItem.cpp` | НЕТ | В | `UseEffect` в `ItemDef`, `Inventory::use` | S | P0 |
| 22 | Подбор/выброс | `CPhysicItem`, `WorldItem` | ЧАСТИЧНО: подбор по `E` (`items_app.rs`) | В | выброс → динамическое тело; подбор → инстанс | S | P1 |
| 23 | Износ предметов | `DamagableItem`, `m_condition` | НЕТ | В | `ItemInstance.condition` | S | P1 |
| 24 | Инвентарь NPC/торговца | `CInventoryOwner`, `CInventory`, `transfer` | ЧАСТИЧНО: `TradeMarket.stock` | В | `Inventory` на NPC + передача | M | P1 |

## 3.3. Система оружия (16)

| № | Фича | xray-16 | GWE | Увер. | Рекомендация | С | П |
|---|---|---|---|---|---|---|---|
| 25 | Классы оружия | `Weapon.h` + `Weapon*.cpp`, `class = WP_*` | ЧАСТИЧНО: `ItemKind::Weapon`, `class` token | В | `WeaponDef` + `kind` (открытый) | M | P0 |
| 26 | Режимы огня | `fire_modes = 1, -1`, `m_iQueueSize`, `SingleShotMode()` | НЕТ: `ShotManager` — один интервал | В | `FireMode { Single, Queue(n), Auto }` + переключение | S | P0 |
| 27 | Магазин/патрон/калибр | `ammo_class`, `ammo_mag_size`, `ammo_elapsed`, `CWeaponAmmo` | ЧАСТИЧНО: `ShotWeaponConfig` (маг 30/запас 90), `WeaponStats` | В | `WeaponState.ammo_elapsed/ammo_section` + `AmmoDef` | M | P0 |
| 28 | Перезарядка (tri-state) | `m_bTriStateReload`, `m_sub_state`, `anm_reload*` | ЧАСТИЧНО: фикс. 2 с | В | перезарядка по событиям анимаций (3.5) | M | P0 |
| 29 | Разброс | `CWeaponDispersion`, `fire_dispersion_base`, `fire_dispersion_condition_factor`, `PDM_disp_*` | ЧАСТИЧНО: `spread_deg = 0.6` константа | В | формула из `WeaponDef` + condition + стойка/движение | M | P0 |
| 30 | Отдача | `cam_dispersion*`, `cam_max_angle*`, `zoom_cam_*`, `CameraRecoil`, `EffectorShotX` | ЧАСТИЧНО: `recoil` константы | В | формула + сброс + камерный эффект | M | P0 |
| 31 | Прицеливание/зум | `IsZoomed`, `zoom_enabled`, `scope_zoom_factor`, `scope_texture`, `3d_fov`, `scope_reticle_sfp`, `scope_inertion_factor`, `min_zoom_k`, `scope_nightvision`, `scope_alive_detector`, `zoom_dof` | НЕТ | В | `ZoomState` + `ZoomParams` | M | P0 |
| 32 | Второй зум | `IsSecondZoomed`, `EWeaponLatestZoom`, `wpn_scope_2`, `scope_dynamic_zoom`, `scope_zoom_steps` | НЕТ | В | `ZoomState::Second`, колесо мыши | S | P1 |
| 33 | Подствольник | `CWeaponMagazinedWGrenade`, `GrenadeLauncher`, `grenade_class`, `launch_speed`, `fire_point2` | НЕТ | В | режим `Gl` + отдельный магазин/патрон | M | P1 |
| 34 | Гранаты/снаряды | `CGrenade`, `RGD5`, `F1`, `CExplosive`, `DelayedActionFuse`, `CMissile`, `CRocketLauncher` | НЕТ | В | `Throwable` + `Explode` + `ExplosionRegistry` | M | P1 |
| 35 | Ближний бой | `CWeaponKnife` (`fire_distance`, `hit_power`, `hit_impulse`) | НЕТ | В | `MeleeAction` + анимация | S | P1 |
| 36 | Клины/износ оружия | `misfire_probability`, `misfire_start/end_*`, `condition_shot_dec`, `CheckForMisfire`, `bClearJamOnly`, `anm_reload_misfire` | НЕТ | В | `condition`, `misfire`, `anm_reload_misfire` | M | P1 |
| 37 | Апгрейды (дерево/группы) | `inventory_upgrade*.cpp` (`Root`, `Group`, `Property`, `Manager`), `upgrade_scheme`, `installed_upgrades` | ЧАСТИЧНО: `UpgradeCatalog` (данные), `EquipmentState.upgrades` | В | рантайм-применение дельт + пререквизиты + установка у техника | M | P0 |
| 38 | Свойства апгрейдов | `upgrades_properties.ltx` (≈40 `prop_*`: `prop_rpm`, `prop_recoil`, `prop_3xfire`, `prop_autofire`, `prop_ammo_size`, `prop_scope_attach`, `prop_grenade_launcher`, `prop_silencer`, `prop_reliability`, `prop_dispersion`, `prop_bullet_speed`, `prop_calibre`, …) | ЧАСТИЧНО: дельты эффектов в каталоге | В | `UpgradeEffectRegistry` (открытый) | S | P1 |
| 39 | Иконки/позиции аддонов на иконке | `scope_x/scope_y`, `silencer_x/y`, `grenade_launcher_x/y`, `weapon_inv_icon.cpp` | НЕТ | С | UI-иконки (3.11/UI) | S | P2 |
| 40 | Звуки оружия | `snd_shoot/1/2`, `snd_silncer_shot*`, `snd_reload[_empty]`, `snd_draw/holster`, `snd_empty`, `sound_layers/` | ЧАСТИЧНО: `audio_app` (шаги/выстрелы) | В | `ShotEvent` → `gwe-sound` (варианты/слои) | S | P0 |

## 3.4. Система аттачей (26)

| № | Фича | xray-16 | GWE | Увер. | Рекомендация | С | П |
|---|---|---|---|---|---|---|---|
| 41 | Включение системы | `use_attachment_system` (`Weapon.cpp:675`) | НЕТ | В | `WeaponDef.attachment_system` + legacy-адаптер | S | P0 |
| 42 | Нумерованные корневые слоты | `addon_slot_N_offset` → `slot_N` (`GetAddonSlotLines`, `Weapon.cpp:2937-2962`) | НЕТ | В | `SocketDef` (открытый `SocketId`) | S | P0 |
| 43 | Именованные слоты | фиксированный список `bh, mag, dtk, grip, sight, tac_grip, cover, cev_up, cev_down` (там же) | НЕТ | В | `SocketId` из данных (не список в коде) | S | P0 |
| 44 | Формат строки слота | `LoadAddonSlosts` (`Weapon.cpp:2964-3095`): `slot_type,x,y,z,rotH,rotP,rotB[,bone[,bone2]]` | НЕТ | В | парсер `SocketDef` + валидатор | S | P0 |
| 45 | World-трансформа слота | `addon_slot_*_offset_world` | НЕТ | В | `SocketDef.world` (для всех уровней, не только корневых) | S | P1 |
| 46 | Вторая кость/копия | `_offset_2`, `bone2` (`magazine,magazine2`) | НЕТ | В | `SocketDef.second_bone` | S | P1 |
| 47 | Кости `addon_*` в модели | исключение из анимаций (`SkeletonMotions.cpp`/`SkeletonAnimated.cpp` — по вики), bind-поза | НЕТ | С | `BoneRef` + игнор в `gwe-anim`, наследование трансформа | S | P1 |
| 48 | Вложенные слоты аддона | кости `slot_N` подряд, `provided_slot_type`, `slot_<N>` в секции аддона | НЕТ | В | `AttachmentDef.sockets` (данные; кости — источник при импорте) | M | P0 |
| 49 | Типы креплений | `EWeaponAddonSlotType { ePicatinny, eWeaver, eDovetail, eG3, eNone }` (`Weapon.h:493-501`), строгое равенство u16 | НЕТ | В | `MountTypeRegistry` + `accepts` | S | P0 |
| 50 | Белый список слота | `<slot>_addons`, `IsAddonAllowedInSlot` (`Weapon.cpp:3098-3114`) | НЕТ | В | `SocketDef.whitelist` (для любых слотов) | S | P1 |
| 51 | Сдвиг/масштаб аддона в оружии | `<addon>_scale`, `<addon>_offset` (`m_addon_section_offsets`) | НЕТ | В | override в `WeaponDef` | S | P1 |
| 52 | `addon_type` | `base_scope`, `colim_scope`, `lsa`, `attachment`, `silencer`; `mainScopeSlotIsBusy`, `weapon_is_scope()` | НЕТ | В | `AddonKindId` (открытый) + правила из данных | S | P0 |
| 53 | Ориентация L/R | `has_ort`, `visual_right`, суффикс `left`/`right` в дефолтах | НЕТ | В | `Ort` + `visual_right` | S | P2 |
| 54 | Дефолтные аддоны | `SpawnDefaultAddons` (`Weapon.cpp:3146-3278`), `default_addons_was_loaded`, ключи-пути `slot_X.<addon>.<slot>` | НЕТ | В | `defaults_spawned` + ключи-пути; с проверками (не в обход `CanAttach`) | M | P1 |
| 55 | Неснимаемые слоты | `dont_detachable_slots`, `IsAddonCanBeDetached` | НЕТ | В | `SocketDef.required` | S | P1 |
| 56 | Замена занятого слота | `ResolveAddonConflictsBeforeAttach`, `CanReplaceAddonInSlot`, `CheckAddonConflicts` | НЕТ | В | `AttachPlan { replaced, detached }` | M | P1 |
| 57 | Рекурсивный detach | `CWeaponMagazined::Detach` (`WeaponMagazined.h:102-109`), дети → предметы в инвентарь | НЕТ | В | `detach(id)` рекурсивно | S | P0 |
| 58 | Конфликтные зоны | `attachment_occupy/conflict_groups`, `attachment_conflict_mode`, `<slot>_*`/`<addon>_*` override, `GetAddonConflictDesc`, `CollectAddonConflicts`, `CanAttachWithoutEviction` | НЕТ | В | `ConflictGroupRegistry` + адресные override | M | P1 |
| 59 | Магазины | `slot_mag`, `ammo_mag_size`, `mag_type`, `grip_type`, анимации `anm_reload_<mag_type>_N` | НЕТ | В | `mods` (`MagSize`) + селектор клипа (3.5) | M | P1 |
| 60 | Вес/цена аддонов | `inv_weight` аддонов, цена основного прицела/глушителя, `scopes = wpn_addon_scope` | ЧАСТИЧНО: вес/цена предметов | В | агрегация в `ItemInstance`/торговле | S | P1 |
| 61 | Точка прицела/ЛЦУ аддона и **авто-оффсет к центру** | кости `wpn_scope`, `wpn_scope_2`, `dot`; `IsAddonSuitableForZoom`, `SwitchZoomableAddon`; `CWeapon::get_aim_offset_to_center`/`calc_aim_addon_offset` (`Weapon.cpp:6093-6343`) — HUD сдвигается так, чтобы `wpn_scope` лёг точно в центр экрана | НЕТ | В | `ScopeParams.aim_point`, `LaserParams.dot`; `gwe-viewmodel::aim_offset_to_center` (своя математика: проекция кости в NDC-центр, цепочка оружие→кость→аддон→`wpn_scope`, `wpn_scope_2`, поправки, плавный переход) | M | P0 |
| 62 | Lua-экспорт аттачей | `weapon_addon_attach`, `weapon_addon_detach`, `weapon_is_scope`, `weapon_set_scope/get_scope` (`script_game_object_script3.cpp:505-530`) | НЕТ | В | `gwe.weapons.*` + `on_attach_*` хуки (в xray API дерева нет — сделать сразу) | M | P1 |
| 63 | UI: контекстное меню/драг-дроп | `ui/UIActorMenuInventory.cpp`, `DeterminateParentSlotForAddon`, `ui_st_inventory.xml` (`slot_1..slot_16`, `slot_mag`…) | НЕТ | В | экраны `gwe-ui` + `AutoSlotPolicyRegistry` | M | P1 |
| 64 | Автоприкрепление у NPC | `gm_armament.script` (формат `wpn_x` + аддоны через `\|`), `on_after_take_scope`, `CanAttachWithoutEviction` | НЕТ | В | `AutoAttachPolicy` (данные) | S | P2 |
| 65 | Хранение дерева в сейве | `CWeapon::save/load` (секция, addon_type, slot, ort, id, parent_id, has_scope_texture, provided_slot_type, has_ort, scope_dynamic_zoom, ammo_mag_size, was_inited_in_default_slots) | НЕТ | В | `AttachmentTree` в `ItemInstance`; при ошибке — вернуть предмет, не терять | M | P0 |
| 66 | Legacy-схема | `addon_flags`, `scopes`, `silencer_name`, `grenade_launcher_name`, `scope_status/silencer_status/grenade_launcher_status`; `WP_SILEN`/`WP_GLAUN` всегда по старой схеме | НЕТ | В | `LegacyAddonAdapter` (один сокет `legacy_*`) | M | P1 |

## 3.5. HUD и руки игрока (15)

| № | Фича | xray-16 | GWE | Увер. | Рекомендация | С | П |
|---|---|---|---|---|---|---|---|
| 67 | Риг рук | `player_hud` (`player_hud.h/.cpp`): `m_model`, `m_model_2/3` (rest-позы), `m_transform/m_second_transform/m_rest_transform`, `m_ancors`, `m_attached_item`, `m_pool`, `calc_transform` | НЕТ | В | `HudRig` (один на игрока) | L | P0 |
| 68 | HUD-секция предмета/оффсеты | `hud_item_measures` (`player_hud.h:47-90`), ключи `hands_position`, `item_position`, `aim_hud_offset_*` (`player_hud.cpp:487-593`) | НЕТ | В | `HudProfile` (данные) + парсер | M | P0 |
| 69 | 5 состояний рук | `m_hands_offset[2][5]` (base/aim/GL/correct/alt) | НЕТ | В | `HudProfile.hands[5]` | S | P0 |
| 70 | 16:9 / 4:3 | суффикс `_16x9` | НЕТ | В | `aspect`-профиль (без суффиксов в ключах) | S | P1 |
| 71 | Якоря `ancor_N` / `attach_place_idx` | `load_ancors` (`player_hud.cpp:1200-1207`), `attach_place_idx` (743, 977) | НЕТ | В | `anchors: Vec<BoneId>` + `HudSlotId` | S | P0 |
| 72 | Второй риг (offhand/детектор) | `g_player_hud[1]` (`Level.cpp:215-218`, `Actor.cpp:1324-1398`), скрытие `l_clavicle` | НЕТ | В | `HudSlotRegistry` (main/offhand) внутри одного рига | M | P1 |
| 73 | Модель рук по костюму | `player_hud_section`, `actor_hud_05`, `wpn_hand` | НЕТ | С | `HandsModel` из `OutfitDef` | S | P2 |
| 74 | HUD-анимации `anm_*` | `HudItem.cpp`, `WeaponMagazined*.cpp`, `player_hud.cpp` (`isHUDAnimationExist`, `WhichHUDAnimationExist`) | НЕТ | В | `HudAnimDef` + `AnimPlayer` (руки+предмет) | L | P0 |
| 75 | Состояния предмета в руках | `EHudStates { eHidden, eIdle, eShowing, eHiding, eBore }` (`HudItem.h:20-26`) | НЕТ | В | `HudItemState` + переходы | S | P0 |
| 76 | Пинок выстрела в прицеле | `apply_shot_aim_kick`, `shot_aim_kick_weight`, `shot_aim_hud_factor/kick_time/kick_fade`, cvar'ы `hud_shot_aim_*` | НЕТ | В | additive-слой + cvar'ы | M | P1 |
| 77 | Инерция/покачивание | `inertion_params` (`hud_item_measures`), `EffectorBobbing`, `EffectorZoomInertion`, `CameraLook` | ЧАСТИЧНО: камера, без покачивания | В | `InertionState` + cvar'ы | M | P1 |
| 78 | Точки вылета/гильз | `fire_point/fire_bone`, `fire_point2/fire_bone2`, `shell_point/shell_bone` (ассерты парами) | НЕТ | В | `PointOnBone` в `HudProfile` | S | P0 |
| 79 | HUD-камера/проход/FOV | `Cameras().hud_camera_Matrix`, `render_hud` (`Actor.cpp:1742`), `hud_fov` | НЕТ | В | HUD-проход в `gwe-render` (камера, near-plane, FOV) | M | P0 |
| 80 | Hud Tuner (редактор) | `CHudTuner` (`player_hud_tune.h/.cpp`), режимы `HUD_POS`…`ARTEFACT_POINT_ROT`, `m_weapon_slots`, `m_addon_weapon_tunes` | НЕТ | В | SDK-панель (ImGui, план 31) + копирование LTX | M | P1 |
| 81 | Кроссфейд/скрытие прицела | `zoom_hide_crosshair` | ЧАСТИЧНО: `HudModel.crosshair` bool | В | флаг профиля → скрытие в UI | S | P1 |

## 3.6. Детекторы, артефакты, аномалии, зоны (10)

| № | Фича | xray-16 | GWE | Увер. | Рекомендация | С | П |
|---|---|---|---|---|---|---|---|
| 82 | Зоны с состояниями | `CCustomZone` (`EZoneState` Idle/Awaking/Blowout/Accumulate/Disabled, `EZoneFlags`, `SwitchZoneState`, `AffectObjects`) | НЕТ | В | `ZoneVolume` + `sim/zones` | M | P1 |
| 83 | Типы аномалий/хиты | `CAnomalousZone`, `CAmebaZone`, `CMincer`, `CTorridZone`, `CMosquitoBald`, `CGraviZone`, `CNoGravityZone`, `CRadioactiveZone`, `CFryupZone`, `CHairsZone`, `CTeleWhirlwind`, `CZoneVisual`, `CZoneCampfire` | НЕТ | В | `ZoneKindRegistry` (данные + скрипт) | M | P1 |
| 84 | Влияние на актора | `ALife::EInfluenceType`, `CActorCondition::GetZoneMaxPower` | НЕТ | В | `InfluenceType` + `StatModifier` | S | P1 |
| 85 | Спавн артефактов в зонах | `eSpawnBlowoutArtefacts` | НЕТ | С | `artefact_spawn: SpawnTableRef` | S | P1 |
| 86 | Артефакты (пассивные эффекты) | `CArtefact` + подклассы (`GraviArtifact`, `MercuryBall`, …) | НЕТ | В | `ArtefactDef.mods` + слот пояса | M | P1 |
| 87 | Активация артефактов | `ActivateArtefact`, `SArtefactActivation` (`artefact_activation.cpp`) | НЕТ | В | `ActivationDef` | S | P2 |
| 88 | Детекторы | `CCustomDetector` (`CAfList m_artefacts`, `EDetectorFastModes`, `ToggleDetector`), `CSimpleDetector`, `CAdvancedDetector`, `CEliteDetector` | НЕТ | В | `DetectorDef` + HUD/звук + offhand | M | P1 |
| 89 | Болт | `CBolt`, `BOLT_SLOT` (`CustomDetector.cpp:57-65`) | НЕТ | В | `Throwable { activates_zones: true }` | S | P1 |
| 90 | Рестрикторы/зоны-объёмы | `space_restrictor`, `space_restriction*`, `restricted_object` | ЧАСТИЧНО: `WaterField`/`FoliageField` (поля замедления) | В | `RestrictorVolume` + `on_area_enter/exit` | M | P1 |
| 91 | Эффектор зоны | `zone_effector.cpp` (`CZoneEffector`) | НЕТ | В | `EffectId` (3.1 №14) | S | P2 |

## 3.7. Физические объекты, гранаты, взаимодействие (8)

| № | Фича | xray-16 | GWE | Увер. | Рекомендация | С | П |
|---|---|---|---|---|---|---|---|
| 92 | Физ. предметы | `CPhysicItem`, `PhysicsShellHolder`, `PHSkeleton` | ЧАСТИЧНО: `WorldItem`, динамических тел в `WorldSim` нет | В | `Throwable`/`PhysItem` (динамические тела) | M | P1 |
| 93 | Взрывы | `CExplosive`, `CDelayedActionFuse` | НЕТ | В | `ExplosionRegistry` + `apply_hit` по радиусу | M | P1 |
| 94 | Ящики/тайники | `CInventoryBox` | НЕТ | В | `InventoryBox` (контейнер) | S | P1 |
| 95 | Двери | `doors*.cpp` (`doors_actor`, `doors_door`, `doors_manager`) | НЕТ | С | `Door` + `use` + анимация | M | P2 |
| 96 | Лестницы/укрытия | `ClimableObject`, `smart_cover_object` | НЕТ | С | `Climbable`, `Cover` | M | P2 |
| 97 | Стационарные орудия | `CWeaponStatMgun`, `holder_custom`, `ActorMountedWeapon` | НЕТ | С | `MountedWeapon` + `InputSink` | M | P2 |
| 98 | Свет/фонарь | `CTorch` (`Torch.h/.cpp`), `HangingLamp`, `searchlight` | НЕТ | В | `LightItem` (слот `torch`) + рендер | S | P2 |
| 99 | Разрушаемые объекты | `CBreakableObject`, `CDestroyablePhysicsObject`, `PHDestroyable` | НЕТ | С | `Destructible` | M | P2 |

## 3.8. Торговля (9)

| № | Фича | xray-16 | GWE | Увер. | Рекомендация | С | П |
|---|---|---|---|---|---|---|---|
| 100 | Ассортимент/вайтлист | `trade.h`, `trader.ltx`, `CPurchaseList` | ЕСТЬ: `TradeDb` (70 торговцев/6596 позиций/120 724 вайтлиста), `TradeMarket` | В | сохранить | S | P1 |
| 101 | Цена/скидки | `CTrade::GetItemPrice`, `CTradeFactors`, `DiscountDef` | ЕСТЬ частично: `quote/buy/sell`, `discounts` | В | `TradeFactorRegistry` (данные) | M | P1 |
| 102 | Цена от отношения | `CTradeFactors(friend_factor, enemy_factor)` | НЕТ | В | фактор из `RelationState` (3.12) | S | P1 |
| 103 | Цена от состояния/апгрейдов/аддонов | `CInventoryItem::Cost()`, `m_condition` | ЧАСТИЧНО: `sell_with_condition` | В | через `ItemInstance` | S | P1 |
| 104 | Лимиты торговца | `player_account`, `CPurchaseList::deficit` | ЧАСТИЧНО: `max_weight`, `stock` | В | деньги/вес/количество | S | P1 |
| 105 | Ремонт у техника | `repair_type` (`[GW-конфиг]`), `DamagableItem` | НЕТ | С | `RepairService` (стоимость по состоянию) | M | P1 |
| 106 | Установка апгрейдов у техника | `inventory_upgrade_manager`, `can_install_upgrade` | ЧАСТИЧНО: `gwe.actor.apply_upgrade` | В | `InstallUpgrade` + пререквизиты | S | P1 |
| 107 | Хук цены | (GWP: hooks) | НЕТ | С | `on_trade_price` (план 45 §4.1) | S | P1 |
| 108 | UI торговли | `ui/UIActorMenu*` | НЕТ | С | экран `gwe-ui` | M | P1 |

## 3.9. Диалоги и инфопорции (8)

| № | Фича | xray-16 | GWE | Увер. | Рекомендация | С | П |
|---|---|---|---|---|---|---|---|
| 109 | Граф фраз | `CPhraseDialog`, `CPhrase` | ЕСТЬ: `DialogDb`/`DialogSession` (87 XML/841 диалог/4445 фраз) | В | сохранить | S | P1 |
| 110 | Условия/действия фраз | `CPhraseScript`, `PhraseDialog_script.cpp` | ЕСТЬ частично: `DialogCondition`/`DialogAction` (лимит 128) | В | именованные предикаты/эффекты | M | P1 |
| 111 | Инфопорции | `CInfoPortion`, `CInfoDocument` | ЧАСТИЧНО: `has_info` в условиях | В | `InfoSet` persistent + `InfoPortionRegistry` | M | P1 |
| 112 | Профили NPC | `profile_store.cpp`, `character_desc*.xml` | ЕСТЬ: профили в `DialogDb` | В | сохранить | S | P1 |
| 113 | Реплики NPC | `CPhraseDialogManager`, `CAI_PhraseDialogManager`, `actor_communication.cpp` | НЕТ | В | `NpcPhraseManager` | S | P2 |
| 114 | Озвучка фраз | (скрипты, `script_sound`) | НЕТ | С | `VoiceId` у фразы + субтитры | M | P2 |
| 115 | Запуск диалога из мира | `xr_dialogs.script`, `dialogs.script` | ЧАСТИЧНО: `dialog_app.rs` (`--dialog`) | В | `gwe.dialogs.start(npc, dialog)` | S | P1 |
| 116 | Хуки диалога | — | НЕТ | В | `on_dialog_open/choose/close` | S | P1 |

## 3.10. Задания, квесты, стори-логика, триггеры (12)

| № | Фича | xray-16 | GWE | Увер. | Рекомендация | С | П |
|---|---|---|---|---|---|---|---|
| 117 | Задача и цели | `SGameTaskObjective`, `CGameTask` (`GameTask.h`), `m_Objectives` | НЕТ | В | `QuestDef` + `ObjectiveDef` | L | P1 |
| 118 | Менеджер задач | `CGameTaskManager` (`GametaskManager.h`) | НЕТ | В | `QuestLog` (активные/завершённые/проваленные) | M | P1 |
| 119 | Типы задач | `ETaskType` (сюжетные/дополнительные) | НЕТ | В | `QuestKind` | S | P1 |
| 120 | Таймеры задач | `m_ReceiveTime`, `m_FinishTime`, `m_TimeToComplete` | НЕТ | В | `time_limit` по тикам | S | P1 |
| 121 | Маркеры на карте | `set_map_location`, `set_map_object_id`, `set_map_hint`, `change_map_location`, `remove_map_locations` (`GameTask_script.cpp`) | НЕТ | В | `MapSpotDef` (3.11) | M | P1 |
| 122 | Награды/завершение | `add_complete_info/func`, `add_on_complete_info/func`, `add_fail_info/func` | НЕТ | В | `EffectRef` (`EffectRegistry`) | S | P1 |
| 123 | Статьи из задач | `set_article_id`, `set_article_key` | НЕТ | В | `article: ArticleId` | S | P1 |
| 124 | Триггеры-объёмы | `space_restrictor` + `RegisterScriptCallback` | НЕТ | В | `TriggerVolume` (план 45 §4.5) | M | P1 |
| 125 | Стори-ид объектов | `CALifeStoryRegistry` (`alife_story_registry.h`) | НЕТ | В | `StoryObjectRegistry` | M | P1 |
| 126 | Стори-логика (схемы) | `xr_logic.script`, `xr_conditions.script` (99 КБ), `xr_effects.script` (151 КБ), `xr_actions.script`, `xr_info.script` | ЧАСТИЧНО: `gwe-ai::scheme` | В | `ConditionRegistry`/`EffectRegistry` + адаптер `xr_*` | L | P1 |
| 127 | Сценарии/сцены | `state_mgr_scenario.script`, `xr_meet.script`, `state_mgr_pri_a15.script` | НЕТ | С | `ScenarioRegistry` | L | P2 |
| 128 | Квесты в аддонах | `gwd_quests` (gw-site) | НЕТ | С | `gwe.quests.register(def)` | S | P1 |

## 3.11. PDA (12)

| № | Фича | xray-16 | GWE | Увер. | Рекомендация | С | П |
|---|---|---|---|---|---|---|---|
| 129 | Карта/споты | `map_manager.cpp`, `CMapLocation`, `CMapSpot`, `CMapSpotPointer`, `map_script.cpp` | НЕТ | В | `MapSpot` + слои + `MapMarkerRegistry` | L | P1 |
| 130 | Туман войны | `LevelFogOfWar` | НЕТ | С | `FogOfWar` | M | P2 |
| 131 | Контакты | `CPda` (`m_active_contacts`, `UpdateActiveContacts`, `ActiveContactsNum`) | НЕТ | В | вычисляемые контакты из ALife/пузыря | S | P1 |
| 132 | Энциклопедия | `CEncyclopediaArticle`, `encyclopedia_article_defs.h` | НЕТ | В | `ArticleRegistry` + `discovered` | M | P1 |
| 133 | Новости | `CGameNews`, `zone_surge_news.script` `[GW-скрипт]` | НЕТ | В | `NewsItem` по событиям | S | P2 |
| 134 | Статистика | `CActorStatisticMgr`, `actor_statistic_defs.h`, `xr_statistic.script` | НЕТ | В | `StatRegistry` + счётчики | M | P1 |
| 135 | Ранг/репутация | `character_rank.h`, `character_reputation.h` | НЕТ | В | rank/reputation в `RelationState` | S | P1 |
| 136 | Достижения | `gw_achievements_{defs,main,sources,store,ui}.script` `[GW-скрипт]` | НЕТ | В | `AchievementRegistry` (движковая подсистема + данные) | M | P2 |
| 137 | Радио | `trx_radio.script`, `ui_pda_radio_tab.script` `[GW-скрипт]` | НЕТ | В | вкладка + плейлист (`gwe-sound`) | S | P2 |
| 138 | Слои карты (наземный/подземный) | `features/pda_map_layers.md` `[xray]`+`[GW-скрипт]` | НЕТ | С | `MapLayer` | M | P2 |
| 139 | Вкладки PDA | (UI) | НЕТ | С | `PdaTabRegistry: ListRegistry<T>` | S | P1 |
| 140 | UI PDA | `UIPdaWnd` и др. | НЕТ | С | экраны `gwe-ui` | L | P1 |

## 3.12. Фракции и отношения (8)

| № | Фича | xray-16 | GWE | Увер. | Рекомендация | С | П |
|---|---|---|---|---|---|---|---|
| 141 | Фракции | `CHARACTER_COMMUNITY`, `COMMUNITY_DATA`, `CIni_IdToIndex` | ЧАСТИЧНО: 48 фракций в `squad_descr.ltx` (данные) | В | `CommunityRegistry` | M | P1 |
| 142 | Личные отношения/goodwill | `RELATION_REGISTRY::GetGoodwill/SetGoodwill/ForceSetGoodwill/ChangeGoodwill` | НЕТ | В | `RelationState.personal` | M | P1 |
| 143 | Отношения фракций | `GetCommunityRelation/SetCommunityRelation/GetDefaultCommunityRelation` | НЕТ | В | `RelationState.community` | S | P1 |
| 144 | Отношение фракция→персонаж | `GetCommunityGoodwill/SetCommunityGoodwill/ChangeCommunityGoodwill` | НЕТ | В | `community_to_char` | S | P1 |
| 145 | Действия отношений | `Action(from, to, ERelationAction)`, `relation_registry_actions.cpp`, `relation_registry_fights.cpp`, `FIGHT_DATA` | НЕТ | В | `RelationAction` + `on_relation_action` | M | P1 |
| 146 | Ранг/репутация в отношении | `GetRankRelation`, `GetReputationRelation` | НЕТ | В | из `rank`/`reputation` | S | P2 |
| 147 | Матрица из конфига | `configs/game_relations.ltx`, `GAME_RELATIONS_SECT` | ЧАСТИЧНО: `gwe-configs` читает конфиги, матрицы нет | С | импорт в данные | S | P1 |
| 148 | Влияние на AI/торговлю/диалоги | `enemy_manager`, `trade`, диалоги | ЧАСТИЧНО: диалоги/торговля без отношений | В | подписки подсистем на `RelationState` | M | P1 |

## 3.13. ALife (14)

| № | Фича | xray-16 | GWE | Увер. | Рекомендация | С | П |
|---|---|---|---|---|---|---|---|
| 149 | Офлайн-симуляция | `CALifeSimulator`, `CALifeUpdateManager` | ЕСТЬ: `AlifeWorld` (`gwe-alife`) | В | сохранить | S | P1 |
| 150 | Граф уровней | `alife_graph_registry.cpp`, `spawns/all.spawn` | ЕСТЬ: `GameGraph` (5999 вершин, 14 833 ребра, 35 уровней) | В | сохранить | S | P1 |
| 151 | Спавн/деспавн | `CALifeSpawnRegistry`, `xrServer_process_spawn`, `Level_network_spawn` | ЕСТЬ частично: `spawn`, `items_from_spawn` | В | `SpawnRegistry` + сохранение состояния | M | P1 |
| 152 | Онлайн/оффлайн | `CALifeSwitchManager` (`switch_online/offline`, `m_switch_distance`) | ЧАСТИЧНО: пузырь `ONLINE_RADIUS_M = 120`, синтетические отряды | В | переключение с состоянием (инвентарь/задачи/позиция) | L | P1 |
| 153 | Смарт-террейны | `CALifeSmartTerrainRegistry`, `CALifeSmartTerrainTask` | ЕСТЬ частично: `SmartTerrain`, `SimBoard` (569 смартов, 575 `smart/*.ltx`) | В | jobs-провайдеры | M | P1 |
| 154 | Джобы/расписания | `CALifeScheduleRegistry`, jobs смартов | ЧАСТИЧНО: `idle/guard/patrol/sleep/trade` | В | `JobTypeRegistry` + `ScheduleRegistry` | M | P1 |
| 155 | Отряды/шаблоны | `alife_group_abstract`, `squad_descr.ltx` | ЕСТЬ: `SquadTemplate` (1408 шаблонов) | В | сохранить | S | P1 |
| 156 | Стори-ид | `CALifeStoryRegistry` | НЕТ | В | `StoryObjectRegistry` | M | P1 |
| 157 | Выброс (surge) | `CALifeSurgeManager`, `alife_time_skip.cpp`, `surge_manager.script` `[GW-скрипт]` | НЕТ | В | `SurgeManager` + событие `surge_*` | M | P2 |
| 158 | Игровое время | `CALifeTimeManager` | ЧАСТИЧНО: фиксированный шаг, игрового времени нет | В | `AlifeTime` (сутки/множитель) | M | P1 |
| 159 | Переходы уровней | `level_changer`, `xrServer_perform_transfer` | НЕТ | В | `LevelLinkRegistry` (план 45 §4.5) | M | P2 |
| 160 | Офлайн-инвентарь/торговля отрядов | `CALifeTraderAbstract`, `alife_human_object_handler` | НЕТ | С | `SquadInventory` + офлайн-торговля | M | P2 |
| 161 | Рестрикторы | `space_restriction_manager` | НЕТ | В | `RestrictorVolume` | M | P1 |
| 162 | Сквадовые бои/коммуникации | `alife_combat_manager`, `alife_communication_manager`, `alife_interaction_manager`, `agent_*_manager` | ЧАСТИЧНО: `combat.rs` (оповещение отряда) | В | `SquadBrain` (роли/приказы/бои) | L | P2 |

## 3.14. AI-схемы и поведение NPC/монстров (17)

| № | Фича | xray-16 | GWE | Увер. | Рекомендация | С | П |
|---|---|---|---|---|---|---|---|
| 163 | Планировщики действий | `action_planner`, `stalker_planner`, `property_evaluator`, `action_management_config.h` | ЕСТЬ частично: `gwe-goap`, `gwe-ai::scheme` | В | сохранить/расширить | S | P1 |
| 164 | Базовые схемы | `xr_walker`, `xr_camper`, `xr_patrol`, `xr_sleeper`, `xr_combat`, `xr_meet` | ЕСТЬ: 8 семейств (`walker`, `camper`, `patrol`, `sleeper`, `combat`, `meet`, `follow`, `mob_home`) | В | сохранить | S | P1 |
| 165 | Схемы animpoint/remark/gulag/box/gather_items | `xr_animpoint`, `xr_remark`, `xr_gulag`, `xr_box`, `xr_gather_items` | НЕТ | В | расширить `SchemeRegistry` | M | P1 |
| 166 | Схемы wounded/help_wounded/corpse_detection | `xr_wounded`, `xr_help_wounded`, `xr_corpse_detection` | НЕТ | В | схемы + анимации/интеракции | M | P2 |
| 167 | Восприятие зрением | `visual_memory_manager`, `vision_client`, `Actor_Feel` | ЧАСТИЧНО: `combat.rs` LOS-«срез» (`COMBAT_SENSE_STRIDE = 10`) | В | `SightRegistry`/`PerceptionRegistry` | M | P1 |
| 168 | Восприятие слухом | `sound_perception.cpp`, `sound_memory_manager` | НЕТ | В | `SoundPerception` (3.16) | M | P1 |
| 169 | Память | `memory_manager`, `hit_memory_manager` | НЕТ | В | `MemoryRegistry` (видел/слышал/удар) | M | P1 |
| 170 | Опасности | `danger_manager`, `danger_object*`, `danger_location*`, `danger_cover_location*`, `danger_explosive*` | НЕТ | В | `DangerManager` | M | P1 |
| 171 | Враги | `enemy_manager` | ЧАСТИЧНО: две синтетические команды по чётности | В | `enemy_filter` из отношений (3.12) | M | P1 |
| 172 | Укрытия | `cover_manager`, `cover_evaluators`, `cover_point` | НЕТ | В | `CoverPoint`/`CoverEvaluator` | M | P2 |
| 173 | Smart covers | `smart_cover*`, `stalker_movement_manager_smart_cover` | НЕТ | В | `SmartCover` (точки обзора/переходы) | L | P2 |
| 174 | Движение/обход препятствий | `movement_manager*`, `patrol_path_manager`, `detail_path_manager`, `moving_objects*`, `dynamic/static_obstacles_avoider` | ЧАСТИЧНО: `gwe-nav` A*, капсулы, `NAV_STUCK_TICKS` | В | динамический обход, патрули | M | P1 |
| 175 | Прицеливание NPC | `sight_manager`, `sight_control_action`, `aimers_weapon`, `aimers_bone` | НЕТ | В | `SightTarget` | S | P1 |
| 176 | Обращение с предметами | `object_handler`, `object_handler_planner*`, `object_actions`, `item_manager` | ЧАСТИЧНО: `ACT_RELOAD`/`ACT_HEAL` в `combat.rs` | В | `ObjectHandler` (взять/убрать/использовать) | M | P1 |
| 177 | Роли/приказы сквада | `agent_member_manager`, `agent_enemy_manager`, `agent_corpse_manager`, `agent_location_manager` | ЧАСТИЧНО: приказы движения (`alife_bridge.rs`) | В | `SquadRoles` | M | P2 |
| 178 | Монстры/стаи | `CustomMonster`, `CustomMonster_VCPU`, `rat_state_manager`, `rat_states`, `steering_behaviour*` | НЕТ | В | `MonsterBrain` + `Steering` | L | P2 |
| 179 | `state_mgr`-состояния NPC | `state_mgr*.script` (GW: bodystate, animstate, weapon, mental, movement, goap, smartcover, pri_a15, scenario, native) | НЕТ | С | `NpcStateRegistry` (данные + переходы) | M | P2 |

## 3.15. Анимации, стейт-машины, переходы (12)

| № | Фича | xray-16 | GWE | Увер. | Рекомендация | С | П |
|---|---|---|---|---|---|---|---|
| 180 | Скелет/клипы/поза/батч | `gwe-anim` (`skeleton.rs`, `clip.rs`, `pose.rs`, `batch.rs`) | ЕСТЬ | В | сохранить | S | P1 |
| 181 | Автомат состояний NPC | `gwe-anim/state.rs` (11 состояний) | ЕСТЬ | В | расширять (не ломая тесты) | S | P1 |
| 182 | Слои (torso/head/legs) | `stalker_animation_torso/head/legs/global.cpp`, `stalker_animation_manager*` | НЕТ | В | `AnimLayer` + `PoseOverride` | M | P1 |
| 183 | Скриптовые анимации | `stalker_animation_script.cpp`, `animation_script_callback.cpp` | НЕТ | В | `AnimationScript` | M | P2 |
| 184 | Root motion | `animation_movement_controller.cpp` | НЕТ | В | `RootMotion` + контракт с ECS | M | P1 |
| 185 | Hit-реакции | `character_hit_animations.cpp`, `character_hit_animations_params.h` | НЕТ | В | `HitReaction` (кость/направление/сила) | M | P1 |
| 186 | Анимации смерти | `death_anims.cpp`, `death_anims_predicates.cpp` | НЕТ | В | `DeathAnim` по условиям | S | P1 |
| 187 | IK ног | `IKLimbsController`, `IKFoot`, `ik_foot_collider`, `ik_limb_state` | ЧАСТИЧНО: `gwe-anim/src/ik.rs` (2-bone) | В | `IKFoot` (по рельефу) | M | P2 |
| 188 | Интерактивные анимации | `interactive_animation.cpp`, `interactive_motion.cpp` | НЕТ | В | `InteractiveAnimation` (ящик/дверь/обыск) | M | P2 |
| 189 | Звук по костям | `moving_bones_snd_player.cpp` | НЕТ | В | `BoneSoundPlayer` | S | P2 |
| 190 | Камера-анимации | `cam_anm_tool.cpp`, `PostprocessAnimator` | НЕТ | С | `CamAnim` (тряска/эффекты) | S | P2 |
| 191 | HUD-анимации | `player_hud*.cpp`, `HudItem.cpp`, `WeaponMagazined*.cpp` | НЕТ | В | см. 3.5 (№74) | L | P0 |

## 3.16. Звук, радио, озвучка (9)

| № | Фича | xray-16 | GWE | Увер. | Рекомендация | С | П |
|---|---|---|---|---|---|---|---|
| 192 | Банк/голоса/эмбиент | `gwe-sound`, `audio_app.rs` (OGG, 32 голоса) | ЕСТЬ | В | сохранить | S | P1 |
| 193 | Звуки NPC (коллекции) | `CSoundPlayer`, `sound_collection_storage.cpp`, `ai_sounds.cpp` | НЕТ | В | `SoundCollectionRegistry` + `SoundPlayer` | M | P1 |
| 194 | Восприятие звука NPC | `sound_perception.cpp`, `sound_memory_manager` | НЕТ | В | `SoundEvent` → `SoundPerception` | M | P1 |
| 195 | Звуковые события мира | `script_sound*`, `xr_sound.script`, `xr_hear.script` | ЧАСТИЧНО: шаги/выстрелы в `audio_app` | В | `SoundEvent { pos, loudness, kind }` | S | P1 |
| 196 | Слои/варианты оружия | `snd_shoot/1/2`, `sound_layers/`, `snd_silncer_shot*` | ЧАСТИЧНО | В | из `WeaponDef`/`ShotEvent` | S | P1 |
| 197 | HUD-звуки | `HudSound`, `hud_sound` в `system.ltx` | НЕТ | В | `UiSoundRegistry` | S | P2 |
| 198 | Озвучка диалогов | (скрипты) | НЕТ | С | `VoiceId` + субтитры | M | P2 |
| 199 | Радио | `trx_radio.script` `[GW-скрипт]` | НЕТ | В | вкладка PDA + плейлист | S | P2 |
| 200 | Звуковые зоны уровня | `level_sounds.cpp` | НЕТ | В | `LevelSoundZone` | M | P2 |

## 3.17. Транспорт (6)

| № | Фича | xray-16 | GWE | Увер. | Рекомендация | С | П |
|---|---|---|---|---|---|---|---|
| 201 | Машины/физика | `CCar`, `CarWheels`, `CarInput` | НЕТ | С | `Vehicle` + физика (raycast/joints) | XL | P2 |
| 202 | Посадка/управление | `ActorVehicle.cpp`, `holder_custom` | НЕТ | С | `VehicleSeat` + `InputSink` | M | P2 |
| 203 | Двери/фары/звук авто | `CarDoors`, `CarLights`, `CarSound`, `CarCameras` | НЕТ | С | `VehicleParts` | M | P2 |
| 204 | Оружие на транспорте | `CarWeapon`, `CWeaponStatMgun` | НЕТ | С | `MountedWeapon` | M | P2 |
| 205 | Вертолёты | `Helicopter`, `Helicopter2`, `HelicopterMovementManager` | НЕТ | С | `Helicopter` (кинематика + скрипты) | L | P2 |
| 206 | Lua-транспорт | `CarScript.cpp`, `ph_car.script` | НЕТ | С | `gwe.vehicles.*` | M | P2 |

## 3.18. Сейвы, загрузка, события и колбэки (12)

| № | Фича | xray-16 | GWE | Увер. | Рекомендация | С | П |
|---|---|---|---|---|---|---|---|
| 207 | Контейнер сейва | `CALifeStorageManager`, `saved_game_wrapper.cpp` (`.scop`/`.sav`) | ЕСТЬ: `GWESAVE\0` v1 (`gwe-save`) | В | сохранить | S | P1 |
| 208 | Секции подсистем | `Level_SLS_*`, `net_Save`/`net_Load` | ЧАСТИЧНО: 44A (12 секций), `save_app` | В | `SaveRegistry` (секция = запись реестра, версия+миграция) | M | P0 |
| 209 | Слоты/меню/автосейв | `saved_game_wrapper`, меню | ЕСТЬ: 44D (`save_menu_app`, F5/F9, автосейв) | В | сохранить | S | P1 |
| 210 | Lua-хуки сейва | `RegisterScriptCallback("on_game_save"/"on_game_load")` | ЧАСТИЧНО: `gwe.save.*` есть, движок не зовёт (`docs/lua_api.md:1472`) | В | 44E: вызов хуков движком | S | P0 |
| 211 | Миграции версий | (в xray — по версии сейва) | НЕТ | С | версии секций + миграции | M | P1 |
| 212 | Lua-биндеры объектов | `script_binder.cpp`, `xr_motivator.script` | НЕТ | В | `BinderRegistry` (план 45 §4.6) | M | P1 |
| 213 | Колбэки X-Ray | `RegisterScriptCallback` (`actor_binder:update`, `on_game_load`, `npc_on_*`, `item_on_*`) | НЕТ | В | `HookPoint`/`EventBus` + именованные события | M | P1 |
| 214 | Шина событий GWP | `addon_event_bus.h/.cpp` (`EBuiltin`), `addon_callbacks` | ЧАСТИЧНО: `gwe-registry` (`HookPoint`/`EventBus`, API-0) | В | API-3 плана 45 | M | P1 |
| 215 | `data_bus`/хранилище | `addon_data_bus`, `addon_storage` | НЕТ | В | `Storage`/`DataBus` (план 45 §4.1) | S | P1 |
| 216 | `user_data` объектов | `addon_user_data` | НЕТ | В | `user_data` на сущностях/инстансах | S | P1 |
| 217 | Таймеры | `addon_timers` | ЧАСТИЧНО: один таймер (`gwe.command("set_timer")`, `docs/lua_api.md:1467`) | В | `timer_bus`/`gwe.timer.*` с владельцем | S | P1 |
| 218 | Сетевой сейв/репликация | `net_Save`, `ObjectId` | ЧАСТИЧНО: 22/23 волны, 44E в очереди | В | 44E: `ObjectId`/dedicated на `GWESAVE` | M | P1 |

---

## Сводка по статусам (подсчёт строк)

| Статус | Строк | Где |
|---|---|---|
| `ЕСТЬ` | 21 | 16, 100, 101*, 109, 112, 149, 150, 155, 164, 180, 181, 192, 207, 209 (+ частично-есть в 101/151/153) |
| `ЧАСТИЧНО` | 47 | 1, 6, 11, 12, 15, 17, 22, 24, 27, 28, 29, 30, 37, 38, 40, 60, 77, 81, 90, 92, 103, 104, 106, 110, 111, 115, 126, 141, 147, 148, 151, 152, 153, 154, 158, 162, 163, 167, 171, 174, 176, 177, 187, 195, 196, 208, 210, 214, 217, 218 |
| `НЕТ` | 150 | остальные |
| `НЕ БЕРЁМ` | — | MP-режимы xray-16 (`game_cl_*`/`game_sv_*`, артефакт-хант, DM, CTA) — вне объёма |

\* часть строк помечена «частично» в тексте строки; сводка приблизительная.

## Топ-10 находок (для отчёта)

1. **Аттачи — дерево слотов, а не список**: `m_addon_items`/`m_addon_slots`, вложенные слоты
   из костей `slot_N`, `provided_slot_type`, дефолты ключами-путями, рекурсивный detach,
   конфликтные зоны (`Weapon.h:37-152`, `Weapon.cpp:2937-3278`, вики `attachment_system.md`).
2. **Тип крепления — просто `u16`** (`EWeaponAddonSlotType`, 4 именованных + произвольные числа
   до 65535), сравнение строгое; >65535 обрезается (`99999 → 34463`).
3. **Кости `addon_*` в модели** исключены из анимаций и держат bind-позу — слот может быть
   «костью» без оффсетов.
4. **Два `player_hud` — это не «два худа для классов»**: оффсеты рук лежат в HUD-секции
   **каждого** предмета (`hud_item_measures`), а `g_player_hud[1]` — offhand-предмет (детектор);
   `attach_place_idx` = индекс якоря `ancor_N` и суффикс `_16x9` для offhand-анимаций.
5. **5 состояний рук** (base/aim/GL/correct/alt-correct) + 4 ключа на состояние + `_16x9`-дубль —
   готовая модель для `HudProfile` (в GWE — `hands[5]` + `aspect`).
6. **Пинок выстрела в прицеле** гасится в движке сравнением кости-якоря (`ancor_0`) в текущей
   и статичной позе прицеливания (`apply_shot_aim_kick`, cvar'ы `hud_shot_aim_*`).
7. **Hud Tuner** (`CHudTuner : ide_tool`) — полноценный in-game редактор оффсетов рук/предмета/
   точек вылета/слотов/масштабов аддонов с копированием LTX-ключей — эталон для SDK-панели GWE.
8. **Сейвы теряют дерево аддонов**: в серверной сущности только `addon_flags`, поэтому
   клонирование через ALife/упаковка отрядов теряет дерево (вики:536-540); в GWE — хранить
   дерево в инстансе и возвращать предмет при ошибке загрузки.
9. **Отказ в attach не показывается игроку** (только лог `[AttachmentSystem]`) — известный
   недостаток xray-схемы, в GWE показывать.
10. **Условия/эффекты — сердце стори-логики**: `xr_conditions.script` (99 КБ) + `xr_effects.script`
    (151 КБ) + `gw_tasks.script` (208 КБ) — в GWE им соответствуют именованные
    `ConditionRegistry`/`EffectRegistry` + `QuestRegistry`.
