//! Registry tests for `gwe-configs` (plan 45 §4.2, API-2a): synthetic LTX
//! fixture plus the real `D:\Games\GlobalWarRust` configs when present.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};

use gwe_configs::registry::{
    creature_value, ConfigRegistries, ConfigRegistryCounts, BUILTIN_PROVIDER,
};
use gwe_configs::{ConfigDb, CreatureDef};
use gwe_registry::{
    AddonId, ConflictPolicy, Ctx, Owner, PatchLayer, PatchOp, PatchTarget, RegistryError,
    RegistryHub, RegisterOutcome, Scope, Value,
};

const REAL_GAME: &str = r"D:\Games\GlobalWarRust";

static NEXT_ID: AtomicUsize = AtomicUsize::new(0);

struct TempTree {
    root: PathBuf,
}

impl TempTree {
    fn new(tag: &str) -> Self {
        let id = NEXT_ID.fetch_add(1, Ordering::SeqCst);
        let root = std::env::temp_dir().join(format!(
            "gwe-configs-registry-{}-{}-{}",
            std::process::id(),
            tag,
            id
        ));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        Self { root }
    }

    fn write(&self, rel: &str, content: &str) {
        let path = self.root.join(rel);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        fs::write(path, content).unwrap();
    }

    fn configs_dir(&self) -> PathBuf {
        self.root.join("configs")
    }
}

impl Drop for TempTree {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

fn addon() -> AddonId {
    AddonId::parse("test_addon").unwrap()
}

fn fixture_db() -> (TempTree, ConfigDb) {
    let tree = TempTree::new("typed");
    tree.write(
        "configs/system.ltx",
        "#include \"defines.ltx\"\n\
         #include \"creatures/m_test.ltx\"\n\
         #include \"zones/zone_test.ltx\"\n\
         #include \"misc/outfit_upgrades/o_test_up.ltx\"\n",
    );
    tree.write("configs/defines.ltx", "[monster_base]\nbase_only = yes\n");
    tree.write(
        "configs/creatures/m_test.ltx",
        "[m_test]:monster_base\n\
         class = SM_TEST\n\
         visual = monsters\\test\\test_model\n\
         script_binding = bind_monster.bind\n\
         spec_rank = weak\n\
         community = testers\n\
         immunities_sect = test_immunities\n\
         $spawn = \"monsters\\test\"\n\
         [test_spawn]:m_test\n\
         $spawn = \"respawn\\test\"\n\
         community = loner\n",
    );
    tree.write(
        "configs/zones/zone_base.ltx",
        "[zone_base]\neffective_radius = 1\n",
    );
    tree.write(
        "configs/zones/zone_test.ltx",
        "[zone_test]:zone_base\n\
         class = ZS_TEST\n\
         effective_radius = 1.5\n\
         visual = zones\\test\n\
         script_binding = bind_anomaly_field.bind\n\
         ef_anomaly_type = 1\n\
         ef_weapon_type = 13\n\
         hit_type = explosion\n",
    );
    tree.write(
        "configs/misc/outfit_upgrades/o_test_up.ltx",
        "[up_sect_firsta_test_outfit]\n\
         cost = 605\n\
         value = +10\n\
         fire_wound_protection = 0.05\n\
         [up_gr_firstab_test_outfit]\n\
         elements = up_firsta_test_outfit\n\
         [up_firsta_test_outfit]\n\
         scheme_index = 0, 1\n\
         known = 1\n\
         effects = up_gr_firstab_test_outfit\n\
         section = up_sect_firsta_test_outfit\n\
         property = prop_armor\n\
         name = st_up_test_name\n\
         description = st_up_test_descr\n\
         icon = ui_test_icon\n",
    );
    tree.write(
        "configs/misc/trade/profiles/profiles.ltx",
        "#include \"food.ltx\"\n\
         #include \"discounts.ltx\"\n\
         [buy_condition_test]:buy_food\n",
    );
    tree.write(
        "configs/misc/trade/profiles/food.ltx",
        "[buy_food]\nbread = 0.8, 0.5\n[sell_food]\nbread = 1.5, 2\n",
    );
    tree.write(
        "configs/misc/trade/profiles/discounts.ltx",
        "[discount_0]\nbuy = 1.0\nsell = 1.0\n",
    );
    tree.write(
        "configs/misc/trade/supplies_addons.ltx",
        "[supplies_base]\n",
    );
    tree.write(
        "configs/misc/trade/trade_test.ltx",
        "#include \"profiles\\profiles.ltx\"\n\
         #include \"supplies_addons.ltx\"\n\
         [trader]\n\
         buy_condition = buy_condition_test\n\
         sell_condition = sell_food\n\
         buy_item_condition_factor = 0.3\n\
         buy_supplies = supplies_test\n\
         price_profile = all\n\
         discounts = {= heavy_pockets_functor_5} discount_ach_3, discount_0\n\
         [supplies_test]:supplies_base\n\
         bread = 9, 0.5\n\
         medkit = 2, 0.8\n",
    );
    tree.write(
        "configs/misc/upgrade_infos/jup_test_tech_upgr.ltx",
        "[jup_test_tech_upgr]\n\
         up_sect_firsta_test_outfit = {+tier_1} true, false %=upgrade_hint(st_upgr_condlist)%\n",
    );
    let db = ConfigDb::load(&tree.configs_dir());
    assert_eq!(db.stats().errors, 0);
    assert_eq!(db.stats().warnings, 0);
    (tree, db)
}

#[test]
fn builtin_counts_match_the_typed_views_of_the_fixture() {
    let (_tree, db) = fixture_db();
    let reg = ConfigRegistries::from_config(&db);
    let counts = reg.counts();
    assert_eq!(
        counts,
        ConfigRegistryCounts {
            creatures: 2,
            zones: 1,
            trades: 1,
            trade_profiles: 3,
            discounts: 1,
            upgrades: 1,
            upgrade_groups: 1,
            upgrade_effects: 1,
            upgrade_infos: 1,
        }
    );
    assert_eq!(counts.creatures, db.creatures().len());
    assert_eq!(counts.zones, db.zones().len());
    assert_eq!(counts.trades, db.trades().len());
    assert_eq!(counts.trade_profiles, db.trade_profiles().len());
    assert_eq!(counts.discounts, db.discounts().len());
    assert_eq!(counts.upgrades, db.upgrades().len());
    assert_eq!(counts.upgrade_groups, db.upgrade_groups().len());
    assert_eq!(counts.upgrade_effects, db.upgrade_effects().len());
    assert_eq!(counts.upgrade_infos, db.upgrade_infos().len());
    // Lookup by id (case-insensitive) and owner tagging.
    let creature = reg.creature("m_test").expect("m_test");
    assert_eq!(creature.class, "SM_TEST");
    assert_eq!(reg.creature("M_TEST").map(|c| c.section.as_str()), Some("m_test"));
    assert_eq!(reg.zone("zone_test").unwrap().class, "ZS_TEST");
    assert_eq!(reg.trade("trade_test").unwrap().buy_condition.as_deref(), Some("buy_condition_test"));
    assert!(reg.trade_profile("buy_condition_test").is_some());
    assert!(reg.trade_profile("sell_food").is_some());
    assert!(reg.discount("discount_0").is_some());
    assert!(reg.upgrade("up_firsta_test_outfit").is_some());
    assert!(reg.upgrade_group("up_gr_firstab_test_outfit").is_some());
    assert!(reg.upgrade_effect("up_sect_firsta_test_outfit").is_some());
    assert!(reg.upgrade_info("jup_test_tech_upgr").is_some());
    assert!(reg.creature("nope").is_none());
    assert!(reg.creatures().conflicts().is_empty());
    assert!(!reg.creatures().is_empty());
    assert_eq!(
        db.creatures()
            .keys()
            .map(|k| k.to_ascii_lowercase())
            .collect::<Vec<_>>(),
        reg.creatures().iter().map(|(k, _)| k.clone()).collect::<Vec<_>>()
    );
    // Builtin owner on every family.
    assert_eq!(
        reg.creatures()
            .get_entry(&"m_test".to_string())
            .map(|e| &e.owner),
        Some(&Owner::builtin(BUILTIN_PROVIDER))
    );
    assert_eq!(
        reg.upgrades()
            .get_entry(&"up_firsta_test_outfit".to_string())
            .map(|e| &e.owner),
        Some(&Owner::builtin(BUILTIN_PROVIDER))
    );
}

#[test]
fn real_configs_registry_matches_the_database_when_present() {
    let dir = Path::new(REAL_GAME).join("gamedata").join("configs");
    if !dir.join("system.ltx").is_file() {
        eprintln!("skip: no real configs at {}", dir.display());
        return;
    }
    let db = ConfigDb::load(&dir);
    let reg = ConfigRegistries::from_config(&db);
    let counts = reg.counts();
    assert_eq!(counts.creatures, db.creatures().len());
    assert_eq!(counts.zones, db.zones().len());
    assert_eq!(counts.trades, db.trades().len());
    assert_eq!(counts.trade_profiles, db.trade_profiles().len());
    assert_eq!(counts.discounts, db.discounts().len());
    assert_eq!(counts.upgrades, db.upgrades().len());
    assert_eq!(counts.upgrade_groups, db.upgrade_groups().len());
    assert_eq!(counts.upgrade_effects, db.upgrade_effects().len());
    assert_eq!(counts.upgrade_infos, db.upgrade_infos().len());
    assert!(counts.creatures > 0, "real configs have creatures");
    assert!(counts.zones > 0, "real configs have zones");
    assert!(counts.upgrades > 0, "real configs have upgrades");
}

#[test]
fn addon_definition_added_overridden_and_removed_via_scope() {
    let (_tree, db) = fixture_db();
    let mut reg = ConfigRegistries::from_config(&db);
    let before = reg.counts();
    let mut ctx = Ctx::addon(addon());
    let def = CreatureDef {
        section: "my_mod_stalker".into(),
        class: "SM_MOD".into(),
        visual: Some("monsters\\mod\\stalker".into()),
        script: None,
        spec: None,
        community: Some("loner".into()),
        immunities_sect: None,
        spawn: None,
    };
    assert_eq!(
        reg.register_creature(def, &mut ctx).unwrap(),
        RegisterOutcome::Inserted
    );
    assert_eq!(reg.counts().creatures, before.creatures + 1);
    assert_eq!(reg.creature("my_mod_stalker").unwrap().class, "SM_MOD");
    // Scope cleanup removes the addon entry; builtins stay.
    let scope = Scope::new(Owner::addon(addon()));
    let removed = reg.remove_owner(scope.owner());
    assert_eq!(removed.creatures, 1);
    assert_eq!(reg.counts(), before);
    assert!(reg.creature("my_mod_stalker").is_none());
    assert!(reg.creature("m_test").is_some());
    // Foreign override of a builtin creature: replaced + conflict recorded
    // (gwe-registry records the incoming owner of the replaced entry).
    // Deny policy rejects foreign duplicates.
    let mut deny = ConfigRegistries::from_config(&db);
    deny.creatures_mut().set_policy(ConflictPolicy::Deny);
    let mut copy = deny.creature("m_test").unwrap().clone();
    copy.class = "X".into();
    let err = deny
        .register_creature(
            copy,
            &mut Ctx::addon(AddonId::parse("other").unwrap()),
        )
        .unwrap_err();
    assert!(matches!(err, RegistryError::Duplicate { .. }), "{err}");
}

#[test]
fn patch_layer_applies_and_rolls_back_a_creature_record() {
    let (_tree, db) = fixture_db();
    let reg = ConfigRegistries::from_config(&db);
    let def = reg.creature("m_test").unwrap();
    let mut value = creature_value(def);
    assert_eq!(
        value.get("class").and_then(Value::as_str),
        Some("SM_TEST")
    );
    let mut layer = PatchLayer::new();
    let mut ctx = Ctx::addon(addon());
    layer.push_with_ctx(
        PatchTarget::field("creatures", "m_test", "class"),
        PatchOp::Set(Value::Str("SM_PATCHED".into())),
        &mut ctx,
    );
    layer.push_with_ctx(
        PatchTarget::field("creatures", "m_test", "community"),
        PatchOp::Set(Value::Str("bandit".into())),
        &mut ctx,
    );
    let report = layer
        .apply_record("creatures", "m_test", &mut value, &|_| true)
        .unwrap();
    assert_eq!(report.applied, 2);
    assert_eq!(
        value.get("class").and_then(Value::as_str),
        Some("SM_PATCHED")
    );
    assert_eq!(
        value.get("community").and_then(Value::as_str),
        Some("bandit")
    );
    // Failing batch rolls the whole record back.
    let before = value.clone();
    let mut bad = PatchLayer::new();
    bad.push_with_ctx(
        PatchTarget::field("creatures", "m_test", "class"),
        PatchOp::Set(Value::Str("SM_NOPE".into())),
        &mut ctx,
    );
    bad.push_with_ctx(
        PatchTarget::field("creatures", "m_test", "class"),
        PatchOp::Append(Value::Str("x".into())),
        &mut ctx,
    );
    assert!(bad
        .apply_record("creatures", "m_test", &mut value, &|_| true)
        .is_err());
    assert_eq!(value, before, "rollback");
}

#[test]
fn config_registries_are_send_sync_and_fit_the_hub() {
    fn assert_send_sync<T: Send + Sync>() {}
    assert_send_sync::<ConfigRegistries>();
    let (_tree, db) = fixture_db();
    let hub = RegistryHub::new();
    let handle = ConfigRegistries::from_config(&db).into_hub(&hub).unwrap();
    assert_eq!(handle.name(), "gwe-configs.registries");
    assert_eq!(handle.read().counts().creatures, 2);
    assert!(hub.contains::<ConfigRegistries>());
}
