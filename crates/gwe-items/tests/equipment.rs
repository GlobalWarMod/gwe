//! `gwe-items` equipment tests: outfit stats, engine slots, equip / unequip,
//! upgrade installation and the upgrade catalog on the real configs.

use std::path::Path;

use gwe_items::{
    EquipError, EquipmentDb, EquipmentState, Inventory, ItemRegistry, Protection, OUTFIT_SLOT,
    BASE_MAX_WEIGHT,
};

const ROOT: &str = r"D:\Games\GlobalWarRust";

fn have_root() -> bool {
    Path::new(ROOT).join("gamedata/configs").is_dir()
}

#[test]
fn real_configs_equipment_db_loads_outfits_slots_and_upgrades() {
    if !have_root() {
        eprintln!("skip: no test root {ROOT}");
        return;
    }
    let db = EquipmentDb::load(Path::new(ROOT));
    let s = db.stats();
    let u = &s.upgrades;
    eprintln!(
        "equipment: {} outfits, {} slotted items, {} upgradable items | upgrades: {} nodes, {} groups, {} effects, {} nodes with deltas, {} tech tables / {} entries | {} warnings, {:.1} ms",
        s.outfits,
        s.slotted_items,
        s.upgradable_items,
        u.nodes,
        u.groups,
        u.effects_resolved,
        u.nodes_with_deltas,
        u.infos,
        u.info_entries,
        s.warnings,
        s.load_ms
    );
    assert!(s.outfits > 5, "outfits: {}", s.outfits);
    assert!(s.slotted_items > 20, "slotted: {}", s.slotted_items);
    assert!(s.upgradable_items > 5, "upgradable: {}", s.upgradable_items);
    assert!(u.nodes > 50, "nodes: {}", u.nodes);
    assert!(u.groups > 10, "groups: {}", u.groups);
    assert!(u.effects_resolved > 20, "effects: {}", u.effects_resolved);
    assert!(u.nodes_with_deltas > 10, "nodes with deltas: {}", u.nodes_with_deltas);
    assert!(u.infos > 0, "technician tables: {}", u.infos);
    assert_eq!(db.outfit_count(), s.outfits);
    assert_eq!(db.upgrades().len(), u.nodes);
    assert_eq!(db.upgrades().group_count(), u.groups);

    // Engine slot mapping (`base_slot_id = slot + 1`).
    assert_eq!(db.slot_of("wpn_pm_bas"), Some(2), "pistol slot");
    assert_eq!(db.slot_of("stalker_outfit"), Some(OUTFIT_SLOT));
    assert_eq!(db.slot_of("bread"), None);
    assert_eq!(gwe_items::slot_from_config(-1), None, "no slot");
    assert_eq!(gwe_items::slot_from_config(6), Some(OUTFIT_SLOT));
    assert_eq!(
        gwe_items::slot_from_config(12),
        Some(gwe_items::BACKPACK_SLOT)
    );
    // Consumables carry `slot = 13` (the engine quick-use marker): the mapped
    // id 14 is past `SLOTS_COUNT` and is not an equip slot.
    assert_eq!(gwe_items::slot_from_config(13), None);
    assert_eq!(gwe_items::slot_name(OUTFIT_SLOT), "outfit");
    assert_eq!(gwe_items::slot_name(13), "backpack");
    assert_eq!(gwe_items::slot_name(99), "other");

    // A real outfit: protection, carry bonus, upgrade groups.
    let outfit = db.outfit("stalker_outfit").expect("stalker_outfit");
    assert_eq!(outfit.section, "stalker_outfit");
    assert!(outfit.name_id.contains("outfit"), "name {}", outfit.name_id);
    assert!(outfit.weight > 0.0);
    assert!(outfit.cost > 0);
    assert_eq!(outfit.slot, OUTFIT_SLOT);
    assert!(
        outfit.protection.fire_wound > 0.0 || outfit.protection.hit_fraction_actor < 1.0,
        "protection {:?}",
        outfit.protection
    );
    assert!(!outfit.upgrade_groups.is_empty(), "upgrade groups");
    assert!(db.supported_groups("stalker_outfit") == outfit.upgrade_groups);

    // The upgrade catalog resolves the real group -> node -> effect chain.
    let groups = db.supported_groups("stalker_outfit");
    let mut nodes_seen = 0usize;
    for group in &groups {
        let elements = db
            .upgrades()
            .group(group)
            .unwrap_or_else(|| panic!("group [{group}] missing"));
        for node in elements {
            let spec = db
                .upgrades()
                .node(node)
                .unwrap_or_else(|| panic!("node [{node}] of [{group}] missing"));
            assert!(spec.target.is_some(), "node [{node}] has no effect section");
            assert!(db.upgrades().node_in_groups(node, &groups));
            nodes_seen += 1;
        }
    }
    assert!(nodes_seen > 0, "no nodes in the outfit's groups");
    // Unknown lookups.
    assert!(db.outfit("__no_such_outfit__").is_none());
    assert!(db.slot_of("__no_such__").is_none());
    assert!(db.upgrades().node("__no_such_upgrade__").is_none());
    assert!(db.warnings().len() == s.warnings);
}

#[test]
fn equip_unequip_replaces_and_returns_the_item() {
    if !have_root() {
        eprintln!("skip: no test root {ROOT}");
        return;
    }
    let db = EquipmentDb::load(Path::new(ROOT));
    let registry = ItemRegistry::load(Path::new(ROOT));
    let mut inv = Inventory::new();
    let mut state = EquipmentState::new();
    assert!(state.slots().is_empty());
    assert!(!state.is_equipped("stalker_outfit"));

    // Nothing held: the equip is refused and the inventory is untouched.
    let before = inv.clone();
    let err = state.equip(&mut inv, &db, "stalker_outfit").unwrap_err();
    assert!(matches!(err, EquipError::NotInInventory(_)), "{err}");
    assert_eq!(inv, before);

    // An item without a slot cannot be equipped.
    inv.add("bread", 1);
    let before = inv.clone();
    let err = state.equip(&mut inv, &db, "bread").unwrap_err();
    assert!(matches!(err, EquipError::NotEquippable(_)), "{err}");
    assert_eq!(inv, before);

    // Equip the outfit: the item leaves the inventory and lands in slot 7.
    inv.add("stalker_outfit", 1);
    let outcome = state
        .equip(&mut inv, &db, "STALKER_OUTFIT")
        .expect("equip outfit");
    assert_eq!(outcome.slot, OUTFIT_SLOT);
    assert_eq!(outcome.item, "stalker_outfit");
    assert!(outcome.replaced.is_none());
    assert_eq!(inv.count("stalker_outfit"), 0);
    assert_eq!(state.equipped(OUTFIT_SLOT), Some("stalker_outfit"));
    assert!(state.is_equipped("stalker_outfit"));
    assert_eq!(state.item_slot("stalker_outfit"), Some(OUTFIT_SLOT));
    assert_eq!(
        state.equipped_list(),
        vec![gwe_items::EquippedItem {
            slot: OUTFIT_SLOT,
            section: "stalker_outfit".to_owned()
        }]
    );

    // Equipping another outfit replaces the first one back into the inventory.
    inv.add("exo_outfit", 1);
    let outcome = state.equip(&mut inv, &db, "exo_outfit").expect("equip exo");
    assert_eq!(outcome.slot, OUTFIT_SLOT);
    assert_eq!(outcome.replaced.as_deref(), Some("stalker_outfit"));
    assert_eq!(state.equipped(OUTFIT_SLOT), Some("exo_outfit"));
    assert_eq!(inv.count("stalker_outfit"), 1);
    assert_eq!(inv.count("exo_outfit"), 0);

    // Unequip by section and by slot.
    let removed = state.unequip_section(&mut inv, "exo_outfit").expect("unequip");
    assert_eq!(removed.slot, OUTFIT_SLOT);
    assert_eq!(removed.section, "exo_outfit");
    assert_eq!(inv.count("exo_outfit"), 1);
    assert!(state.slots().is_empty());
    let err = state.unequip_slot(&mut inv, OUTFIT_SLOT).unwrap_err();
    assert_eq!(err, EquipError::SlotEmpty(OUTFIT_SLOT));
    let err = state.unequip_section(&mut inv, "exo_outfit").unwrap_err();
    assert!(matches!(err, EquipError::NotEquipped(_)), "{err}");
    // The registry is untouched by the equipment layer.
    assert!(registry.get("stalker_outfit").is_some());
}

#[test]
fn equipped_set_stats_derive_armor_protection_and_carry_limit() {
    if !have_root() {
        eprintln!("skip: no test root {ROOT}");
        return;
    }
    let db = EquipmentDb::load(Path::new(ROOT));
    let registry = ItemRegistry::load(Path::new(ROOT));
    let outfit = db.outfit("stalker_outfit").expect("stalker_outfit");
    let mut inv = Inventory::new();
    let mut state = EquipmentState::new();

    // Empty equipment: no armour, the base carry limit.
    let bare = state.stats(&db, Some(&registry));
    assert_eq!(bare.armor, 0.0);
    assert_eq!(bare.hit_fraction_actor, 1.0);
    assert!((bare.max_weight - BASE_MAX_WEIGHT).abs() < 1e-4);
    assert_eq!(bare.weight, 0.0);
    assert_eq!(bare.upgrades_applied, 0);
    assert_eq!(bare.protection, Protection::default());

    inv.add("stalker_outfit", 1);
    inv.add("wpn_pm_bas", 1);
    state.equip(&mut inv, &db, "stalker_outfit").expect("equip outfit");
    state.equip(&mut inv, &db, "wpn_pm_bas").expect("equip pistol");
    let stats = state.stats(&db, Some(&registry));
    assert!(
        (stats.hit_fraction_actor - outfit.protection.hit_fraction_actor).abs() < 1e-6,
        "hit_fraction {} vs {}",
        stats.hit_fraction_actor,
        outfit.protection.hit_fraction_actor
    );
    assert!((stats.armor - (1.0 - outfit.protection.hit_fraction_actor)).abs() < 1e-4);
    assert!(stats.armor > 0.0 && stats.armor <= 1.0, "armor {}", stats.armor);
    assert!((stats.protection.fire_wound - outfit.protection.fire_wound).abs() < 1e-6);
    assert!((stats.protection.burn - outfit.protection.burn).abs() < 1e-6);
    assert!((stats.weight_bonus - outfit.max_weight_bonus).abs() < 1e-6);
    assert!(
        (stats.max_weight - (BASE_MAX_WEIGHT + outfit.max_weight_bonus)).abs() < 1e-4,
        "max_weight {}",
        stats.max_weight
    );
    assert_eq!(stats.artefact_count, outfit.artefact_count);
    // Weight covers both equipped items (outfit + pistol).
    let pistol = registry.get("wpn_pm_bas").unwrap().weight;
    let expected_weight = registry
        .get("stalker_outfit")
        .map(|d| d.weight)
        .unwrap_or(outfit.weight)
        + pistol;
    assert!(
        (stats.weight - expected_weight).abs() < 1e-3,
        "weight {} vs {}",
        stats.weight,
        expected_weight
    );
    // Without the registry the outfit weight itself is used.
    let no_registry = state.stats(&db, None);
    assert!(no_registry.weight >= outfit.weight - 1e-4);
}

#[test]
fn upgrades_apply_effects_pay_cost_and_require_an_unlocked_group() {
    if !have_root() {
        eprintln!("skip: no test root {ROOT}");
        return;
    }
    let db = EquipmentDb::load(Path::new(ROOT));
    let registry = ItemRegistry::load(Path::new(ROOT));
    let outfit = db.outfit("stalker_outfit").expect("stalker_outfit");
    let mut inv = Inventory::new();
    let mut state = EquipmentState::new();
    inv.add("stalker_outfit", 1);
    state.equip(&mut inv, &db, "stalker_outfit").expect("equip");

    // The item is equipped, its initial groups are unlocked and at least one
    // node is installable.
    let unlocked = state.unlocked_groups(&db, "stalker_outfit");
    assert_eq!(unlocked, outfit.upgrade_groups);
    let available = state.available_upgrades(&db, "stalker_outfit");
    assert!(!available.is_empty(), "no available upgrades");
    // A paid installable node is required: `up_firsta_stalker_outfit` costs
    // 605 roubles in the GW configs. No silent skip when the pick is free.
    let pick = available
        .iter()
        .find(|spec| spec.cost > 0 && !spec.numeric_deltas.is_empty())
        .copied()
        .expect("a paid upgrade node with stat deltas is available for stalker_outfit");
    assert!(pick.cost > 0, "upgrade pick must be paid: {}", pick.section);
    let node = pick.section.clone();
    eprintln!(
        "upgrade pick: {node} (cost {}, value {}, deltas {:?}, target {:?})",
        pick.cost, pick.value, pick.numeric_deltas, pick.target
    );

    // Not enough money: nothing changes (unconditional: `pick.cost > 0`).
    inv.set_money(0);
    let before_inv = inv.clone();
    let before_state = state.clone();
    let err = state
        .apply_upgrade(&mut inv, &db, "stalker_outfit", &node)
        .unwrap_err();
    assert!(matches!(err, EquipError::NotEnoughMoney { .. }), "{err}");
    assert_eq!(inv, before_inv);
    assert_eq!(state, before_state);
    // With one rouble less than the price the upgrade is still refused.
    inv.set_money(pick.cost - 1);
    let err = state
        .apply_upgrade(&mut inv, &db, "stalker_outfit", &node)
        .unwrap_err();
    assert!(matches!(err, EquipError::NotEnoughMoney { .. }), "{err}");
    assert_eq!(state, before_state);

    // Unknown upgrade.
    inv.set_money(pick.cost + 1_000);
    let err = state
        .apply_upgrade(&mut inv, &db, "stalker_outfit", "__no_such_upgrade__")
        .unwrap_err();
    assert!(matches!(err, EquipError::UnknownUpgrade(_)), "{err}");

    // Apply it: cost paid, node remembered, stats reflect the effect.
    let stats_before = state.stats(&db, Some(&registry));
    let money_before = inv.money();
    let receipt = state
        .apply_upgrade(&mut inv, &db, "STALKER_OUTFIT", &node)
        .expect("apply upgrade");
    assert_eq!(receipt.item, "stalker_outfit");
    assert_eq!(receipt.upgrade, node);
    assert_eq!(receipt.cost, pick.cost);
    assert_eq!(receipt.money, money_before - pick.cost);
    assert_eq!(inv.money(), money_before - pick.cost);
    assert_eq!(state.upgrades_of("stalker_outfit"), &[node.clone()]);
    assert!(state.is_upgraded("stalker_outfit", &node));
    assert_eq!(receipt.stats.upgrades_applied, 1);
    assert_eq!(state.stats(&db, Some(&registry)).upgrades_applied, 1);
    for (key, delta) in &pick.numeric_deltas {
        let before = stats_before.modifiers.get(key).copied().unwrap_or(0.0);
        let after = receipt.stats.modifiers.get(key).copied().unwrap_or(0.0);
        assert!(
            (after - before - delta).abs() < 1e-4,
            "modifier `{key}`: {before} -> {after}, expected delta {delta}"
        );
    }
    if pick.numeric_deltas.contains_key("hit_fraction_actor")
        || !pick.numeric_deltas.is_empty()
    {
        // Any stat delta changes the derived set (armor / protection / weight).
        assert!(
            receipt.stats != stats_before,
            "stats did not change after the upgrade"
        );
    }
    // The installed node is no longer offered and its effect groups unlock.
    assert!(!state
        .available_upgrades(&db, "stalker_outfit")
        .iter()
        .any(|s| s.section == node));
    let unlocked_after = state.unlocked_groups(&db, "stalker_outfit");
    for group in &pick.effects {
        assert!(unlocked_after.contains(group), "group {group} not unlocked");
    }

    // Re-applying is refused (and does not charge again).
    let money_after = inv.money();
    let err = state
        .apply_upgrade(&mut inv, &db, "stalker_outfit", &node)
        .unwrap_err();
    assert!(matches!(err, EquipError::AlreadyApplied { .. }), "{err}");
    assert_eq!(inv.money(), money_after);

    // A node outside the unlocked groups of the item is not available.
    let foreign = db
        .upgrades()
        .nodes()
        .iter()
        .find(|(section, spec)| {
            spec.target.is_some()
                && !state.is_upgraded("stalker_outfit", section)
                && !db
                    .upgrades()
                    .node_in_groups(section, &unlocked_after)
                && spec.cost <= inv.money()
        })
        .map(|(section, _)| section.clone());
    if let Some(foreign) = foreign {
        let before_inv = inv.clone();
        let before_state = state.clone();
        let err = state
            .apply_upgrade(&mut inv, &db, "stalker_outfit", &foreign)
            .unwrap_err();
        assert!(
            matches!(err, EquipError::UpgradeNotAvailable { .. }),
            "expected UpgradeNotAvailable for {foreign}, got {err}"
        );
        assert_eq!(inv, before_inv);
        assert_eq!(state, before_state);
    }

    // An item which supports no upgrade groups cannot be upgraded at all -
    // and an unowned item is refused before that.
    let err = state
        .apply_upgrade(&mut inv, &db, "bread", &node)
        .unwrap_err();
    assert!(matches!(err, EquipError::NotOwned(_)), "{err}");
    inv.add("bread", 1);
    let err = state
        .apply_upgrade(&mut inv, &db, "bread", &node)
        .unwrap_err();
    assert!(
        matches!(err, EquipError::UnsupportedUpgrade { .. }),
        "{err}"
    );
}

#[test]
fn upgrade_can_be_installed_on_an_item_kept_in_the_inventory() {
    if !have_root() {
        eprintln!("skip: no test root {ROOT}");
        return;
    }
    let db = EquipmentDb::load(Path::new(ROOT));
    let mut inv = Inventory::new();
    let mut state = EquipmentState::new();
    inv.add("stalker_outfit", 1);
    inv.set_money(1_000_000);
    let node = state
        .available_upgrades(&db, "stalker_outfit")
        .first()
        .map(|s| s.section.clone())
        .expect("an available upgrade");
    let receipt = state
        .apply_upgrade(&mut inv, &db, "stalker_outfit", &node)
        .expect("apply while in inventory");
    // The item is not equipped, so the equipped set's stats do not change.
    assert_eq!(receipt.stats.upgrades_applied, 0);
    assert_eq!(state.upgrades_of("stalker_outfit"), &[node]);
    // Equipping it afterwards brings the upgrade into the derived stats.
    state.equip(&mut inv, &db, "stalker_outfit").expect("equip");
    let stats = state.stats(&db, None);
    assert_eq!(stats.upgrades_applied, 1);
}

#[test]
fn equip_error_messages_are_human_readable() {
    let cases: Vec<(EquipError, &str)> = vec![
        (EquipError::NotInInventory("i".into()), "item 'i' is not in the inventory"),
        (EquipError::NotEquippable("i".into()), "item 'i' has no slot"),
        (EquipError::SlotEmpty(7), "slot 7 (outfit) is empty"),
        (EquipError::NotEquipped("i".into()), "item 'i' is not equipped"),
        (
            EquipError::NotOwned("i".into()),
            "item 'i' is neither equipped nor in the inventory",
        ),
        (EquipError::UnknownUpgrade("u".into()), "unknown upgrade 'u'"),
        (
            EquipError::UnsupportedUpgrade {
                item: "i".into(),
                upgrade: "u".into(),
            },
            "item 'i' does not support upgrade 'u'",
        ),
        (
            EquipError::UpgradeNotAvailable {
                item: "i".into(),
                upgrade: "u".into(),
            },
            "upgrade 'u' is not unlocked on item 'i'",
        ),
        (
            EquipError::AlreadyApplied {
                item: "i".into(),
                upgrade: "u".into(),
            },
            "upgrade 'u' is already installed on 'i'",
        ),
        (
            EquipError::NotEnoughMoney { need: 10, have: 5 },
            "not enough money: need 10, have 5",
        ),
    ];
    for (err, expected) in cases {
        assert_eq!(err.to_string(), expected);
    }
}

#[test]
fn empty_database_and_missing_root_do_not_panic() {
    let db = EquipmentDb::empty();
    assert_eq!(db.outfit_count(), 0);
    assert!(db.outfits().is_empty());
    assert!(db.upgrades().is_empty());
    assert_eq!(db.slot_of("stalker_outfit"), None);
    assert!(db.supported_groups("stalker_outfit").is_empty());
    let state = EquipmentState::new();
    assert!(state.available_upgrades(&db, "stalker_outfit").is_empty());
    assert_eq!(state.stats(&db, None), gwe_items::EquipmentStats::default());

    let missing = EquipmentDb::load(Path::new(r"Z:\definitely\not\here\gwe"));
    assert!(missing.outfits().is_empty());
    assert!(missing.upgrades().is_empty());
}

#[test]
fn upgrade_instance_isolates_bag_copy_from_worn_and_rejects_stale_ids() {
    if !have_root() {
        return;
    }
    let db = EquipmentDb::load(Path::new(ROOT));
    let mut inv = Inventory::new();
    let mut state = EquipmentState::new();
    let section = "stalker_outfit";
    inv.add(section, 3);
    inv.set_money(1_000_000);
    let worn = inv.identify(section).unwrap();
    let spare = inv.identify(section).unwrap();
    let chosen = inv.identify(section).unwrap();
    state.equip_instance(&mut inv, &db, worn).unwrap();
    let node = state.available_upgrades(&db, section)[0].section.clone();
    let before = state.stats(&db, None).upgrades_applied;
    let receipt = state.apply_upgrade_instance(&mut inv, &db, chosen, &node).unwrap();
    assert_eq!(receipt.stats.upgrades_applied, before);
    assert!(!state.is_upgraded(section, &node));
    for v in inv.instances() {
        assert_eq!(v.upgrades.contains(&node), v.id == chosen);
        assert_eq!(v.upgrade_cost, if v.id == chosen { receipt.cost } else { 0 });
    }
    let paid = inv.money();
    assert_eq!(paid, 1_000_000 - receipt.cost);
    assert!(matches!(
        state.apply_upgrade_instance(&mut inv, &db, chosen, &node),
        Err(EquipError::AlreadyApplied { .. })
    ));
    assert!(matches!(
        state.apply_upgrade_instance(&mut inv, &db, u64::MAX, &node),
        Err(EquipError::NotOwned(_))
    ));
    assert_eq!(inv.money(), paid);
    state.equip_instance(&mut inv, &db, chosen).unwrap();
    assert!(state.is_upgraded(section, &node));
    state.equip_instance(&mut inv, &db, spare).unwrap();
    assert!(!state.is_upgraded(section, &node));
    // Same path as gwe.actor.apply_upgrade, with an older ID in the bag.
    state.apply_upgrade(&mut inv, &db, section, &node).unwrap();
    for v in inv.instances() {
        assert_eq!(v.upgrades.contains(&node), v.id != worn);
    }
    assert_eq!(inv.money(), paid - receipt.cost);
}

#[test]
fn belt_restore_preserves_sparse_slots_and_rejects_duplicate_assignments() {
    if !have_root() {
        return;
    }
    let db = EquipmentDb::load(Path::new(ROOT));
    let mut inv = Inventory::new();
    let mut state = EquipmentState::new();
    inv.add("af_medusa", 2);
    inv.add("af_blood", 1);
    inv.add("stalker_outfit", 1);
    assert!(matches!(state.equip(&mut inv, &db, "af_medusa"), Err(EquipError::BeltFull)));
    state.restore_slot(&mut inv, &db, "af_medusa", 15).unwrap();
    state.restore_slot(&mut inv, &db, "af_blood", 11).unwrap();
    let before = inv.clone();
    assert!(state.restore_slot(&mut inv, &db, "af_medusa", 11).is_err());
    assert!(state.restore_slot(&mut inv, &db, "af_medusa", 29).is_err());
    assert!(state.restore_slot(&mut inv, &db, "stalker_outfit", 14).is_err());
    assert_eq!(inv, before);
    assert_eq!(state.equipped(15), Some("af_medusa"));
    assert_eq!(state.equipped(11), Some("af_blood"));
    assert_eq!(state.equipped(14), None);
}
