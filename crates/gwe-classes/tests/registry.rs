//! Tests for the built-in xray-16 class registry and runtime registration.

use std::collections::{BTreeSet, HashSet};
use std::path::Path;

use gwe_classes::{
    clsid_from_text, pack_clsid, ClassCategory, ClassDef, ClassError, ClassRegistry,
};

fn names(defs: &[&ClassDef]) -> Vec<&'static str> {
    let mut names: Vec<&'static str> = defs.iter().map(|def| def.name).collect();
    names.sort_unstable();
    names
}

fn custom(name: &'static str, parent: Option<&'static str>) -> ClassDef {
    ClassDef {
        name,
        parent,
        clsid: None,
        script_class: None,
        category: ClassCategory::Other,
    }
}

#[test]
fn builtin_has_all_xray_classes() {
    let reg = ClassRegistry::builtin();
    assert_eq!(reg.len(), 69, "xray-16 defines 69 CSE_* classes");
    assert!(!reg.is_empty());
    assert_eq!(reg.all().len(), 69);
    for def in reg.all() {
        assert_eq!(
            def.name,
            def.name.to_ascii_lowercase(),
            "built-in names are lowercase Lua names: {}",
            def.name
        );
        assert!(
            def.name.starts_with("cse_"),
            "unexpected class name {}",
            def.name
        );
    }
}

#[test]
fn builtin_names_are_unique() {
    let reg = ClassRegistry::builtin();
    let mut seen = HashSet::new();
    for def in reg.all() {
        assert!(
            seen.insert(def.name.to_ascii_lowercase()),
            "duplicate class name {}",
            def.name
        );
    }
    assert_eq!(seen.len(), reg.len());
}

#[test]
fn builtin_parents_exist_and_acyclic() {
    let reg = ClassRegistry::builtin();
    for def in reg.all() {
        if let Some(parent) = def.parent {
            assert!(
                reg.get(parent).is_some(),
                "parent `{parent}` of `{}` must exist",
                def.name
            );
            assert_ne!(parent, def.name, "`{}` is its own parent", def.name);
        }
        // Walking the primary parent chain always terminates at a root.
        let mut current = Some(def.name);
        let mut steps = 0;
        while let Some(name) = current {
            current = reg.get(name).and_then(|d| d.parent);
            steps += 1;
            assert!(steps <= reg.len(), "cycle in parent chain of {}", def.name);
        }
    }
    // The tree root is cse_abstract; mixin roots have parent None as well.
    assert_eq!(reg.get("cse_abstract").unwrap().parent, None);
    assert_eq!(reg.get("cse_shape").unwrap().parent, None);
    assert_eq!(reg.get("cse_visual").unwrap().parent, None);
}

#[test]
fn builtin_known_parents() {
    let reg = ClassRegistry::builtin();
    let cases = [
        ("cse_abstract", None),
        ("cse_alife_object", Some("cse_abstract")),
        ("cse_alife_dynamic_object", Some("cse_alife_object")),
        (
            "cse_alife_dynamic_object_visual",
            Some("cse_alife_dynamic_object"),
        ),
        ("cse_alife_item", Some("cse_alife_dynamic_object_visual")),
        ("cse_alife_item_weapon", Some("cse_alife_item")),
        (
            "cse_alife_item_weapon_magazined",
            Some("cse_alife_item_weapon"),
        ),
        (
            "cse_alife_item_weapon_auto_shotgun",
            Some("cse_alife_item_weapon_shotgun"),
        ),
        (
            "cse_alife_creature_actor",
            Some("cse_alife_creature_abstract"),
        ),
        ("cse_alife_human_stalker", Some("cse_alife_human_abstract")),
        (
            "cse_alife_human_abstract",
            Some("cse_alife_monster_abstract"),
        ),
        ("cse_alife_car", Some("cse_alife_dynamic_object_visual")),
        ("cse_smart_cover", Some("cse_alife_dynamic_object")),
        (
            "cse_alife_online_offline_group",
            Some("cse_alife_dynamic_object"),
        ),
        ("cse_alife_smart_zone", Some("cse_alife_space_restrictor")),
        ("cse_anomalous_zone", Some("cse_custom_zone")),
        ("cse_zone_visual", Some("cse_anomalous_zone")),
        ("cse_actor_mp", Some("cse_alife_creature_actor")),
        (
            "cse_alife_object_climable",
            Some("cse_alife_dynamic_object"),
        ),
    ];
    for (name, parent) in cases {
        let def = reg.get(name).unwrap_or_else(|| panic!("missing {name}"));
        assert_eq!(def.parent, parent, "parent of {name}");
    }
}

#[test]
fn is_a_weapon_chain() {
    let reg = ClassRegistry::builtin();
    for base in [
        "cse_alife_item",
        "cse_alife_dynamic_object_visual",
        "cse_alife_dynamic_object",
        "cse_alife_object",
        "cse_abstract",
        "cse_alife_item_weapon",
    ] {
        assert!(
            reg.is_a("cse_alife_item_weapon", base),
            "cse_alife_item_weapon should be a {base}"
        );
    }
    assert!(reg.is_a("cse_alife_item_weapon", "cse_alife_inventory_item"));
    assert!(!reg.is_a("cse_alife_item_weapon", "cse_alife_creature_abstract"));
    assert!(!reg.is_a("cse_alife_item_weapon", "cse_alife_item_ammo"));
    assert!(!reg.is_a("cse_abstract", "cse_alife_object"));
    // Unknown names never match.
    assert!(!reg.is_a("cse_does_not_exist", "cse_abstract"));
    assert!(!reg.is_a("cse_abstract", "cse_does_not_exist"));
    assert!(!reg.is_a("nope", "nope"));
}

#[test]
fn is_a_actor_creature_and_mixins() {
    let reg = ClassRegistry::builtin();
    assert!(reg.is_a("cse_alife_creature_actor", "cse_alife_creature_abstract"));
    assert!(reg.is_a("cse_actor_mp", "cse_alife_creature_actor"));
    assert!(reg.is_a("cse_actor_mp", "cse_abstract"));
    // Multiple C++ inheritance: secondary bases are honoured by is_a.
    assert!(reg.is_a("cse_alife_creature_actor", "cse_alife_trader_abstract"));
    assert!(reg.is_a("cse_alife_creature_actor", "cse_ph_skeleton"));
    assert!(reg.is_a("cse_alife_human_abstract", "cse_alife_monster_abstract"));
    assert!(reg.is_a("cse_alife_human_abstract", "cse_alife_trader_abstract"));
    assert!(reg.is_a("cse_alife_item", "cse_alife_inventory_item"));
    assert!(reg.is_a("cse_alife_monster_rat", "cse_alife_inventory_item"));
    assert!(reg.is_a("cse_zone_visual", "cse_anomalous_zone"));
    assert!(reg.is_a("cse_zone_visual", "cse_visual"));
    assert!(reg.is_a("cse_alife_object_climable", "cse_shape"));
    assert!(reg.is_a("cse_alife_object_climable", "cse_alife_dynamic_object"));
    assert_eq!(
        reg.secondary_bases("cse_alife_human_abstract"),
        vec!["cse_alife_trader_abstract"]
    );
    assert_eq!(
        reg.secondary_bases("cse_alife_creature_actor"),
        vec!["cse_alife_trader_abstract", "cse_ph_skeleton"]
    );
    assert!(reg.secondary_bases("cse_abstract").is_empty());
    assert!(reg.secondary_bases("unknown").is_empty());
}

#[test]
fn children_follow_the_primary_parent() {
    let reg = ClassRegistry::builtin();
    assert_eq!(
        names(&reg.children("cse_alife_item")),
        vec![
            "cse_alife_item_ammo",
            "cse_alife_item_artefact",
            "cse_alife_item_bolt",
            "cse_alife_item_custom_outfit",
            "cse_alife_item_detector",
            "cse_alife_item_document",
            "cse_alife_item_explosive",
            "cse_alife_item_grenade",
            "cse_alife_item_helmet",
            "cse_alife_item_pda",
            "cse_alife_item_torch",
            "cse_alife_item_weapon",
        ]
    );
    assert_eq!(
        names(&reg.children("cse_abstract")),
        vec![
            "cse_abstract_visual",
            "cse_alife_graph_point",
            "cse_alife_object",
            "cse_spectator",
            "cse_temporary",
        ]
    );
    assert_eq!(
        names(&reg.children("cse_alife_human_stalker")),
        Vec::<&str>::new()
    );
    assert!(reg.children("cse_nope").is_empty());
}

#[test]
fn descendants_include_transitive_and_secondary() {
    let reg = ClassRegistry::builtin();
    let items = reg.descendants("cse_alife_item");
    let item_names = names(&items);
    assert!(item_names.contains(&"cse_alife_item_weapon"));
    assert!(item_names.contains(&"cse_alife_item_weapon_magazined"));
    assert!(item_names.contains(&"cse_alife_item_weapon_auto_shotgun"));
    assert!(item_names.contains(&"cse_alife_item_ammo"));
    assert!(
        !item_names.contains(&"cse_alife_item"),
        "descendants exclude the base itself"
    );
    assert!(items.iter().all(|def| reg.is_a(def.name, "cse_alife_item")));

    assert_eq!(
        names(&reg.descendants("cse_alife_creature_actor")),
        vec!["cse_actor_mp"]
    );
    // cse_alife_inventory_item is a secondary base of cse_alife_item.
    let inventory = names(&reg.descendants("cse_alife_inventory_item"));
    assert!(inventory.contains(&"cse_alife_item"));
    assert!(inventory.contains(&"cse_alife_monster_rat"));
    assert!(!inventory.contains(&"cse_alife_inventory_item"));
    assert!(reg.descendants("cse_nope").is_empty());
}

#[test]
fn lookup_is_case_insensitive_and_has_aliases() {
    let reg = ClassRegistry::builtin();
    for query in [
        "cse_alife_item_weapon",
        "CSE_ALIFE_ITEM_WEAPON",
        "Cse_Alife_Item_Weapon",
    ] {
        let def = reg.get(query).unwrap_or_else(|| panic!("missing {query}"));
        assert_eq!(def.name, "cse_alife_item_weapon");
    }
    assert!(reg.get("cse_missing").is_none());
    // xray-16 exports this one as mixed-case "CSE_AbstractVisual".
    assert_eq!(
        reg.get("CSE_AbstractVisual").map(|def| def.name),
        Some("cse_abstract_visual")
    );
    assert_eq!(
        reg.get("cse_abstract_visual").map(|def| def.name),
        Some("cse_abstract_visual")
    );
    assert!(reg.is_a("CSE_ALIFE_ITEM_WEAPON", "CSE_ALIFE_ITEM"));
}

#[test]
fn clsid_lookup_and_packing() {
    let reg = ClassRegistry::builtin();
    let with_clsid = reg.all().iter().filter(|def| def.clsid.is_some()).count();
    assert_eq!(with_clsid, 49, "classes with a factory CLSID in xray-16");

    for def in reg.all() {
        let texts = reg.clsid_texts(def.name);
        match def.clsid {
            Some(clsid) => {
                assert!(!texts.is_empty(), "{} has clsid but no text", def.name);
                assert_eq!(
                    clsid_from_text(texts[0]),
                    clsid,
                    "{} clsid must match its primary CLSID text",
                    def.name
                );
                if def.name != "cse_actor_mp" {
                    assert_eq!(
                        reg.by_clsid(clsid).map(|d| d.name),
                        Some(def.name),
                        "by_clsid round-trip for {}",
                        def.name
                    );
                }
                for text in texts {
                    assert!(
                        reg.by_clsid(clsid_from_text(text)).is_some(),
                        "alias clsid text {text:?} of {} is indexed",
                        def.name
                    );
                }
            }
            None => {
                // Classes without a factory CLSID may still carry GlobalWar
                // `class = ...` alias texts (e.g. `cse_alife_item_helmet` ->
                // `E_HLMET`); their hash resolves to the class as well.
                for text in texts {
                    assert_eq!(
                        reg.by_clsid_text(text).map(|d| d.name),
                        Some(def.name),
                        "alias text {text:?} of {} resolves to the class",
                        def.name
                    );
                    assert_eq!(
                        reg.by_clsid(clsid_from_text(text)).map(|d| d.name),
                        Some(def.name),
                        "alias hash of {text:?} resolves to {}",
                        def.name
                    );
                }
            }
        }
    }

    assert_eq!(
        reg.by_clsid_text("W_KNIFE").map(|def| def.name),
        Some("cse_alife_item_weapon")
    );
    assert_eq!(
        reg.by_clsid_text("w_knife").map(|def| def.name),
        Some("cse_alife_item_weapon")
    );
    assert_eq!(
        reg.by_clsid_text("W_KNIFE ").map(|def| def.name),
        Some("cse_alife_item_weapon")
    );
    assert_eq!(
        reg.by_clsid_text("AI_STL").map(|def| def.name),
        Some("cse_alife_human_stalker")
    );
    assert_eq!(
        reg.by_clsid_text("Z_CFIRE").map(|def| def.name),
        Some("cse_anomalous_zone")
    );
    assert_eq!(
        reg.by_clsid_text("SMRTCOVR").map(|def| def.name),
        Some("cse_smart_cover")
    );
    assert_eq!(
        reg.by_clsid_text("AMMO").map(|def| def.name),
        Some("cse_alife_item_ammo"),
        "short texts are padded with spaces like X-Ray TEXT2CLSID"
    );
    assert!(reg.by_clsid_text("XX_UNKNOWN").is_none());
    assert!(reg.by_clsid(0).is_none());
    assert_eq!(reg.clsid_text("cse_alife_item_weapon"), Some("W_KNIFE "));
    assert_eq!(reg.clsid_text("cse_abstract"), None);

    // O_ACTOR is shared by the single-player actor and the MP actor subclass;
    // the first registered class (the base) owns the lookup.
    let actor_clsid = clsid_from_text("O_ACTOR ");
    assert_eq!(
        reg.get("cse_alife_creature_actor").unwrap().clsid,
        Some(actor_clsid)
    );
    assert_eq!(reg.get("cse_actor_mp").unwrap().clsid, Some(actor_clsid));
    assert_eq!(
        reg.by_clsid(actor_clsid).map(|def| def.name),
        Some("cse_alife_creature_actor")
    );

    // The exact 64-bit xray-16 CLASS_ID packing (xray::make_clsid).
    assert_eq!(pack_clsid("AI_STL"), 0x4149_5f53_544c_2020);
    assert_eq!(pack_clsid("AI_STL"), pack_clsid("AI_STL  "));
    assert_eq!(pack_clsid("O_ACTOR"), 0x4f5f_4143_544f_5220);
    assert_eq!(clsid_from_text("ai_stl"), clsid_from_text("AI_STL  "));
}

#[test]
fn script_class_mapping_from_gw_scripts() {
    let reg = ClassRegistry::builtin();
    let cases = [
        ("cse_alife_creature_actor", "se_actor"),
        ("cse_alife_item_artefact", "se_artefact"),
        ("cse_alife_car", "se_car"),
        ("cse_alife_helicopter", "se_heli"),
        ("cse_alife_level_changer", "se_level_changer"),
        ("cse_alife_monster_base", "se_monster"),
        ("cse_smart_cover", "se_smart_cover"),
        ("cse_alife_online_offline_group", "se_squad"),
        ("cse_alife_human_stalker", "se_stalker"),
        ("cse_alife_trader", "se_trader"),
        ("cse_anomalous_zone", "se_zone_anom"),
        ("cse_torrid_zone", "se_zone_torrid"),
        ("cse_zone_visual", "se_zone_visual"),
        ("cse_alife_space_restrictor", "se_restrictor"),
        ("cse_alife_item", "se_item"),
        ("cse_alife_item_weapon", "se_weapon"),
        ("cse_alife_item_weapon_magazined", "se_weapon_magazined"),
        ("cse_alife_item_weapon_shotgun", "se_weapon_shotgun"),
        (
            "cse_alife_item_weapon_auto_shotgun",
            "se_weapon_automatic_shotgun",
        ),
        ("cse_alife_item_custom_outfit", "se_outfit"),
        ("cse_alife_item_ammo", "se_ammo"),
        ("cse_alife_item_bolt", "se_item_bolt"),
        ("cse_alife_object_hanging_lamp", "se_lamp"),
        ("cse_alife_inventory_box", "se_invbox"),
        ("cse_alife_item_pda", "se_pda"),
        ("cse_alife_mounted_weapon", "se_mgun"),
    ];
    for (class, script) in cases {
        let def = reg.get(class).unwrap_or_else(|| panic!("missing {class}"));
        assert_eq!(def.script_class, Some(script), "script class of {class}");
        assert!(
            reg.script_classes(class).contains(&script),
            "{class} lists {script}"
        );
        assert_eq!(reg.script_classes(class)[0], script);
    }

    // One cse class may back several se classes.
    assert_eq!(
        reg.script_classes("cse_alife_item"),
        ["se_item", "se_eatable", "CSE_NewAttachableItem"]
    );
    assert_eq!(
        reg.script_classes("cse_alife_object_physic"),
        ["se_physic", "se_layout_decor"]
    );
    assert_eq!(
        reg.script_classes("cse_alife_online_offline_group"),
        ["se_squad", "sim_squad_scripted"]
    );
    assert_eq!(
        reg.script_classes("cse_alife_smart_zone"),
        ["se_smart_terrain"]
    );

    let with_script = reg
        .all()
        .iter()
        .filter(|def| def.script_class.is_some())
        .count();
    assert_eq!(with_script, 34);
    let total: usize = reg
        .all()
        .iter()
        .map(|def| reg.script_classes(def.name).len())
        .sum();
    assert_eq!(total, 38, "se_* classes wired in GW scripts");
    assert!(reg.script_classes("cse_abstract").is_empty());
    assert!(reg.script_classes("unknown").is_empty());
}

#[test]
fn categories_are_assigned() {
    let reg = ClassRegistry::builtin();
    let mut counts = std::collections::BTreeMap::new();
    for def in reg.all() {
        *counts.entry(def.category.as_str()).or_insert(0usize) += 1;
    }
    let expected = [
        ("abstract", 3),
        ("actor", 2),
        ("alife_object", 1),
        ("ammo", 1),
        ("anomaly", 3),
        ("creature", 5),
        ("dynamic_object", 9),
        ("helicopter", 1),
        ("item", 10),
        ("monster", 5),
        ("other", 8),
        ("outfit", 2),
        ("restrictor", 2),
        ("smart_cover", 1),
        ("squad", 3),
        ("trader", 2),
        ("vehicle", 1),
        ("weapon", 7),
        ("zone", 3),
    ];
    let expected_map: std::collections::BTreeMap<&str, usize> = expected.into_iter().collect();
    assert_eq!(counts, expected_map);
    assert_eq!(counts.values().sum::<usize>(), 69);

    assert_eq!(
        reg.get("cse_alife_item_weapon").unwrap().category,
        ClassCategory::Weapon
    );
    assert_eq!(
        reg.get("cse_alife_item_custom_outfit").unwrap().category,
        ClassCategory::Outfit
    );
    assert_eq!(
        reg.get("cse_alife_creature_actor").unwrap().category,
        ClassCategory::Actor
    );
    assert_eq!(
        reg.get("cse_smart_cover").unwrap().category,
        ClassCategory::SmartCover
    );
    assert_eq!(
        reg.get("cse_alife_helicopter").unwrap().category,
        ClassCategory::Helicopter
    );
    assert_eq!(
        reg.get("cse_alife_car").unwrap().category,
        ClassCategory::Vehicle
    );
}

#[test]
fn category_names_round_trip() {
    for category in ClassCategory::ALL {
        let name = category.as_str();
        assert_eq!(ClassCategory::from_name(name), Some(category));
        assert_eq!(
            ClassCategory::from_name(&name.to_ascii_uppercase()),
            Some(category)
        );
        assert_eq!(category.to_string(), name);
    }
    assert_eq!(ClassCategory::ALL.len(), 19);
    assert_eq!(ClassCategory::from_name("no_such_category"), None);
}

#[test]
fn iterate_registry() {
    let reg = ClassRegistry::builtin();
    assert_eq!(reg.iter().count(), reg.len());
    assert_eq!(IntoIterator::into_iter(reg).count(), reg.len());
    assert_eq!(reg.iter().map(|def| def.name).collect::<Vec<_>>().len(), 69);
    let empty = ClassRegistry::new();
    assert!(empty.is_empty());
    assert_eq!(empty.len(), 0);
    assert_eq!(empty.iter().count(), 0);
}

#[test]
fn register_custom_class() {
    let mut reg = ClassRegistry::new();
    reg.register(custom("custom_root", None)).unwrap();
    reg.register(ClassDef {
        name: "custom_child",
        parent: Some("custom_root"),
        clsid: Some(42),
        script_class: Some("se_custom"),
        category: ClassCategory::Item,
    })
    .unwrap();
    reg.register(custom("custom_grandchild", Some("CUSTOM_CHILD")))
        .unwrap();

    assert_eq!(reg.len(), 3);
    assert_eq!(reg.get("custom_root").unwrap().parent, None);
    assert_eq!(reg.children("custom_root").len(), 1);
    assert_eq!(names(&reg.children("custom_root")), vec!["custom_child"]);
    assert!(reg.is_a("custom_grandchild", "custom_root"));
    assert!(reg.is_a("CUSTOM_GRANDCHILD", "CUSTOM_CHILD"));
    assert!(reg.is_a("custom_child", "custom_child"));
    assert!(!reg.is_a("custom_root", "custom_child"));
    assert_eq!(
        names(&reg.descendants("custom_root")),
        vec!["custom_child", "custom_grandchild"]
    );
    assert_eq!(reg.by_clsid(42).map(|def| def.name), Some("custom_child"));
    assert_eq!(reg.script_classes("custom_child"), ["se_custom"]);
    assert!(reg.clsid_texts("custom_child").is_empty());
    assert!(reg.secondary_bases("custom_child").is_empty());
    assert_eq!(
        reg.get("custom_child").unwrap().category,
        ClassCategory::Item
    );

    // Built-in registry is unaffected by modifying another registry.
    assert_eq!(ClassRegistry::builtin().len(), 69);
    assert!(ClassRegistry::builtin().get("custom_root").is_none());
}

#[test]
fn register_errors() {
    let mut reg = ClassRegistry::builtin().clone();

    assert_eq!(reg.register(custom("", None)), Err(ClassError::EmptyName));
    assert_eq!(
        reg.register(custom("   ", None)),
        Err(ClassError::EmptyName)
    );
    assert_eq!(
        reg.register(custom("cse_abstract", None)),
        Err(ClassError::DuplicateName("cse_abstract".to_owned()))
    );
    assert_eq!(
        reg.register(custom("CSE_Abstract", Some("cse_abstract"))),
        Err(ClassError::DuplicateName("CSE_Abstract".to_owned()))
    );
    assert_eq!(
        reg.register(custom("custom_orphan", Some("missing_parent"))),
        Err(ClassError::UnknownParent("missing_parent".to_owned()))
    );
    assert_eq!(
        reg.register(custom("custom_blank_parent", Some("  "))),
        Err(ClassError::UnknownParent("  ".to_owned()))
    );
    // Self-parenting is a cycle.
    assert_eq!(
        reg.register(custom("loop", Some("loop"))),
        Err(ClassError::Cycle("loop".to_owned()))
    );
    assert_eq!(
        reg.register(custom("Loop", Some("loop"))),
        Err(ClassError::Cycle("Loop".to_owned()))
    );
    // Failed registrations leave the registry untouched.
    assert_eq!(reg.len(), 69);
    assert!(reg.get("custom_orphan").is_none());

    let err = ClassError::DuplicateName("x".to_owned());
    assert!(err.to_string().contains('x'));
    assert!(ClassError::UnknownParent("p".to_owned())
        .to_string()
        .contains('p'));
    assert!(ClassError::Cycle("c".to_owned()).to_string().contains('c'));
    assert!(!ClassError::EmptyName.to_string().is_empty());
}

#[test]
fn register_clsid_does_not_steal_existing_slot() {
    let mut reg = ClassRegistry::builtin().clone();
    let knife = clsid_from_text("W_KNIFE");
    reg.register(ClassDef {
        name: "custom_weapon",
        parent: Some("cse_alife_item_weapon"),
        clsid: Some(knife),
        script_class: None,
        category: ClassCategory::Weapon,
    })
    .unwrap();
    assert_eq!(
        reg.by_clsid(knife).map(|def| def.name),
        Some("cse_alife_item_weapon"),
        "first owner keeps the CLSID slot"
    );

    let mut fresh = ClassRegistry::new();
    fresh.register(custom("custom_root", None)).unwrap();
    fresh
        .register(ClassDef {
            name: "custom_item",
            parent: Some("custom_root"),
            clsid: Some(7),
            script_class: None,
            category: ClassCategory::Item,
        })
        .unwrap();
    assert_eq!(fresh.by_clsid(7).map(|def| def.name), Some("custom_item"));
}

#[test]
fn clsid_text_aliases_resolve_globalwar_class_texts() {
    let reg = ClassRegistry::builtin();
    let cases = [
        ("S_ACTOR", "cse_alife_creature_actor"),
        ("AI_STL_S", "cse_alife_human_stalker"),
        ("AI_TRD_S", "cse_alife_trader"),
        ("C_HLCP_S", "cse_alife_helicopter"),
        ("SCRPTCAR", "cse_alife_car"),
        ("SMRTTRRN", "cse_alife_smart_zone"),
        ("SMRT_C_S", "cse_smart_cover"),
        ("GWLYDCR", "cse_alife_object_physic"),
        ("O_PHYS_S", "cse_alife_object_physic"),
        ("O_DSTR_S", "cse_alife_object_physic"),
        ("SM_BOARW", "cse_alife_monster_base"),
        ("SM_RAT", "cse_alife_monster_base"),
        ("SM_DOG_F", "cse_alife_monster_base"),
        ("Z_CFIRE", "cse_anomalous_zone"),
        ("ZS_TORRD", "cse_torrid_zone"),
        ("AMMO_S", "cse_alife_item_ammo"),
        ("S_VOG25", "cse_alife_item_ammo"),
        ("S_OG7B", "cse_alife_item_ammo"),
        ("S_M209", "cse_alife_item_ammo"),
        ("G_F1", "cse_alife_item_grenade"),
        ("WP_ASHTG", "cse_alife_item_weapon_auto_shotgun"),
        ("W_AK74", "cse_alife_item_weapon_magazined_w_gl"),
        ("EQU_STLK", "cse_alife_item_custom_outfit"),
        ("E_HLMET", "cse_alife_item_helmet"),
        ("S_BOLT", "cse_alife_item_bolt"),
        ("DET_SCIE", "cse_alife_item_detector"),
        ("S_FOOD", "cse_alife_item"),
        ("S_INVBOX", "cse_alife_inventory_box"),
        ("ON_OFF_S", "cse_alife_online_offline_group"),
    ];
    assert!(cases.len() >= 10);
    for (text, expected) in cases {
        assert_eq!(
            reg.by_clsid_text(text).map(|def| def.name),
            Some(expected),
            "CLSID text {text:?}"
        );
        // The same text indexed by its hash resolves to the same class.
        assert_eq!(
            reg.by_clsid(clsid_from_text(text)).map(|def| def.name),
            Some(expected),
            "CLSID hash of {text:?}"
        );
        assert!(
            reg.clsid_texts(expected)
                .iter()
                .any(|listed| listed.trim() == text),
            "{expected} lists alias text {text:?}"
        );
        // Case-insensitive and space-padded lookup.
        assert_eq!(
            reg.by_clsid_text(&format!("{text}  ")).map(|def| def.name),
            Some(expected),
            "padded {text:?}"
        );
    }
    // Unknown / editor-only texts stay unresolved.
    for text in ["AI_SPGRP", "EVENT", "W_MOUNTD", "NO_SUCH"] {
        assert!(
            reg.by_clsid_text(text).is_none(),
            "{text} must stay unknown"
        );
    }
}

#[test]
fn by_clsid_text_and_by_clsid_pick_the_same_class() {
    let reg = ClassRegistry::builtin();
    // O_ACTOR is shared by CSE_ALifeCreatureActor and CSE_ActorMP: both
    // lookups resolve to the base class in registry order.
    let actor = clsid_from_text("O_ACTOR ");
    assert_eq!(
        reg.by_clsid_text("O_ACTOR ").map(|def| def.name),
        Some("cse_alife_creature_actor")
    );
    assert_eq!(
        reg.by_clsid(actor).map(|def| def.name),
        Some("cse_alife_creature_actor")
    );
    assert_eq!(
        reg.by_clsid_text("O_ACTOR").map(|def| def.name),
        reg.by_clsid(actor).map(|def| def.name),
        "text and hash lookups agree for shared CLSIDs"
    );
    // The subclass still lists the shared text; the duplicate is allowed.
    assert!(reg.clsid_texts("cse_actor_mp").contains(&"O_ACTOR "));
    assert_eq!(
        reg.get("cse_actor_mp").and_then(|def| def.clsid),
        Some(actor)
    );
    for def in reg.all() {
        for text in reg.clsid_texts(def.name) {
            assert_eq!(
                reg.by_clsid(clsid_from_text(text)).map(|d| d.name),
                reg.by_clsid_text(text).map(|d| d.name),
                "text/hash owner mismatch for `{text}` of {}",
                def.name
            );
        }
    }
}

/// Unique `class = <text>` values observed in the GlobalWar configs
/// (`D:\Games\GlobalWarRust\gamedata\configs\**\*.ltx`); the coverage test
/// below does not depend on the drive being present.
const GLOBALWAR_CONFIG_CLASS_TEXTS: &[&str] = &[
    "AF_CTA", "AI_CROW", "AI_FLE_G", "AI_GRAPH", "AI_PHANT", "AI_SPGRP",
    "AI_STL_S", "AI_TRD_S", "AMMO", "AMMO_S", "ARTEFACT", "C_HLCP_S", "D_FLARE",
    "D_PDA", "DET_ADVA", "DET_ELIT", "DET_SCIE", "DET_SIMP", "E_HLMET",
    "EQ_BAKPK", "EQU_EXO", "EQU_MLTR", "EQU_SCIE", "EQU_STLK", "EVENT", "G_F1",
    "G_FAKE", "G_RGD5", "G_RPG7", "GWLYDCR", "II_ANTIR", "II_ATTCH", "II_BANDG",
    "II_BOTTL", "II_BTTCH", "II_DOC", "II_EXPLO", "II_FOOD", "II_MEDKI",
    "LVL_CHNG", "MP_PLBAG", "NW_ATTCH", "O_ACTOR", "O_BRKBL", "O_CLMBL",
    "O_DSTR_S", "O_HLDR_E", "O_PHYS_S", "O_PHYSIC", "O_SEARCH", "ON_OFF_S",
    "P_DSTRBL", "P_SKELET", "S_ACTOR", "S_BOLT", "S_FOOD", "S_INVBOX", "S_M209",
    "S_MEDKI", "S_OG7B", "S_PDA", "S_VOG25", "SCRIPTZN", "SCRPTART", "SCRPTCAR",
    "SCRPTOBJ", "SM_BLOOD", "SM_BOARW", "SM_BURER", "SM_CAT_S", "SM_CHIMS",
    "SM_CONTR", "SM_DOG_F", "SM_DOG_P", "SM_DOG_S", "SM_FLESH", "SM_GIANT",
    "SM_IZLOM", "SM_P_DOG", "SM_POLTR", "SM_RAT", "SM_SNORK", "SM_TUSHK",
    "SM_ZOMBI", "SMRT_C_S", "SMRTTRRN", "SO_HLAMP", "SPC_RS_S", "SPECT",
    "TORCH_S", "W_AK74", "W_BINOC", "W_BM16", "W_FORT", "W_GLAUNC", "W_GROZA",
    "W_HPSA", "W_KNIFE", "W_MOUNTD", "W_PM", "W_RG6", "W_RPG7", "W_SCOPE",
    "W_SHOTGN", "W_SILENC", "W_STMGUN", "W_SVD", "W_USP45", "W_VAL", "WP_AK74",
    "WP_ASHTG", "WP_BINOC", "WP_BM16", "WP_GLAUN", "WP_HPSA", "WP_KNIFE",
    "WP_LR300", "WP_PM", "WP_RG6", "WP_RPG7", "WP_SCOPE", "WP_SILEN", "WP_SSRS",
    "WP_SVD", "WP_USP45", "WP_VAL", "Z_CFIRE", "Z_MBALD", "Z_TEAMBS", "Z_TORRID",
    "ZS_BFUZZ", "ZS_GALAN", "ZS_MBALD", "ZS_MINCE", "ZS_NGRAV", "ZS_RADIO",
    "ZS_TORRD",
];

#[test]
fn globalwar_config_class_texts_are_resolved() {
    let reg = ClassRegistry::builtin();
    let resolved = GLOBALWAR_CONFIG_CLASS_TEXTS
        .iter()
        .filter(|text| reg.by_clsid_text(text).is_some())
        .count();
    let total = GLOBALWAR_CONFIG_CLASS_TEXTS.len();
    assert!(
        resolved * 100 >= total * 90,
        "resolved {resolved} of {total} config class texts (< 90%)"
    );
    // Every unresolved text must be one of the documented editor/stub texts.
    let unresolved: Vec<&str> = GLOBALWAR_CONFIG_CLASS_TEXTS
        .iter()
        .copied()
        .filter(|text| reg.by_clsid_text(text).is_none())
        .collect();
    for text in &unresolved {
        assert!(
            ["AI_SPGRP", "EVENT", "W_MOUNTD"].contains(text),
            "unexpected unresolved config class text {text}"
        );
    }
    assert!(total >= 130, "config text sample is incomplete: {total}");

    // When the real GlobalWar config tree is present, scan it and require the
    // same coverage over the live `class = ...` values.
    let root = Path::new(r"D:\Games\GlobalWarRust\gamedata\configs");
    if !root.is_dir() {
        eprintln!("skipping live config scan: {} is absent", root.display());
        return;
    }
    let mut texts = BTreeSet::new();
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let entries = match std::fs::read_dir(&dir) {
            Ok(entries) => entries,
            Err(_) => continue,
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                stack.push(path);
            } else if path
                .extension()
                .and_then(|ext| ext.to_str())
                .is_some_and(|ext| ext.eq_ignore_ascii_case("ltx"))
            {
                let Ok(bytes) = std::fs::read(&path) else {
                    continue;
                };
                for line in String::from_utf8_lossy(&bytes).lines() {
                    let line = line.trim();
                    if let Some(rest) = line.strip_prefix("class") {
                        let rest = rest.trim_start();
                        if let Some(value) = rest.strip_prefix('=') {
                            let value = value.split(';').next().unwrap_or("").trim();
                            if !value.is_empty() {
                                texts.insert(value.to_owned());
                            }
                        }
                    }
                }
            }
        }
    }
    let resolved = texts
        .iter()
        .filter(|text| reg.by_clsid_text(text).is_some())
        .count();
    let total = texts.len();
    assert!(total >= 100, "unexpectedly few config class texts: {total}");
    assert!(
        resolved * 100 >= total * 90,
        "live config coverage {resolved}/{total} (< 90%)"
    );
    for text in &texts {
        if reg.by_clsid_text(text).is_none() {
            eprintln!("unresolved config class text: {text}");
        }
    }
}
