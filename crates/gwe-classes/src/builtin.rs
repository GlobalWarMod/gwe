//! Generated table of the 69 xray-16 `CSE_*` server classes (wave 17A).
//!
//! Sources (xray-16, `src/xrServerEntities/` unless noted):
//! * class definitions, inheritance, category: `xrServer_Object_Base.h`,
//!   `xrServer_Objects.h`, `xrServer_Objects_Abstract.h`, `xrServer_Objects_ALife.h`,
//!   `xrServer_Objects_ALife_Items.h`, `xrServer_Objects_ALife_Monsters.h`,
//!   `xrServer_Objects_Alife_Smartcovers.h`/`.cpp`, `src/xrGame/actor_mp_server.h`;
//! * Lua export names: `xrServer_Objects*_script*.cpp`;
//! * 8-char CLSID texts: `clsid_game.h` + `object_factory_register.cpp`;
//! * script classes: `GlobalWar/gamedata/scripts/se_*.script`, `smart_terrain.script`,
//!   `sim_squad_scripted.script`, `gw_level_layout_se.script`.

use crate::{ClassCategory, ClassDef};

/// All 69 `CSE_*` classes defined in xray-16, parents before children.
///
/// `clsid` holds the FNV-1a 32-bit hash of the primary 8-char X-Ray CLSID text
/// ([`crate::clsid_from_text`]); all CLSID texts of a class are in [`CLSIDS`] and the
/// exact 64-bit X-Ray `CLASS_ID` packing is [`crate::pack_clsid`].
pub(crate) const CLASSES: &[ClassDef] = &[
    // CSE_Abstract @ xrServerEntities\xrServer_Object_Base.h:55
    ClassDef {
        name: "cse_abstract",
        parent: None,
        clsid: None,
        script_class: None,
        category: ClassCategory::Abstract,
    },
    // CSE_AbstractVisual @ xrServerEntities\xrServer_Objects.h:259
    ClassDef {
        name: "cse_abstract_visual",
        parent: Some("cse_abstract"),
        clsid: None,
        script_class: None,
        category: ClassCategory::Abstract,
    },
    // CSE_ALifeGraphPoint @ xrServerEntities\xrServer_Objects_ALife.h:93
    ClassDef {
        name: "cse_alife_graph_point",
        parent: Some("cse_abstract"),
        clsid: Some(0xd2439184), // "AI_GRAPH"
        script_class: None,
        category: ClassCategory::Other,
    },
    // CSE_ALifeObject @ xrServerEntities\xrServer_Objects_ALife.h:119
    ClassDef {
        name: "cse_alife_object",
        parent: Some("cse_abstract"),
        clsid: None,
        script_class: None,
        category: ClassCategory::AlifeObject,
    },
    // CSE_ALifeDynamicObject @ xrServerEntities\xrServer_Objects_ALife.h:301
    ClassDef {
        name: "cse_alife_dynamic_object",
        parent: Some("cse_alife_object"),
        clsid: None,
        script_class: None,
        category: ClassCategory::DynamicObject,
    },
    // CSE_ALifeDynamicObjectVisual @ xrServerEntities\xrServer_Objects_ALife.h:341
    ClassDef {
        name: "cse_alife_dynamic_object_visual",
        parent: Some("cse_alife_dynamic_object"),
        clsid: Some(0x298d217c), // "SCRPTOBJ"
        script_class: None,
        category: ClassCategory::DynamicObject,
    },
    // CSE_ALifeCar @ xrServerEntities\xrServer_Objects_ALife.h:653
    ClassDef {
        name: "cse_alife_car",
        parent: Some("cse_alife_dynamic_object_visual"),
        clsid: Some(0x2d69498b), // "C_NIVA  "
        script_class: Some("se_car"),
        category: ClassCategory::Vehicle,
    },
    // CSE_ALifeCreatureAbstract @ xrServerEntities\xrServer_Objects_ALife_Monsters.h:255
    ClassDef {
        name: "cse_alife_creature_abstract",
        parent: Some("cse_alife_dynamic_object_visual"),
        clsid: None,
        script_class: None,
        category: ClassCategory::Creature,
    },
    // CSE_ALifeCreatureActor @ xrServerEntities\xrServer_Objects_ALife_Monsters.h:421
    ClassDef {
        name: "cse_alife_creature_actor",
        parent: Some("cse_alife_creature_abstract"),
        clsid: Some(0x095c6698), // "O_ACTOR "
        script_class: Some("se_actor"),
        category: ClassCategory::Actor,
    },
    // CSE_ActorMP @ xrGame\actor_mp_server.h:6
    ClassDef {
        name: "cse_actor_mp",
        parent: Some("cse_alife_creature_actor"),
        clsid: Some(0x095c6698), // "O_ACTOR "
        script_class: None,
        category: ClassCategory::Actor,
    },
    // CSE_ALifeCreatureCrow @ xrServerEntities\xrServer_Objects_ALife_Monsters.h:476
    ClassDef {
        name: "cse_alife_creature_crow",
        parent: Some("cse_alife_creature_abstract"),
        clsid: Some(0x2b85f575), // "AI_CROW "
        script_class: None,
        category: ClassCategory::Creature,
    },
    // CSE_ALifeCreaturePhantom @ xrServerEntities\xrServer_Objects_ALife_Monsters.h:494
    ClassDef {
        name: "cse_alife_creature_phantom",
        parent: Some("cse_alife_creature_abstract"),
        clsid: Some(0x8912a551), // "AI_PHANT"
        script_class: None,
        category: ClassCategory::Creature,
    },
    // CSE_ALifeMonsterAbstract @ xrServerEntities\xrServer_Objects_ALife_Monsters.h:323
    ClassDef {
        name: "cse_alife_monster_abstract",
        parent: Some("cse_alife_creature_abstract"),
        clsid: None,
        script_class: None,
        category: ClassCategory::Monster,
    },
    // CSE_ALifeHumanAbstract @ xrServerEntities\xrServer_Objects_ALife_Monsters.h:639
    ClassDef {
        name: "cse_alife_human_abstract",
        parent: Some("cse_alife_monster_abstract"),
        clsid: None,
        script_class: None,
        category: ClassCategory::Creature,
    },
    // CSE_ALifeHumanStalker @ xrServerEntities\xrServer_Objects_ALife_Monsters.h:694
    ClassDef {
        name: "cse_alife_human_stalker",
        parent: Some("cse_alife_human_abstract"),
        clsid: Some(0xd79285f9), // "AI_STL  "
        script_class: Some("se_stalker"),
        category: ClassCategory::Creature,
    },
    // CSE_ALifeMonsterBase @ xrServerEntities\xrServer_Objects_ALife_Monsters.h:591
    ClassDef {
        name: "cse_alife_monster_base",
        parent: Some("cse_alife_monster_abstract"),
        clsid: Some(0x9bd55ff6), // "AI_FLESH"
        script_class: Some("se_monster"),
        category: ClassCategory::Monster,
    },
    // CSE_ALifePsyDogPhantom @ xrServerEntities\xrServer_Objects_ALife_Monsters.h:620
    ClassDef {
        name: "cse_alife_psydog_phantom",
        parent: Some("cse_alife_monster_base"),
        clsid: Some(0xd9c4b01b), // "AI_DOG_F"
        script_class: None,
        category: ClassCategory::Monster,
    },
    // CSE_ALifeMonsterRat @ xrServerEntities\xrServer_Objects_ALife_Monsters.h:512
    ClassDef {
        name: "cse_alife_monster_rat",
        parent: Some("cse_alife_monster_abstract"),
        clsid: Some(0x376326ab), // "AI_RAT  "
        script_class: None,
        category: ClassCategory::Monster,
    },
    // CSE_ALifeMonsterZombie @ xrServerEntities\xrServer_Objects_ALife_Monsters.h:560
    ClassDef {
        name: "cse_alife_monster_zombie",
        parent: Some("cse_alife_monster_abstract"),
        clsid: None,
        script_class: None,
        category: ClassCategory::Monster,
    },
    // CSE_ALifeHelicopter @ xrServerEntities\xrServer_Objects_ALife.h:628
    ClassDef {
        name: "cse_alife_helicopter",
        parent: Some("cse_alife_dynamic_object_visual"),
        clsid: Some(0xf576e70a), // "C_HLCPTR"
        script_class: Some("se_heli"),
        category: ClassCategory::Helicopter,
    },
    // CSE_ALifeInventoryBox @ xrServerEntities\xrServer_Objects_ALife.h:796
    ClassDef {
        name: "cse_alife_inventory_box",
        parent: Some("cse_alife_dynamic_object_visual"),
        clsid: Some(0xfe011dff), // "O_INVBOX"
        script_class: Some("se_invbox"),
        category: ClassCategory::DynamicObject,
    },
    // CSE_ALifeItem @ xrServerEntities\xrServer_Objects_ALife_Items.h:105
    ClassDef {
        name: "cse_alife_item",
        parent: Some("cse_alife_dynamic_object_visual"),
        clsid: Some(0xb79bec13), // "W_SCOPE "
        script_class: Some("se_item"),
        category: ClassCategory::Item,
    },
    // CSE_ALifeItemAmmo @ xrServerEntities\xrServer_Objects_ALife_Items.h:159
    ClassDef {
        name: "cse_alife_item_ammo",
        parent: Some("cse_alife_item"),
        clsid: Some(0xeadcfcdf), // "AMMO    "
        script_class: Some("se_ammo"),
        category: ClassCategory::Ammo,
    },
    // CSE_ALifeItemArtefact @ xrServerEntities\xrServer_Objects_ALife_Items.h:364
    ClassDef {
        name: "cse_alife_item_artefact",
        parent: Some("cse_alife_item"),
        clsid: Some(0xa14ff84b), // "AF_MBALL"
        script_class: Some("se_artefact"),
        category: ClassCategory::Item,
    },
    // CSE_ALifeItemBolt @ xrServerEntities\xrServer_Objects_ALife_Items.h:457
    ClassDef {
        name: "cse_alife_item_bolt",
        parent: Some("cse_alife_item"),
        clsid: Some(0xb841fe81), // "II_BOLT "
        script_class: Some("se_item_bolt"),
        category: ClassCategory::Item,
    },
    // CSE_ALifeItemCustomOutfit @ xrServerEntities\xrServer_Objects_ALife_Items.h:482
    ClassDef {
        name: "cse_alife_item_custom_outfit",
        parent: Some("cse_alife_item"),
        clsid: Some(0x93529c4b), // "EQU_SCIE"
        script_class: Some("se_outfit"),
        category: ClassCategory::Outfit,
    },
    // CSE_ALifeItemDetector @ xrServerEntities\xrServer_Objects_ALife_Items.h:344
    ClassDef {
        name: "cse_alife_item_detector",
        parent: Some("cse_alife_item"),
        clsid: Some(0x516ca9e4), // "D_SIMDET"
        script_class: Some("se_detector"),
        category: ClassCategory::Item,
    },
    // CSE_ALifeItemDocument @ xrServerEntities\xrServer_Objects_ALife_Items.h:404
    ClassDef {
        name: "cse_alife_item_document",
        parent: Some("cse_alife_item"),
        clsid: Some(0xb72dced6), // "II_DOC  "
        script_class: None,
        category: ClassCategory::Item,
    },
    // CSE_ALifeItemExplosive @ xrServerEntities\xrServer_Objects_ALife_Items.h:440
    ClassDef {
        name: "cse_alife_item_explosive",
        parent: Some("cse_alife_item"),
        clsid: Some(0xc50446ba), // "II_EXPLO"
        script_class: Some("se_explosive"),
        category: ClassCategory::Item,
    },
    // CSE_ALifeItemGrenade @ xrServerEntities\xrServer_Objects_ALife_Items.h:421
    ClassDef {
        name: "cse_alife_item_grenade",
        parent: Some("cse_alife_item"),
        clsid: Some(0x81a435e2), // "G_F1    "
        script_class: Some("se_grenade"),
        category: ClassCategory::Item,
    },
    // CSE_ALifeItemHelmet @ xrServerEntities\xrServer_Objects_ALife_Items.h:502
    ClassDef {
        name: "cse_alife_item_helmet",
        parent: Some("cse_alife_item"),
        clsid: None,
        script_class: Some("se_helmet"),
        category: ClassCategory::Outfit,
    },
    // CSE_ALifeItemPDA @ xrServerEntities\xrServer_Objects_ALife_Items.h:383
    ClassDef {
        name: "cse_alife_item_pda",
        parent: Some("cse_alife_item"),
        clsid: Some(0xfdcce4b9), // "D_PDA   "
        script_class: Some("se_pda"),
        category: ClassCategory::Item,
    },
    // CSE_ALifeItemTorch @ xrServerEntities\xrServer_Objects_ALife_Items.h:132
    ClassDef {
        name: "cse_alife_item_torch",
        parent: Some("cse_alife_item"),
        clsid: Some(0x2657e232), // "D_TORCH "
        script_class: Some("se_item_torch"),
        category: ClassCategory::Item,
    },
    // CSE_ALifeItemWeapon @ xrServerEntities\xrServer_Objects_ALife_Items.h:182
    ClassDef {
        name: "cse_alife_item_weapon",
        parent: Some("cse_alife_item"),
        clsid: Some(0x837d5a28), // "W_KNIFE "
        script_class: Some("se_weapon"),
        category: ClassCategory::Weapon,
    },
    // CSE_ALifeItemWeaponMagazined @ xrServerEntities\xrServer_Objects_ALife_Items.h:265
    ClassDef {
        name: "cse_alife_item_weapon_magazined",
        parent: Some("cse_alife_item_weapon"),
        clsid: Some(0xd7498f4c), // "W_WMAGAZ"
        script_class: Some("se_weapon_magazined"),
        category: ClassCategory::Weapon,
    },
    // CSE_ALifeItemWeaponMagazinedWGL @ xrServerEntities\xrServer_Objects_ALife_Items.h:285
    ClassDef {
        name: "cse_alife_item_weapon_magazined_w_gl",
        parent: Some("cse_alife_item_weapon_magazined"),
        clsid: Some(0xc14f7cd8), // "W_WMAGGL"
        script_class: Some("se_weapon_magazined_w_gl"),
        category: ClassCategory::Weapon,
    },
    // CSE_ALifeItemWeaponShotGun @ xrServerEntities\xrServer_Objects_ALife_Items.h:305
    ClassDef {
        name: "cse_alife_item_weapon_shotgun",
        parent: Some("cse_alife_item_weapon_magazined"),
        clsid: Some(0x3b14895e), // "W_SHOTGN"
        script_class: Some("se_weapon_shotgun"),
        category: ClassCategory::Weapon,
    },
    // CSE_ALifeItemWeaponAutoShotGun @ xrServerEntities\xrServer_Objects_ALife_Items.h:325
    ClassDef {
        name: "cse_alife_item_weapon_auto_shotgun",
        parent: Some("cse_alife_item_weapon_shotgun"),
        clsid: None,
        script_class: Some("se_weapon_automatic_shotgun"),
        category: ClassCategory::Weapon,
    },
    // CSE_ALifeMountedWeapon @ xrServerEntities\xrServer_Objects_ALife.h:742
    ClassDef {
        name: "cse_alife_mounted_weapon",
        parent: Some("cse_alife_dynamic_object_visual"),
        clsid: None,
        script_class: Some("se_mgun"),
        category: ClassCategory::Weapon,
    },
    // CSE_ALifeObjectBreakable @ xrServerEntities\xrServer_Objects_ALife.h:696
    ClassDef {
        name: "cse_alife_object_breakable",
        parent: Some("cse_alife_dynamic_object_visual"),
        clsid: Some(0xfa2a2932), // "O_BRKBL "
        script_class: None,
        category: ClassCategory::DynamicObject,
    },
    // CSE_ALifeObjectHangingLamp @ xrServerEntities\xrServer_Objects_ALife.h:541
    ClassDef {
        name: "cse_alife_object_hanging_lamp",
        parent: Some("cse_alife_dynamic_object_visual"),
        clsid: Some(0xa21b05d5), // "O_HLAMP "
        script_class: Some("se_lamp"),
        category: ClassCategory::DynamicObject,
    },
    // CSE_ALifeObjectPhysic @ xrServerEntities\xrServer_Objects_ALife.h:472
    ClassDef {
        name: "cse_alife_object_physic",
        parent: Some("cse_alife_dynamic_object_visual"),
        clsid: Some(0x179facab), // "O_PHYSIC"
        script_class: Some("se_physic"),
        category: ClassCategory::DynamicObject,
    },
    // CSE_ALifeObjectProjector @ xrServerEntities\xrServer_Objects_ALife.h:610
    ClassDef {
        name: "cse_alife_object_projector",
        parent: Some("cse_alife_dynamic_object_visual"),
        clsid: Some(0xcff0a3eb), // "O_SEARCH"
        script_class: None,
        category: ClassCategory::DynamicObject,
    },
    // CSE_ALifePHSkeletonObject @ xrServerEntities\xrServer_Objects_ALife.h:360
    ClassDef {
        name: "cse_alife_ph_skeleton_object",
        parent: Some("cse_alife_dynamic_object_visual"),
        clsid: Some(0x9ea157ee), // "P_SKELET"
        script_class: None,
        category: ClassCategory::DynamicObject,
    },
    // CSE_ALifeStationaryMgun @ xrServerEntities\xrServer_Objects_ALife.h:759
    ClassDef {
        name: "cse_alife_stationary_mgun",
        parent: Some("cse_alife_dynamic_object_visual"),
        clsid: Some(0x7bbabcc7), // "W_STMGUN"
        script_class: None,
        category: ClassCategory::Weapon,
    },
    // CSE_ALifeTrader @ xrServerEntities\xrServer_Objects_ALife_Monsters.h:116
    ClassDef {
        name: "cse_alife_trader",
        parent: Some("cse_alife_dynamic_object_visual"),
        clsid: Some(0x611ac11e), // "AI_TRADE"
        script_class: Some("se_trader"),
        category: ClassCategory::Trader,
    },
    // CSE_ALifeObjectClimable @ xrServerEntities\xrServer_Objects_ALife.h:716
    ClassDef {
        name: "cse_alife_object_climable",
        parent: Some("cse_alife_dynamic_object"),
        clsid: Some(0xa4fea7cf), // "O_CLMBL "
        script_class: None,
        category: ClassCategory::DynamicObject,
    },
    // CSE_ALifeOnlineOfflineGroup @ xrServerEntities\xrServer_Objects_ALife_Monsters.h:716
    ClassDef {
        name: "cse_alife_online_offline_group",
        parent: Some("cse_alife_dynamic_object"),
        clsid: Some(0x038d5160), // "ON_OFF_G"
        script_class: Some("se_squad"),
        category: ClassCategory::Squad,
    },
    // CSE_ALifeSpaceRestrictor @ xrServerEntities\xrServer_Objects_ALife.h:383
    ClassDef {
        name: "cse_alife_space_restrictor",
        parent: Some("cse_alife_dynamic_object"),
        clsid: Some(0x5aa18bfa), // "SCRIPTZN"
        script_class: Some("se_restrictor"),
        category: ClassCategory::Restrictor,
    },
    // CSE_ALifeCustomZone @ xrServerEntities\xrServer_Objects_ALife_Monsters.h:152
    ClassDef {
        name: "cse_custom_zone",
        parent: Some("cse_alife_space_restrictor"),
        clsid: Some(0xdca60578), // "Z_ZONE  "
        script_class: None,
        category: ClassCategory::Zone,
    },
    // CSE_ALifeAnomalousZone @ xrServerEntities\xrServer_Objects_ALife_Monsters.h:176
    ClassDef {
        name: "cse_anomalous_zone",
        parent: Some("cse_custom_zone"),
        clsid: Some(0xe93e8a88), // "Z_MBALD "
        script_class: Some("se_zone_anom"),
        category: ClassCategory::Anomaly,
    },
    // CSE_ALifeZoneVisual @ xrServerEntities\xrServer_Objects_ALife_Monsters.h:235
    ClassDef {
        name: "cse_zone_visual",
        parent: Some("cse_anomalous_zone"),
        clsid: Some(0x0a62f4f3), // "Z_BFUZZ "
        script_class: Some("se_zone_visual"),
        category: ClassCategory::Anomaly,
    },
    // CSE_ALifeTorridZone @ xrServerEntities\xrServer_Objects_ALife_Monsters.h:216
    ClassDef {
        name: "cse_torrid_zone",
        parent: Some("cse_custom_zone"),
        clsid: Some(0x79517126), // "Z_TORRID"
        script_class: Some("se_zone_torrid"),
        category: ClassCategory::Anomaly,
    },
    // CSE_ALifeLevelChanger @ xrServerEntities\xrServer_Objects_ALife.h:406
    ClassDef {
        name: "cse_alife_level_changer",
        parent: Some("cse_alife_space_restrictor"),
        clsid: Some(0xd6135bb6), // "LVL_CHNG"
        script_class: Some("se_level_changer"),
        category: ClassCategory::Restrictor,
    },
    // CSE_ALifeSmartZone @ xrServerEntities\xrServer_Objects_ALife.h:431
    ClassDef {
        name: "cse_alife_smart_zone",
        parent: Some("cse_alife_space_restrictor"),
        clsid: Some(0x95128b41), // "SMRTZONE"
        script_class: Some("se_smart_terrain"),
        category: ClassCategory::Zone,
    },
    // CSE_ALifeTeamBaseZone @ xrServerEntities\xrServer_Objects_ALife.h:777
    ClassDef {
        name: "cse_alife_team_base_zone",
        parent: Some("cse_alife_space_restrictor"),
        clsid: Some(0x68279a9c), // "Z_TEAMBS"
        script_class: None,
        category: ClassCategory::Zone,
    },
    // CSE_SmartCover @ xrServerEntities\xrServer_Objects_Alife_Smartcovers.h:18
    ClassDef {
        name: "cse_smart_cover",
        parent: Some("cse_alife_dynamic_object"),
        clsid: Some(0x269f6d11), // "SMRTCOVR"
        script_class: Some("se_smart_cover"),
        category: ClassCategory::SmartCover,
    },
    // CSE_Spectator @ xrServerEntities\xrServer_Objects.h:187
    ClassDef {
        name: "cse_spectator",
        parent: Some("cse_abstract"),
        clsid: Some(0xe8c4396a), // "SPECT   "
        script_class: None,
        category: ClassCategory::Abstract,
    },
    // CSE_Temporary @ xrServerEntities\xrServer_Objects.h:205
    ClassDef {
        name: "cse_temporary",
        parent: Some("cse_abstract"),
        clsid: Some(0x7b5ebdf7), // "G_RPG7  "
        script_class: None,
        category: ClassCategory::Other,
    },
    // CSE_ALifeGroupAbstract @ xrServerEntities\xrServer_Objects_ALife.h:200
    ClassDef {
        name: "cse_alife_group_abstract",
        parent: None,
        clsid: None,
        script_class: None,
        category: ClassCategory::Squad,
    },
    // CSE_ALifeGroupTemplate @ xrServerEntities\xrServer_Objects_ALife.h:233
    ClassDef {
        name: "cse_alife_group_template",
        parent: Some("cse_alife_group_abstract"),
        clsid: Some(0x56b6de43), // "AI_FLE_G"
        script_class: None,
        category: ClassCategory::Squad,
    },
    // CSE_ALifeInventoryItem @ xrServerEntities\xrServer_Objects_ALife_Items.h:24
    ClassDef {
        name: "cse_alife_inventory_item",
        parent: None,
        clsid: None,
        script_class: None,
        category: ClassCategory::Item,
    },
    // CSE_ALifeSchedulable @ xrServerEntities\xrServer_Objects_ALife.h:50
    ClassDef {
        name: "cse_alife_schedulable",
        parent: None,
        clsid: None,
        script_class: None,
        category: ClassCategory::Other,
    },
    // CSE_ALifeTraderAbstract @ xrServerEntities\xrServer_Objects_ALife_Monsters.h:26
    ClassDef {
        name: "cse_alife_trader_abstract",
        parent: None,
        clsid: None,
        script_class: None,
        category: ClassCategory::Trader,
    },
    // CSE_Motion @ xrServerEntities\xrServer_Objects_Abstract.h:77
    ClassDef {
        name: "cse_motion",
        parent: None,
        clsid: None,
        script_class: None,
        category: ClassCategory::Other,
    },
    // CSE_PHSkeleton @ xrServerEntities\xrServer_Objects.h:223
    ClassDef {
        name: "cse_ph_skeleton",
        parent: None,
        clsid: None,
        script_class: None,
        category: ClassCategory::Other,
    },
    // CSE_Shape @ xrServerEntities\xrServer_Objects.h:170
    ClassDef {
        name: "cse_shape",
        parent: None,
        clsid: None,
        script_class: None,
        category: ClassCategory::Other,
    },
    // CSE_Visual @ xrServerEntities\xrServer_Objects_Abstract.h:41
    ClassDef {
        name: "cse_visual",
        parent: None,
        clsid: None,
        script_class: None,
        category: ClassCategory::Other,
    },
    // CSE_SmartVisual @ xrServerEntities\xrServer_Objects_Alife_Smartcovers.cpp:214
    ClassDef {
        name: "cse_smart_visual",
        parent: Some("cse_visual"),
        clsid: None,
        script_class: None,
        category: ClassCategory::Other,
    },
];

/// Secondary C++ bases of `CSE_*` classes with multiple inheritance (every base except
/// the primary one in [`ClassDef::parent`]). [`crate::ClassRegistry::is_a`] and
/// [`crate::ClassRegistry::descendants`] follow these too. The mixins (`cse_shape`,
/// `cse_visual`, `cse_motion`, `cse_ph_skeleton`, `cse_alife_schedulable`,
/// `cse_alife_inventory_item`, `cse_alife_trader_abstract`, `cse_alife_group_abstract`)
/// have no `CSE_Abstract` ancestry of their own and are tree roots.
pub(crate) const EXTRA_BASES: &[(&str, &[&str])] = &[
    ("cse_abstract_visual", &["cse_visual"]),
    ("cse_alife_car", &["cse_ph_skeleton"]),
    (
        "cse_alife_creature_actor",
        &["cse_alife_trader_abstract", "cse_ph_skeleton"],
    ),
    ("cse_alife_dynamic_object_visual", &["cse_visual"]),
    ("cse_alife_helicopter", &["cse_motion", "cse_ph_skeleton"]),
    ("cse_alife_human_abstract", &["cse_alife_trader_abstract"]),
    ("cse_alife_human_stalker", &["cse_ph_skeleton"]),
    ("cse_alife_item", &["cse_alife_inventory_item"]),
    ("cse_alife_monster_abstract", &["cse_alife_schedulable"]),
    ("cse_alife_monster_base", &["cse_ph_skeleton"]),
    ("cse_alife_monster_rat", &["cse_alife_inventory_item"]),
    ("cse_alife_object_climable", &["cse_shape"]),
    ("cse_alife_object_hanging_lamp", &["cse_ph_skeleton"]),
    ("cse_alife_object_physic", &["cse_ph_skeleton"]),
    ("cse_alife_online_offline_group", &["cse_alife_schedulable"]),
    ("cse_alife_ph_skeleton_object", &["cse_ph_skeleton"]),
    ("cse_alife_smart_zone", &["cse_alife_schedulable"]),
    ("cse_alife_space_restrictor", &["cse_shape"]),
    ("cse_torrid_zone", &["cse_motion"]),
    ("cse_alife_trader", &["cse_alife_trader_abstract"]),
    ("cse_zone_visual", &["cse_visual"]),
    ("cse_smart_cover", &["cse_shape"]),
];

/// Every 8-char X-Ray CLSID text registered for the class in
/// `object_factory_register.cpp` (`CLSID_*` in `clsid_game.h`), primary first.
pub(crate) const CLSIDS: &[(&str, &[&str])] = &[
    ("cse_actor_mp", &["O_ACTOR "]),
    (
        "cse_anomalous_zone",
        &[
            "Z_MBALD ", "Z_MINCER", "Z_ACIDF ", "Z_GALANT", "Z_RADIO ", "Z_DEAD  ", "Z_NOGRAV",
            "Z_CFIRE ", "ZS_MBALD", "ZS_GALAN", "ZS_MINCE", "ZS_RADIO", "ZS_NGRAV",
        ],
    ),
    ("cse_alife_car", &["C_NIVA  "]),
    ("cse_alife_creature_actor", &["O_ACTOR "]),
    ("cse_alife_creature_crow", &["AI_CROW "]),
    ("cse_alife_creature_phantom", &["AI_PHANT"]),
    ("cse_custom_zone", &["Z_ZONE  "]),
    ("cse_alife_dynamic_object_visual", &["SCRPTOBJ", "O_HLDR_E"]),
    ("cse_alife_graph_point", &["AI_GRAPH"]),
    ("cse_alife_group_template", &["AI_FLE_G"]),
    ("cse_alife_helicopter", &["C_HLCPTR"]),
    ("cse_alife_human_stalker", &["AI_STL  "]),
    ("cse_alife_inventory_box", &["O_INVBOX"]),
    (
        "cse_alife_item",
        &[
            "W_SCOPE ", "W_SILENC", "W_GLAUNC", "II_MEDKI", "II_BANDG", "II_ANTIR", "II_FOOD ",
            "II_BOTTL", "II_ATTCH", "EQ_HLMET", "EQ_BAKPK", "MP_PLBAG", "D_FLARE ", "WP_SCOPE",
        ],
    ),
    (
        "cse_alife_item_ammo",
        &["AMMO    ", "A_VOG25 ", "A_OG7B  ", "A_M209  "],
    ),
    (
        "cse_alife_item_artefact",
        &[
            "AF_MBALL", "AF_BDROP", "AF_NEEDL", "AF_BAST ", "AF_BGRAV", "AF_DUMMY", "AF_ZUDA ",
            "AF_THORN", "AF_FBALL", "AF_EBALL", "AF_RHAIR", "AF_GALAN", "AF_GRAVI", "ARTEFACT",
            "AF_CTA  ", "SCRPTART",
        ],
    ),
    ("cse_alife_item_bolt", &["II_BOLT "]),
    (
        "cse_alife_item_custom_outfit",
        &["EQU_SCIE", "EQU_STLK", "EQU_MLTR", "EQU_EXO ", "E_STLK  "],
    ),
    (
        "cse_alife_item_detector",
        &["D_SIMDET", "D_ADVANC", "D_ELITE ", "D_SCIENT"],
    ),
    ("cse_alife_item_document", &["II_DOC  "]),
    ("cse_alife_item_explosive", &["II_EXPLO"]),
    ("cse_alife_item_grenade", &["G_F1    ", "G_RGD5  "]),
    ("cse_alife_item_pda", &["D_PDA   "]),
    ("cse_alife_item_torch", &["D_TORCH ", "TORCH_S "]),
    ("cse_alife_item_weapon", &["W_KNIFE ", "WP_KNIFE"]),
    (
        "cse_alife_item_weapon_magazined",
        &[
            "W_WMAGAZ", "W_LR300 ", "W_HPSA  ", "W_PM    ", "W_FORT  ", "W_BINOC ", "W_SVD   ",
            "W_SVU   ", "W_RPG7  ", "W_VAL   ", "W_VINT  ", "W_WALTHR", "W_USP45 ", "W_SSRS  ",
            "WP_LR300", "WP_BINOC", "WP_SVD  ", "WP_HPSA ", "WP_PM   ", "WP_SSRS ", "WP_RPG7 ",
            "WP_SVU  ", "WP_USP45", "WP_VAL  ", "WP_VINT ", "WP_WALTH",
        ],
    ),
    (
        "cse_alife_item_weapon_magazined_w_gl",
        &[
            "W_WMAGGL", "W_FN2000", "W_AK74  ", "W_GROZA ", "WP_AK74 ", "WP_GROZA",
        ],
    ),
    (
        "cse_alife_item_weapon_shotgun",
        &[
            "W_SHOTGN", "W_BM16  ", "W_RG6   ", "WP_BM16 ", "WP_RG6  ", "WP_SHOTG",
        ],
    ),
    ("cse_alife_level_changer", &["LVL_CHNG", "LVLCHNGR"]),
    (
        "cse_alife_monster_base",
        &[
            "AI_FLESH", "AI_HIMER", "AI_DOG_R", "AI_BLOOD", "AI_BOAR ", "AI_DOG_B", "AI_DOG_P",
            "AI_BURER", "AI_GIANT", "AI_CONTR", "AI_POLTR", "AI_ZOM  ", "AI_FRACT", "AI_SNORK",
            "AI_CAT  ", "AI_TUSH ",
        ],
    ),
    ("cse_alife_monster_rat", &["AI_RAT  "]),
    ("cse_alife_object_breakable", &["O_BRKBL "]),
    ("cse_alife_object_climable", &["O_CLMBL "]),
    ("cse_alife_object_hanging_lamp", &["O_HLAMP ", "SO_HLAMP"]),
    ("cse_alife_object_physic", &["O_PHYSIC", "P_DSTRBL"]),
    ("cse_alife_object_projector", &["O_SEARCH"]),
    ("cse_alife_online_offline_group", &["ON_OFF_G"]),
    ("cse_alife_ph_skeleton_object", &["P_SKELET"]),
    ("cse_alife_psydog_phantom", &["AI_DOG_F"]),
    ("cse_alife_smart_zone", &["SMRTZONE"]),
    (
        "cse_alife_space_restrictor",
        &["SCRIPTZN", "SPACE_RS", "SPC_RS_S"],
    ),
    ("cse_alife_stationary_mgun", &["W_STMGUN"]),
    ("cse_alife_team_base_zone", &["Z_TEAMBS"]),
    ("cse_torrid_zone", &["Z_TORRID"]),
    ("cse_alife_trader", &["AI_TRADE"]),
    (
        "cse_zone_visual",
        &["Z_BFUZZ ", "Z_RUSTYH", "Z_AMEBA ", "ZS_BFUZZ", "ZS_AMEBA"],
    ),
    ("cse_smart_cover", &["SMRTCOVR"]),
    ("cse_spectator", &["SPECT   "]),
    ("cse_temporary", &["G_RPG7  ", "G_FAKE  "]),
];

/// Alternative 8-character `class = <text>` values used by the GlobalWar
/// configs (`D:\Games\GlobalWarRust\gamedata\configs\**\*.ltx`), mapped to
/// the server class the engine creates for them. These texts are not in
/// `clsid_game.h` / `object_factory_register.cpp`; they come from GlobalWar's
/// `gamedata/scripts/class_registrator.script` (the `cs_register` calls:
/// text -> client class -> script class -> `CSE_*` server class) and
/// `xray-16/src/xrServerEntities/object_factory_spawner.h` (SpawnCategory).
///
/// `by_clsid_text`, `by_clsid` and `clsid_texts` treat them exactly like the
/// primary factory texts, e.g. `by_clsid_text("AI_STL_S")` is
/// `cse_alife_human_stalker` and `clsid_from_text("AI_STL_S")` resolves
/// through `by_clsid`. The texts not mapped here (editor / script stubs like
/// `AI_SPGRP`, `EVENT`, `W_MOUNTD`) stay unknown on purpose.
pub(crate) const CLSID_ALIASES: &[(&str, &str)] = &[
    // Actor, stalkers, traders, squads, vehicles, smart cover / terrain.
    ("S_ACTOR", "cse_alife_creature_actor"),
    ("AI_STL_S", "cse_alife_human_stalker"),
    ("AI_TRD_S", "cse_alife_trader"),
    ("C_HLCP_S", "cse_alife_helicopter"),
    ("SCRPTCAR", "cse_alife_car"),
    ("SMRTTRRN", "cse_alife_smart_zone"),
    ("SMRT_C_S", "cse_smart_cover"),
    ("ON_OFF_S", "cse_alife_online_offline_group"),
    // Physics / decor (class_registrator: se_physic / se_layout_decor).
    ("GWLYDCR", "cse_alife_object_physic"),
    ("O_PHYS_S", "cse_alife_object_physic"),
    ("O_DSTR_S", "cse_alife_object_physic"),
    // Items, devices, outfits, ammo, weapons.
    ("E_HLMET", "cse_alife_item_helmet"),
    ("S_BOLT", "cse_alife_item_bolt"),
    ("DET_SIMP", "cse_alife_item_detector"),
    ("DET_ADVA", "cse_alife_item_detector"),
    ("DET_ELIT", "cse_alife_item_detector"),
    ("DET_SCIE", "cse_alife_item_detector"),
    ("S_FOOD", "cse_alife_item"),
    ("S_MEDKI", "cse_alife_item"),
    ("II_BTTCH", "cse_alife_item"),
    ("NW_ATTCH", "cse_alife_item"),
    ("WP_SILEN", "cse_alife_item"),
    ("WP_GLAUN", "cse_alife_item"),
    ("S_INVBOX", "cse_alife_inventory_box"),
    ("S_EXPLO", "cse_alife_item_explosive"),
    ("S_PDA", "cse_alife_item_pda"),
    ("AMMO_S", "cse_alife_item_ammo"),
    ("S_VOG25", "cse_alife_item_ammo"),
    ("S_OG7B", "cse_alife_item_ammo"),
    ("S_M209", "cse_alife_item_ammo"),
    ("G_F1_S", "cse_alife_item_grenade"),
    ("G_RGD5_S", "cse_alife_item_grenade"),
    ("WP_ASHTG", "cse_alife_item_weapon_auto_shotgun"),
    // Monsters (class_registrator registers every SM_* as `se_monster`,
    // which is the script class of `cse_alife_monster_base`).
    ("SM_BLOOD", "cse_alife_monster_base"),
    ("SM_BOARW", "cse_alife_monster_base"),
    ("SM_DOG_S", "cse_alife_monster_base"),
    ("SM_FLESH", "cse_alife_monster_base"),
    ("SM_P_DOG", "cse_alife_monster_base"),
    ("SM_BURER", "cse_alife_monster_base"),
    ("SM_CAT_S", "cse_alife_monster_base"),
    ("SM_CHIMS", "cse_alife_monster_base"),
    ("SM_CONTR", "cse_alife_monster_base"),
    ("SM_IZLOM", "cse_alife_monster_base"),
    ("SM_POLTR", "cse_alife_monster_base"),
    ("SM_GIANT", "cse_alife_monster_base"),
    ("SM_ZOMBI", "cse_alife_monster_base"),
    ("SM_SNORK", "cse_alife_monster_base"),
    ("SM_TUSHK", "cse_alife_monster_base"),
    ("SM_RAT", "cse_alife_monster_base"),
    ("SM_DOG_P", "cse_alife_monster_base"),
    ("SM_DOG_F", "cse_alife_monster_base"),
    // Torrid zone (CTorridZone in class_registrator).
    ("ZS_TORRD", "cse_torrid_zone"),
];

/// Lua script classes derived from the `cse_*` class in GlobalWar scripts
/// (`class "se_*"(cse_*)`), primary script class first.
pub(crate) const SCRIPT_CLASSES: &[(&str, &[&str])] = &[
    ("cse_alife_car", &["se_car"]),
    ("cse_alife_creature_actor", &["se_actor"]),
    ("cse_alife_helicopter", &["se_heli"]),
    ("cse_alife_human_stalker", &["se_stalker"]),
    ("cse_alife_inventory_box", &["se_invbox"]),
    (
        "cse_alife_item",
        &["se_item", "se_eatable", "CSE_NewAttachableItem"],
    ),
    ("cse_alife_item_ammo", &["se_ammo"]),
    ("cse_alife_item_artefact", &["se_artefact"]),
    ("cse_alife_item_bolt", &["se_item_bolt"]),
    ("cse_alife_item_custom_outfit", &["se_outfit"]),
    ("cse_alife_item_detector", &["se_detector"]),
    ("cse_alife_item_explosive", &["se_explosive"]),
    ("cse_alife_item_grenade", &["se_grenade"]),
    ("cse_alife_item_helmet", &["se_helmet"]),
    ("cse_alife_item_pda", &["se_pda"]),
    ("cse_alife_item_torch", &["se_item_torch"]),
    ("cse_alife_item_weapon", &["se_weapon"]),
    (
        "cse_alife_item_weapon_auto_shotgun",
        &["se_weapon_automatic_shotgun"],
    ),
    ("cse_alife_item_weapon_magazined", &["se_weapon_magazined"]),
    (
        "cse_alife_item_weapon_magazined_w_gl",
        &["se_weapon_magazined_w_gl"],
    ),
    ("cse_alife_item_weapon_shotgun", &["se_weapon_shotgun"]),
    ("cse_alife_level_changer", &["se_level_changer"]),
    ("cse_alife_monster_base", &["se_monster"]),
    ("cse_alife_mounted_weapon", &["se_mgun"]),
    ("cse_alife_object_hanging_lamp", &["se_lamp"]),
    ("cse_alife_object_physic", &["se_physic", "se_layout_decor"]),
    (
        "cse_alife_online_offline_group",
        &["se_squad", "sim_squad_scripted"],
    ),
    ("cse_alife_smart_zone", &["se_smart_terrain"]),
    ("cse_alife_space_restrictor", &["se_restrictor"]),
    ("cse_alife_trader", &["se_trader"]),
    ("cse_anomalous_zone", &["se_zone_anom"]),
    ("cse_smart_cover", &["se_smart_cover"]),
    ("cse_torrid_zone", &["se_zone_torrid"]),
    ("cse_zone_visual", &["se_zone_visual"]),
];

/// Lookup alias for the mixed-case `CSE_AbstractVisual` export of xray-16
/// (`xrServer_Objects_script2.cpp`); the registry stores it as `cse_abstract_visual`.
pub(crate) const ALIASES: &[(&str, &str)] = &[("cse_abstractvisual", "cse_abstract_visual")];
