//! `gwe-items` integration tests: real configs + inventory + spawn items.

use std::path::Path;

use gwe_items::{ItemKind, ItemRegistry, Inventory};

const ROOT: &str = r"D:\Games\GlobalWarRust";

#[test]
fn real_configs_registry_loads_items_weapons_ammo_outfits() {
    if !Path::new(ROOT).join("gamedata/configs").is_dir() {
        eprintln!("skip: no test root {ROOT}");
        return;
    }
    let reg = ItemRegistry::load(Path::new(ROOT));
    let s = reg.stats();
    eprintln!(
        "items: {} definitions (weapons {}, ammo {}, items {}, outfits {}, other {}), {} files, {} sections scanned, {} warnings, {:.1} ms",
        s.total,
        s.weapons,
        s.ammo,
        s.items,
        s.outfits,
        s.other,
        s.files_loaded,
        s.sections_scanned,
        s.warnings,
        s.load_ms
    );
    assert!(s.total > 500, "definitions: {}", s.total);
    assert!(s.weapons > 50, "weapons: {}", s.weapons);
    assert!(s.ammo > 30, "ammo: {}", s.ammo);
    assert!(s.items > 20, "items: {}", s.items);
    assert!(s.outfits > 5, "outfits: {}", s.outfits);
    // Real definitions resolve with parsed fields.
    let pm = reg.get("wpn_pm_bas").expect("wpn_pm_bas");
    assert_eq!(pm.kind, ItemKind::Weapon);
    assert_eq!(pm.name_id, "st_wpn_pm_bas");
    assert!((pm.weight - 0.73).abs() < 1e-4, "weight {}", pm.weight);
    assert_eq!(pm.cost, 5635);
    assert!(pm.visual.as_deref().unwrap_or("").contains("wpn_pm"));
    let ws = pm.weapon.as_ref().expect("weapon stats");
    assert_eq!(ws.rpm, Some(315.0));
    assert_eq!(ws.mag_size, Some(8));
    assert!(ws.ammo_class.iter().any(|a| a == "ammo_9x18_fmj"));
    let ammo = reg.get("ammo_9x18_fmj").expect("ammo_9x18_fmj");
    assert_eq!(ammo.kind, ItemKind::Ammo);
    assert_eq!(ammo.cost, 660);
    assert!((ammo.weight - 0.5).abs() < 1e-4);
    let bread = reg.get("bread").expect("bread");
    assert_eq!(bread.kind, ItemKind::Item);
    assert!((bread.weight - 0.3).abs() < 1e-4);
    assert_eq!(bread.cost, 165);
    // Case-insensitive lookup.
    assert!(reg.get("WPN_PM_BAS").is_some());
    assert!(reg.get("__no_such_item__").is_none());
    assert!(!reg.sections().is_empty());
}

#[test]
fn missing_root_yields_empty_registry_without_panic() {
    let reg = ItemRegistry::load(Path::new(r"Z:\definitely\not\here\gwe"));
    assert!(reg.is_empty());
    assert_eq!(reg.len(), 0);
    assert!(!reg.warnings().is_empty());
}

#[test]
fn inventory_add_remove_weight_and_money() {
    if !Path::new(ROOT).join("gamedata/configs").is_dir() {
        eprintln!("skip: no test root {ROOT}");
        return;
    }
    let reg = ItemRegistry::load(Path::new(ROOT));
    let mut inv = Inventory::new();
    assert!(inv.is_empty());
    assert_eq!(inv.add("bread", 2), 2);
    assert_eq!(inv.add("BREAD", 1), 3, "stack grows case-insensitively");
    assert_eq!(inv.count("bread"), 3);
    let weight = inv.total_weight(&reg);
    assert!((weight - 0.9).abs() < 1e-3, "3 x 0.3 kg = {weight}");
    assert!(inv.remove("bread", 2));
    assert_eq!(inv.count("bread"), 1);
    assert!(!inv.remove("bread", 5), "cannot remove more than held");
    assert!(!inv.remove("medkit", 1), "absent section");
    assert_eq!(inv.count("bread"), 1);
    assert!(inv.remove("bread", 1));
    assert!(inv.is_empty());
    assert_eq!(inv.add("unknown_section", 4), 4);
    assert_eq!(inv.list(), vec![("unknown_section".to_owned(), 4)]);
    assert_eq!(inv.total_weight(&reg), 0.0);

    assert_eq!(inv.money(), 0);
    assert_eq!(inv.add_money(1500), 1500);
    assert_eq!(inv.money(), 1500);
    assert!(inv.spend_money(500));
    assert_eq!(inv.money(), 1000);
    assert!(!inv.spend_money(5000), "insufficient funds");
    assert!(!inv.spend_money(-10), "negative spend refused");
    assert_eq!(inv.money(), 1000);
    assert_eq!(inv.set_money(-5), 0);
    assert_eq!(inv.add_money(-50), 0, "never negative");
}

#[test]
fn items_from_spawn_filters_item_sections_only() {
    use gwe_alife::spawn::SpawnObject;
    use gwe_items::items_from_spawn;

    if !Path::new(ROOT).join("gamedata/configs").is_dir() {
        eprintln!("skip: no test root {ROOT}");
        return;
    }
    let reg = ItemRegistry::load(Path::new(ROOT));
    let obj = |spawn_id: u32, section: &str, pos: [f32; 3]| SpawnObject {
        spawn_id,
        id: gwe_items::NO_PARENT,
        parent: gwe_items::NO_PARENT,
        section: section.to_owned(),
        name: String::new(),
        position: pos,
        angle: [0.0; 3],
        respawn_time: 0,
        flags: 0,
        version: 0,
        game_vertex: None,
        story_id: None,
        spawn_story_id: None,
        story_name: None,
        door_ini: None,
    };
    let objects = vec![
        obj(1, "bread", [1.0, 2.0, 3.0]),
        obj(2, "stalker", [4.0, 5.0, 6.0]),
        obj(3, "ammo_9x18_fmj", [7.0, 8.0, 9.0]),
        obj(4, "zone_radioactive", [0.0; 3]),
    ];
    let items = items_from_spawn(&objects, &reg);
    let sections: Vec<&str> = items.iter().map(|i| i.section.as_str()).collect();
    assert_eq!(sections, vec!["bread", "ammo_9x18_fmj"]);
    assert_eq!(items[0].spawn_id, 1);
    assert_eq!(items[0].position, [1.0, 2.0, 3.0]);
    assert_eq!(items[0].count, 1);
    assert!(items[0].visual_index.is_none());
    assert!(!items[0].taken);
}

#[test]
fn items_from_spawn_rejects_parented_ambiguous_and_duplicate_records() {
    use gwe_alife::spawn::SpawnObject;
    use gwe_items::{items_from_spawn_checked, SpawnItemIssueKind};

    if !Path::new(ROOT).join("gamedata/configs").is_dir() {
        eprintln!("skip: no test root {ROOT}");
        return;
    }
    let reg = ItemRegistry::load(Path::new(ROOT));
    let obj = |spawn_id: u32, id: u16, parent: u16, section: &str| SpawnObject {
        spawn_id,
        id,
        parent,
        section: section.to_owned(),
        name: String::new(),
        position: [0.0; 3],
        angle: [0.0; 3],
        respawn_time: 0,
        flags: 0,
        version: 0,
        game_vertex: None,
        story_id: None,
        spawn_story_id: None,
        story_name: None,
        door_ini: None,
    };
    let objects = vec![
        // Free item: the only one that may become a world item.
        obj(7, 100, gwe_items::NO_PARENT, "bread"),
        // Same block id (7) claimed by a parented item of a container: never a
        // second free item with the same replication key.
        obj(7, 101, 200, "medkit"),
        // Container itself (not an item section).
        obj(8, 200, gwe_items::NO_PARENT, "stalker"),
        // Dangling parent: rejected, not a free item.
        obj(9, 102, 85, "bandage"),
        // Self parent: rejected.
        obj(10, 103, 103, "bandage"),
        // Parent cycle: rejected.
        obj(11, 104, 105, "bandage"),
        obj(12, 105, 104, "stalker"),
        // Second free item with an already used spawn id: rejected.
        obj(7, 106, gwe_items::NO_PARENT, "ammo_9x18_fmj"),
        // Unresolved section with inv_name-like fields (not in registry).
        obj(14, 107, gwe_items::NO_PARENT, "unknown_section"),
    ];
    let checked = items_from_spawn_checked(&objects, &reg);
    let ids: Vec<u32> = checked.items.iter().map(|i| i.spawn_id).collect();
    assert_eq!(ids, vec![7]);
    assert_eq!(checked.items[0].section, "bread");
    assert_eq!(checked.owned.len(), 1);
    assert_eq!(checked.owned[0].spawn_id, 7);
    assert_eq!(checked.owned[0].section, "medkit");
    let kinds: Vec<(u32, SpawnItemIssueKind)> =
        checked.issues.iter().map(|i| (i.spawn_id, i.kind)).collect();
    assert!(kinds.contains(&(9, SpawnItemIssueKind::UnknownParent)));
    assert!(kinds.contains(&(10, SpawnItemIssueKind::SelfParent)));
    assert!(kinds.contains(&(11, SpawnItemIssueKind::ParentCycle)));
    assert!(kinds.contains(&(7, SpawnItemIssueKind::DuplicateSpawnId)));
    assert_eq!(checked.issues.len(), 4);
    // Legacy helper returns the same validated free items.
    let plain = gwe_items::items_from_spawn(&objects, &reg);
    assert_eq!(plain.len(), 1);
    assert_eq!(plain[0].spawn_id, 7);
}

#[test]
fn real_labx8_spawn_has_item_objects() {
    use gwe_alife::spawn::SpawnFile;
    use gwe_items::items_from_spawn;

    let path = Path::new(ROOT).join("gamedata/levels/labx8/level.spawn");
    if !path.is_file() || !Path::new(ROOT).join("gamedata/configs").is_dir() {
        eprintln!("skip: no test root/level");
        return;
    }
    let bytes = std::fs::read(&path).expect("read level.spawn");
    let spawn = SpawnFile::parse_level_spawn(&bytes).expect("parse level.spawn");
    let reg = ItemRegistry::load(Path::new(ROOT));
    let items = items_from_spawn(&spawn.objects, &reg);
    eprintln!(
        "labx8: {} spawn objects, {} item spawns",
        spawn.objects.len(),
        items.len()
    );
    assert!(!spawn.objects.is_empty());
    // Every item section resolves to a registry entry.
    for item in &items {
        assert!(reg.get(&item.section).is_some(), "{}", item.section);
    }
}

#[test]
fn healing_consumables_are_classified_from_config_effects() {
    if !Path::new(ROOT).join("gamedata/configs").is_dir() {
        eprintln!("skip: no test root {ROOT}");
        return;
    }
    let reg = ItemRegistry::load(Path::new(ROOT));
    // Medkits restore health through `boost_health_restore` in the GW
    // configs; food with `eat_health` also heals.
    for section in ["medkit", "medkit_army", "medkit_scientic", "medkit_elite", "bread"] {
        let def = reg
            .get(section)
            .unwrap_or_else(|| panic!("{section} in registry"));
        assert_eq!(def.kind, ItemKind::Item, "{section}");
        assert!(def.is_healing_consumable(), "{section} heals");
        assert!(
            def.eat_health > 0.0 || def.boost_health_restore > 0.0,
            "{section}: eat_health {} boost {}",
            def.eat_health,
            def.boost_health_restore
        );
    }
    // `Item` kind entries with no healing effect are never consumables: the
    // PDA, quest document, torch and an artefact.
    for section in ["device_pda", "document", "device_torch", "cev_plastin_1"] {
        let def = reg
            .get(section)
            .unwrap_or_else(|| panic!("{section} in registry"));
        assert_eq!(def.kind, ItemKind::Item, "{section}");
        assert!(!def.is_healing_consumable(), "{section} must not heal");
        assert_eq!(def.eat_health, 0.0, "{section}");
        assert_eq!(def.boost_health_restore, 0.0, "{section}");
    }
    // Harmful food (`eat_health = -0.25`) is not a healing consumable.
    let drug = reg.get("drug_engine").expect("drug_engine");
    assert!(!drug.is_healing_consumable());
    assert_eq!(drug.eat_health, 0.0, "negative eat_health is clamped");
    // Other kinds are never healing consumables.
    let pm = reg.get("wpn_pm_bas").expect("wpn_pm_bas");
    assert!(!pm.is_healing_consumable());
}

#[test]
fn inventory_checked_arithmetic_boundaries() {
    let mut inv = Inventory::new();
    // Zero: ignored, nothing added.
    assert_eq!(inv.add("zero", 0), 0);
    assert!(!inv.remove("zero", 0));
    assert!(inv.is_empty());
    assert_eq!(inv.total_count(), 0);
    // `u32::MAX`: adding to a full stack is refused and changes nothing.
    assert_eq!(inv.try_add("a", u32::MAX), Some(u32::MAX));
    assert_eq!(inv.try_add("a", 1), None);
    assert_eq!(inv.add("a", 1), u32::MAX, "full stack stays unchanged");
    assert_eq!(inv.count("a"), u32::MAX);
    // `u32::MAX - 1` fits one more item, the next one is refused.
    assert_eq!(inv.try_add("b", u32::MAX - 1), Some(u32::MAX - 1));
    assert_eq!(inv.try_add("b", 1), Some(u32::MAX));
    assert_eq!(inv.try_add("b", 1), None);
    assert_eq!(inv.count("b"), u32::MAX);
    // `total_count` sums in `u64`: two full stacks never overflow or panic.
    assert_eq!(inv.total_count(), 2 * u64::from(u32::MAX));
    // Removal boundaries.
    assert!(inv.remove("b", u32::MAX));
    assert_eq!(inv.count("b"), 0);
    assert!(!inv.remove("b", 1));
    // Money: an `i64::MAX` overflow is refused without changing the wallet.
    assert_eq!(inv.try_add_money(i64::MAX), Some(i64::MAX));
    assert_eq!(inv.try_add_money(1), None);
    assert_eq!(inv.money(), i64::MAX);
    assert_eq!(inv.add_money(1), i64::MAX, "overflow leaves the balance");
    inv.set_money(0);
    assert_eq!(inv.try_add_money(i64::MAX - 1), Some(i64::MAX - 1));
    assert_eq!(inv.try_add_money(1), Some(i64::MAX));
    assert_eq!(inv.try_add_money(1), None);
    // Spending and negative credits keep the documented clamping.
    assert!(inv.spend_money(i64::MAX));
    assert_eq!(inv.money(), 0);
    assert!(inv.spend_money(0));
    assert!(!inv.spend_money(-1));
    assert_eq!(inv.add_money(-100), 0);
}
