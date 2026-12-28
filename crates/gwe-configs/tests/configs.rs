//! Integration tests for `gwe-configs`: synthetic LTX trees plus the real
//! `D:\Games\GlobalWarRust\gamedata\configs` data (skipped when absent).

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};

use gwe_configs::ConfigDb;

const REAL_GAME: &str = r"D:\Games\GlobalWarRust";

static NEXT_ID: AtomicUsize = AtomicUsize::new(0);

/// Temporary directory removed on drop.
struct TempTree {
    root: PathBuf,
}

impl TempTree {
    fn new(tag: &str) -> Self {
        let id = NEXT_ID.fetch_add(1, Ordering::SeqCst);
        let root = std::env::temp_dir().join(format!(
            "gwe-configs-test-{}-{}-{}",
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

    fn path(&self) -> &Path {
        &self.root
    }
}

impl Drop for TempTree {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

fn real_configs() -> Option<PathBuf> {
    let path = Path::new(REAL_GAME).join("gamedata").join("configs");
    if path.join("system.ltx").is_file() {
        Some(path)
    } else {
        None
    }
}

// ---------------------------------------------------------------------------
// Synthetic configurations
// ---------------------------------------------------------------------------

#[test]
fn loads_system_include_tree_with_cross_file_inheritance() {
    let tree = TempTree::new("include");
    tree.write(
        "configs/system.ltx",
        "#include \"sub/child.ltx\"\n\
         [base]\n\
         class = SYS_CLASS\n\
         value = 1\n\
         extra = keep\n",
    );
    tree.write(
        "configs/sub/child.ltx",
        "[child]:base\nkey = child\nvalue = 2\n",
    );
    let db = ConfigDb::load(&tree.configs_dir());

    assert_eq!(db.stats().files_scanned, 2);
    assert_eq!(db.stats().files_parsed, 2);
    assert_eq!(db.stats().errors, 0);
    assert_eq!(db.stats().warnings, 0);
    assert!(db.errors().is_empty());
    assert!(db.warnings().is_empty());

    // Section names are lower-cased by the parser; raw section exists.
    assert!(db.section("child").is_some());
    assert_eq!(db.section("CHILD").map(|s| s.name.as_str()), Some("child"));

    // Own key wins over the base, base keys are inherited across files.
    assert_eq!(db.value("child", "key"), Some("child"));
    assert_eq!(db.value("child", "value"), Some("2"));
    assert_eq!(db.value("child", "extra"), Some("keep"));
    assert_eq!(db.value("child", "class"), Some("SYS_CLASS"));
    assert_eq!(db.class_of("child"), Some("SYS_CLASS"));

    // Resolved items are sorted and merged (own overrides base).
    let resolved = db.resolved_items("child");
    let keys: Vec<&str> = resolved.iter().map(|(k, _)| k.as_str()).collect();
    assert_eq!(keys, vec!["class", "extra", "key", "value"]);
    assert_eq!(
        resolved
            .iter()
            .find(|(k, _)| k == "value")
            .map(|(_, v)| v.as_str()),
        Some("2")
    );

    let names = db.section_names();
    assert!(names.contains(&"base"));
    assert!(names.contains(&"child"));
    assert_eq!(db.sections().len(), names.len());
}

#[test]
fn load_recognises_gamedata_and_game_root_and_missing_root_is_an_error() {
    // root = gamedata dir (contains configs/system.ltx)
    let gamedata = TempTree::new("gamedata");
    gamedata.write("configs/system.ltx", "[root]\nclass = ROOT_CLASS\n");
    let db = ConfigDb::load(gamedata.path());
    assert_eq!(db.stats().errors, 0);
    assert_eq!(db.class_of("root"), Some("ROOT_CLASS"));

    // root = game dir (contains gamedata/configs/system.ltx)
    let game = TempTree::new("game");
    game.write(
        "gamedata/configs/system.ltx",
        "[game]\nclass = GAME_CLASS\n",
    );
    let db = ConfigDb::load(game.path());
    assert_eq!(db.stats().errors, 0);
    assert_eq!(db.class_of("game"), Some("GAME_CLASS"));

    // configs dir itself via load_configs_dir
    let db = ConfigDb::load_configs_dir(&game.path().join("gamedata").join("configs"));
    assert_eq!(db.class_of("game"), Some("GAME_CLASS"));

    // missing root: empty database, one error, no panic
    let missing = game.path().join("does-not-exist");
    let db = ConfigDb::load(&missing);
    assert!(db.is_empty());
    assert_eq!(db.errors().len(), 1);
    assert_eq!(db.stats().errors, 1);
    assert!(db.report_line().contains("| errors 1 warnings 0 |"));
    assert!(db.creatures().is_empty());
    assert!(db.zones().is_empty());

    // directory without system.ltx via load_configs_dir
    let empty = TempTree::new("empty");
    let db = ConfigDb::load_configs_dir(empty.path());
    assert_eq!(db.stats().errors, 1);
    assert!(db.is_empty());
}

#[test]
fn broken_files_and_missing_includes_do_not_panic() {
    let tree = TempTree::new("broken");
    tree.write(
        "configs/system.ltx",
        "#include \"missing.ltx\"\n\
         #include \"cyc_a.ltx\"\n\
         #include \"ok.ltx\"\n\
         [broken\n\
         class = X\n\
         [after]\n\
         class = AFTER_CLASS\n",
    );
    // Include cycle: a -> b -> a.
    tree.write(
        "configs/cyc_a.ltx",
        "#include \"cyc_b.ltx\"\n[ca]\nvalue = a\n",
    );
    tree.write(
        "configs/cyc_b.ltx",
        "#include \"cyc_a.ltx\"\n[cb]\nvalue = b\n",
    );
    tree.write("configs/ok.ltx", "[ok]\nclass = OK_CLASS\n");
    // CP1251 byte in a value must not abort parsing (decoded losslessly).
    fs::create_dir_all(tree.configs_dir().join("creatures")).unwrap();
    fs::write(
        tree.configs_dir().join("creatures").join("cp1251.ltx"),
        b"[cpsec]\nnote = \xcf\xf0\xe8\xe2\xe5\xf2\n",
    )
    .unwrap();

    let db = ConfigDb::load(&tree.configs_dir());

    assert_eq!(db.stats().errors, 1);
    assert!(
        db.errors().iter().any(|e| e.contains("missing.ltx")),
        "errors: {:?}",
        db.errors()
    );
    // The cycle files were each parsed once and both end up in the index.
    assert_eq!(db.value("ca", "value"), Some("a"));
    assert_eq!(db.value("cb", "value"), Some("b"));
    // Parsing continued after the broken header / missing include.
    assert_eq!(db.class_of("ok"), Some("OK_CLASS"));
    assert_eq!(db.class_of("after"), Some("AFTER_CLASS"));
    assert!(db.section("cpsec").is_some());
    // Malformed section header is a warning, not an error.
    assert!(db
        .warnings()
        .iter()
        .any(|w| w.contains("bad section header") && w.contains("system.ltx")));
    // No panic, and the report line is produced.
    assert!(db.report_line().starts_with("configs: "));
}

#[test]
fn duplicate_sections_merge_and_later_values_override() {
    let tree = TempTree::new("dups");
    tree.write(
        "configs/system.ltx",
        "#include \"extra.ltx\"\n\
         [dup]\n\
         a = from_system\n\
         b = keep\n\
         [local]\n\
         x = 1\n\
         [local]\n\
         y = 2\n",
    );
    tree.write("configs/extra.ltx", "[dup]\na = from_include\nc = added\n");
    let db = ConfigDb::load_configs_dir(&tree.configs_dir());

    // The including file's own keys override the included ones; keys present
    // only in the include are kept.
    assert_eq!(db.value("dup", "a"), Some("from_system"));
    assert_eq!(db.value("dup", "b"), Some("keep"));
    assert_eq!(db.value("dup", "c"), Some("added"));

    // Duplicate section inside one file merges keys and warns.
    assert_eq!(db.value("local", "x"), Some("1"));
    assert_eq!(db.value("local", "y"), Some("2"));
    assert!(db
        .warnings()
        .iter()
        .any(|w| w.contains("duplicate section") && w.contains("local")));
    assert_eq!(db.stats().warnings, 1);
}

#[test]
fn typed_views_from_synthetic_configs() {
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
        "configs/creatures/spawn_sections_test.ltx",
        "[spawn_variant]:m_test\n\
         character_profile = sim_default_test_0\n\
         spec_rank = master\n\
         $spawn = \"respawn\\variant\"\n",
    );
    tree.write(
        "configs/creatures/relations/test.ltx",
        "[rel_test]\nstalker = 1000\n",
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
         icon = ui_test_icon\n\
         precondition_functor = inv.pre_a\n\
         precondition_parameter = a & b\n\
         effect_functor = inv.eff_a\n\
         effect_parameter = something\n\
         prereq_functor = inv.req_a\n\
         prereq_tooltip_functor = inv.req_tip_a\n\
         prereq_params = p1\n",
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
    assert_eq!(db.errors(), &[] as &[String]);
    assert_eq!(db.warnings(), &[] as &[String]);
    assert_eq!(db.stats().errors, 0);
    assert_eq!(db.stats().warnings, 0);

    // --- creatures: template files only, spawn sections and relations skipped
    let creature = db.creatures().get("m_test").expect("m_test creature");
    assert_eq!(creature.class, "SM_TEST");
    assert_eq!(
        creature.visual.as_deref(),
        Some("monsters\\test\\test_model")
    );
    assert_eq!(creature.script.as_deref(), Some("bind_monster.bind"));
    assert_eq!(creature.spec.as_deref(), Some("weak"));
    assert_eq!(creature.community.as_deref(), Some("testers"));
    assert_eq!(creature.immunities_sect.as_deref(), Some("test_immunities"));
    assert_eq!(creature.spawn.as_deref(), Some("monsters\\test"));
    // Same-file inheritance: class/visual/script come from m_test.
    let spawn = db.creatures().get("test_spawn").expect("test_spawn");
    assert_eq!(spawn.class, "SM_TEST");
    assert_eq!(spawn.visual.as_deref(), Some("monsters\\test\\test_model"));
    assert_eq!(spawn.spawn.as_deref(), Some("respawn\\test"));
    assert_eq!(spawn.community.as_deref(), Some("loner"));
    assert!(!db.creatures().contains_key("spawn_variant"));
    assert!(!db.creatures().contains_key("rel_test"));
    assert_eq!(db.creatures().len(), 2);

    // --- zones: abstract base has no class, inherited class resolves
    let zone = db.zones().get("zone_test").expect("zone_test");
    assert_eq!(zone.class, "ZS_TEST");
    assert_eq!(zone.radius, Some(1.5));
    assert_eq!(zone.visual.as_deref(), Some("zones\\test"));
    assert_eq!(zone.script.as_deref(), Some("bind_anomaly_field.bind"));
    assert_eq!(zone.anomaly_type, Some(1));
    assert_eq!(zone.weapon_type, Some(13));
    assert_eq!(zone.hit_type.as_deref(), Some("explosion"));
    assert!(!db.zones().contains_key("zone_base"));
    assert_eq!(db.zones().len(), 1);

    // --- trade: per-file own sections, profiles resolved across includes
    let trade = db.trades().get("trade_test").expect("trade_test");
    assert_eq!(trade.section, "trade_test");
    assert_eq!(trade.file, "misc/trade/trade_test.ltx");
    assert_eq!(trade.trader_section, "trader");
    assert_eq!(trade.buy_condition.as_deref(), Some("buy_condition_test"));
    assert_eq!(trade.sell_condition.as_deref(), Some("sell_food"));
    assert_eq!(trade.buy_item_condition_factor, Some(0.3));
    assert_eq!(trade.buy_supplies.as_deref(), Some("supplies_test"));
    assert_eq!(trade.price_profile.as_deref(), Some("all"));
    assert_eq!(trade.discounts, vec!["discount_ach_3", "discount_0"]);
    assert!(trade
        .discounts_raw
        .as_deref()
        .unwrap()
        .contains("heavy_pockets_functor_5"));
    assert_eq!(trade.supply_sections, vec!["supplies_test"]);
    assert_eq!(trade.entries.len(), 2);
    let bread = trade.entries.iter().find(|e| e.item == "bread").unwrap();
    assert_eq!(bread.section, "supplies_test");
    assert_eq!(bread.count, Some(9.0));
    assert_eq!(bread.probability, Some(0.5));
    let medkit = trade.entries.iter().find(|e| e.item == "medkit").unwrap();
    assert_eq!(medkit.count, Some(2.0));
    assert_eq!(medkit.probability, Some(0.8));

    let profile = db
        .trade_profiles()
        .get("buy_condition_test")
        .expect("buy_condition_test");
    let pbread = profile.entries.iter().find(|e| e.item == "bread").unwrap();
    assert_eq!(pbread.price, Some(0.8));
    assert_eq!(pbread.probability, Some(0.5));
    let sell = db.trade_profiles().get("sell_food").unwrap();
    let sbread = sell.entries.iter().find(|e| e.item == "bread").unwrap();
    assert_eq!(sbread.price, Some(1.5));
    assert_eq!(sbread.probability, Some(2.0));
    let discount = db.discounts().get("discount_0").expect("discount_0");
    assert_eq!(discount.buy, Some(1.0));
    assert_eq!(discount.sell, Some(1.0));
    assert_eq!(discount.file, "misc/trade/profiles/discounts.ltx");

    // --- upgrades
    let up = db.upgrades().get("up_firsta_test_outfit").expect("upgrade");
    assert_eq!(up.target.as_deref(), Some("up_sect_firsta_test_outfit"));
    assert_eq!(up.effects, vec!["up_gr_firstab_test_outfit"]);
    assert_eq!(up.scheme_index, Some((0, 1)));
    assert_eq!(up.known, Some(true));
    assert_eq!(up.property.as_deref(), Some("prop_armor"));
    assert_eq!(up.name_id.as_deref(), Some("st_up_test_name"));
    assert_eq!(up.description_id.as_deref(), Some("st_up_test_descr"));
    assert_eq!(up.icon.as_deref(), Some("ui_test_icon"));
    assert_eq!(up.precondition_functor.as_deref(), Some("inv.pre_a"));
    // The LTX parser strips whitespace outside quoted strings (`a & b` -> `a&b`).
    assert_eq!(up.precondition_parameter.as_deref(), Some("a&b"));
    assert_eq!(up.effect_functor.as_deref(), Some("inv.eff_a"));
    assert_eq!(up.effect_parameter.as_deref(), Some("something"));
    assert_eq!(up.prereq_functor.as_deref(), Some("inv.req_a"));
    assert_eq!(up.prereq_tooltip_functor.as_deref(), Some("inv.req_tip_a"));
    assert_eq!(up.prereq_params.as_deref(), Some("p1"));
    assert_eq!(db.upgrades().len(), 1);

    let group = db
        .upgrade_groups()
        .get("up_gr_firstab_test_outfit")
        .expect("upgrade group");
    assert_eq!(group.elements, vec!["up_firsta_test_outfit"]);

    let effect = db
        .upgrade_effects()
        .get("up_sect_firsta_test_outfit")
        .expect("upgrade effect");
    assert_eq!(effect.cost, Some(605));
    assert_eq!(effect.value, Some(10.0));
    assert_eq!(
        effect.stats,
        vec![("fire_wound_protection".to_owned(), "0.05".to_owned())]
    );

    let info = db
        .upgrade_infos()
        .get("jup_test_tech_upgr")
        .expect("upgrade info");
    assert_eq!(info.file, "misc/upgrade_infos/jup_test_tech_upgr.ltx");
    assert_eq!(info.entries.len(), 1);
    assert_eq!(info.entries[0].upgrade, "up_sect_firsta_test_outfit");
    // The LTX parser strips whitespace outside quotes, so the condition is
    // stored compact (`{+tier_1}true,false%=...`).
    assert_eq!(
        info.entries[0].condition,
        "{+tier_1}true,false%=upgrade_hint(st_upgr_condlist)%"
    );

    // --- spawn sections: every section with resolved class/visual
    let spawn_variant = db
        .spawn_sections()
        .iter()
        .find(|s| s.section == "spawn_variant")
        .expect("spawn_variant spawn view");
    assert_eq!(spawn_variant.class.as_deref(), Some("SM_TEST"));
    assert_eq!(
        spawn_variant.visual.as_deref(),
        Some("monsters\\test\\test_model")
    );
    assert_eq!(spawn_variant.script.as_deref(), Some("bind_monster.bind"));
    assert!(db
        .spawn_sections()
        .iter()
        .any(|s| s.section == "zone_test" && s.class.as_deref() == Some("ZS_TEST")));
    // Relations have no class/visual.
    assert!(!db.spawn_sections().iter().any(|s| s.section == "rel_test"));

    // --- report line
    let line = db.report_line();
    assert!(
        line.contains("creatures 2, zones 1, trades 1, upgrades 1 | errors 0 warnings 0 | "),
        "report_line: {line}"
    );
}

#[test]
fn trade_files_keep_their_own_trader_and_supplies_sections() {
    let tree = TempTree::new("trade2");
    tree.write("configs/system.ltx", "[root]\nvalue = 1\n");
    tree.write(
        "configs/misc/trade/trade_a.ltx",
        "[trader]\n\
         buy_condition = cond_a\n\
         price_profile = p_a\n\
         [supplies_generic]\n\
         bread = 1, 0.5\n",
    );
    tree.write(
        "configs/misc/trade/trade_b.ltx",
        "[trader]\n\
         buy_condition = cond_b\n\
         price_profile = p_b\n\
         [supplies_generic]\n\
         vodka = 3, 0.9\n",
    );
    let db = ConfigDb::load_configs_dir(&tree.configs_dir());
    assert_eq!(db.trades().len(), 2);

    let a = db.trades().get("trade_a").unwrap();
    assert_eq!(a.buy_condition.as_deref(), Some("cond_a"));
    assert_eq!(a.price_profile.as_deref(), Some("p_a"));
    assert_eq!(a.entries.len(), 1);
    assert_eq!(a.entries[0].item, "bread");
    assert_eq!(a.entries[0].count, Some(1.0));

    let b = db.trades().get("trade_b").unwrap();
    assert_eq!(b.buy_condition.as_deref(), Some("cond_b"));
    assert_eq!(b.price_profile.as_deref(), Some("p_b"));
    assert_eq!(b.entries.len(), 1);
    assert_eq!(b.entries[0].item, "vodka");
    assert_eq!(b.entries[0].count, Some(3.0));
    assert_eq!(b.entries[0].probability, Some(0.9));
}

#[test]
fn wildcard_include_loads_every_matching_file() {
    let tree = TempTree::new("wildcard");
    tree.write(
        "configs/system.ltx",
        "#include \"parts/*.ltx\"\n[system]\nvalue = sys\n",
    );
    tree.write("configs/parts/p1.ltx", "[part1]\nclass = C1\n");
    tree.write("configs/parts/p2.ltx", "[part2]\nclass = C2\n");
    tree.write("configs/parts/ignore.txt", "[not_ltx]\nclass = C3\n");
    let db = ConfigDb::load_configs_dir(&tree.configs_dir());

    assert_eq!(db.stats().errors, 0);
    assert_eq!(db.class_of("part1"), Some("C1"));
    assert_eq!(db.class_of("part2"), Some("C2"));
    assert!(db.section("not_ltx").is_none());
    assert_eq!(db.stats().files_parsed, 3);
}

#[test]
fn section_names_and_keys_are_case_insensitive_and_backslash_includes_work() {
    let tree = TempTree::new("case");
    tree.write(
        "configs/system.ltx",
        "#include \"Sub\\\\Child.LTX\"\n\
         [MySection]\n\
         Class = SM_CASE\n\
         Visual = \"models\\case_model\"\n",
    );
    tree.write(
        "configs/sub/child.ltx",
        "[ChildSec]:mysection\nEXTRA = yes\n",
    );
    let db = ConfigDb::load_configs_dir(&tree.configs_dir());

    assert_eq!(db.stats().errors, 0);
    assert!(db.section("mysection").is_some());
    assert!(db.section("MYSECTION").is_some());
    assert_eq!(db.value("MySection", "class"), Some("SM_CASE"));
    assert_eq!(db.value("MySection", "CLASS"), Some("SM_CASE"));
    assert_eq!(db.value("mysection", "visual"), Some("models\\case_model"));
    assert_eq!(db.class_of("mysection"), Some("SM_CASE"));
    // Cross-file inheritance is case-insensitive on the base name.
    assert_eq!(db.class_of("childsec"), Some("SM_CASE"));
    assert_eq!(db.value("childsec", "extra"), Some("yes"));
}

#[test]
fn unresolved_base_is_warned_and_inheritance_cycles_terminate() {
    let tree = TempTree::new("orphan");
    tree.write(
        "configs/system.ltx",
        "[orphan]:missing_base\n\
         x = 1\n\
         [cyc1]:cyc2\n\
         a = 1\n\
         [cyc2]:cyc1\n\
         b = 2\n",
    );
    let db = ConfigDb::load_configs_dir(&tree.configs_dir());

    assert_eq!(db.stats().errors, 0);
    assert_eq!(
        db.warnings(),
        &["system.ltx: [orphan]: unknown base section [missing_base]".to_owned()]
    );
    assert_eq!(db.stats().warnings, 1);
    assert_eq!(db.value("orphan", "x"), Some("1"));
    assert_eq!(db.class_of("orphan"), None);

    // Cycles must terminate and still yield the own values of each section.
    assert_eq!(db.value("cyc1", "a"), Some("1"));
    assert_eq!(db.value("cyc2", "b"), Some("2"));
    let resolved = db.resolved_items("cyc1");
    assert!(resolved.iter().any(|(k, v)| k == "a" && v == "1"));
    assert!(resolved.iter().any(|(k, v)| k == "b" && v == "2"));
}

// ---------------------------------------------------------------------------
// Real data (skipped when D:\Games\GlobalWarRust is absent)
// ---------------------------------------------------------------------------

#[test]
fn real_configs_load_without_panics_and_cover_the_tree() {
    let Some(_) = real_configs() else {
        eprintln!("skipped: real configs not found at {}", dir_display());
        return;
    };
    let db = ConfigDb::load(&Path::new(REAL_GAME)); // game root -> gamedata/configs

    assert_eq!(db.errors(), &[] as &[String], "errors: {:?}", db.errors());
    assert_eq!(db.stats().errors, 0);
    let stats = db.stats();
    assert!(
        stats.files_parsed > 500,
        "files_parsed={}",
        stats.files_parsed
    );
    assert_eq!(stats.files_scanned, stats.files_parsed);
    assert!(stats.sections > 5000, "sections={}", stats.sections);
    assert!(stats.creatures >= 100, "creatures={}", stats.creatures);
    assert!(stats.zones >= 100, "zones={}", stats.zones);
    assert!(stats.trades >= 65, "trades={}", stats.trades);
    assert!(stats.upgrades >= 1000, "upgrades={}", stats.upgrades);
    assert!(stats.spawn_sections >= 1000);
    assert!(stats.load_ms > 0.0);
    assert_eq!(stats.sections, db.sections().len());
    assert_eq!(stats.creatures, db.creatures().len());
    assert_eq!(stats.zones, db.zones().len());
    assert_eq!(stats.trades, db.trades().len());
    assert_eq!(stats.upgrades, db.upgrades().len());

    println!("{}", db.report_line());
}

#[test]
fn real_configs_examples_are_parsed_correctly() {
    let Some(dir) = real_configs() else {
        eprintln!("skipped: real configs not found at {}", dir_display());
        return;
    };
    let db = ConfigDb::load_configs_dir(&dir);

    // --- creature: wild boar template and its rank variant
    let boar = db.creatures().get("m_boar_e").expect("m_boar_e");
    assert_eq!(boar.class, "SM_BOARW");
    assert_eq!(
        boar.visual.as_deref(),
        Some("monsters\\mutant_boar\\mutant_boar")
    );
    assert_eq!(boar.script.as_deref(), Some("bind_monster.bind"));
    let boar_normal = db.creatures().get("boar_normal").expect("boar_normal");
    assert_eq!(boar_normal.class, "SM_BOARW");
    assert_eq!(
        boar_normal.visual.as_deref(),
        Some("monsters\\mutant_boar\\mutant_boar")
    );
    assert_eq!(boar_normal.spec.as_deref(), Some("normal"));
    assert_eq!(boar_normal.community.as_deref(), Some("boar"));
    assert_eq!(
        boar_normal.spawn.as_deref(),
        Some("monsters\\boars\\boar_02_normal")
    );
    assert_eq!(db.class_of("actor"), Some("S_ACTOR"));
    assert_eq!(
        db.creatures().get("stalker").map(|c| c.class.as_str()),
        Some("AI_STL_S")
    );

    // --- zone: mine field anomaly
    let mine = db.zones().get("zone_mine_field").expect("zone_mine_field");
    assert_eq!(mine.class, "ZS_MBALD");
    assert_eq!(mine.radius, Some(1.5));
    assert_eq!(mine.script.as_deref(), Some("bind_anomaly_field.bind"));
    assert_eq!(mine.anomaly_type, Some(1));
    assert_eq!(mine.weapon_type, Some(13));
    assert_eq!(mine.hit_type.as_deref(), Some("explosion"));
    // Abstract base section has no class and stays out of the zone view.
    assert!(!db.zones().contains_key("zone_base"));
    assert!(db.section("zone_base").is_some());
    let teleport = db.zones().get("zone_teleport").expect("zone_teleport");
    assert_eq!(teleport.class, "ZS_MBALD");
    assert_eq!(teleport.radius, Some(1.0));
    assert_eq!(teleport.hit_type.as_deref(), Some("strike"));

    // --- trader: barman (own [trader] + [supplies_generic] of that file)
    let barman = db.trades().get("trade_barman").expect("trade_barman");
    assert_eq!(barman.file, "misc/trade/trade_barman.ltx");
    assert_eq!(
        barman.buy_condition.as_deref(),
        Some("buy_condition_generic")
    );
    assert_eq!(
        barman.sell_condition.as_deref(),
        Some("sell_condition_generic")
    );
    assert_eq!(barman.buy_item_condition_factor, Some(0.3));
    assert_eq!(barman.buy_supplies.as_deref(), Some("supplies_generic"));
    assert_eq!(barman.price_profile.as_deref(), Some("barman"));
    assert!(barman.discounts.contains(&"discount_0".to_owned()));
    assert!(barman
        .discounts
        .contains(&"discount_achievement_3".to_owned()));
    assert!(
        barman.entries.len() >= 40,
        "entries={}",
        barman.entries.len()
    );
    assert_eq!(barman.supply_sections, vec!["supplies_generic"]);
    let ammo = barman
        .entries
        .iter()
        .find(|e| e.item == "ammo_11.43x23_fmj")
        .expect("ammo entry");
    assert_eq!(ammo.section, "supplies_generic");
    assert_eq!(ammo.count, Some(9.0));
    assert_eq!(ammo.probability, Some(0.5));
    // `trade_generic` has no buy_supplies and no own assortment.
    let generic = db.trades().get("trade_generic").expect("trade_generic");
    assert_eq!(generic.buy_supplies, None);
    assert!(generic.entries.is_empty());
    assert_eq!(
        generic.buy_condition.as_deref(),
        Some("buy_condition_generic")
    );

    // profiles and discounts from misc/trade/profiles/
    let food = db.trade_profiles().get("buy_food").expect("buy_food");
    let bread = food.entries.iter().find(|e| e.item == "bread").unwrap();
    assert_eq!(bread.price, Some(0.8));
    assert_eq!(bread.probability, Some(0.5));
    let cond = db
        .trade_profiles()
        .get("buy_condition_generic")
        .expect("buy_condition_generic");
    assert!(cond.entries.len() >= 500, "entries={}", cond.entries.len());
    let discount0 = db.discounts().get("discount_0").expect("discount_0");
    assert_eq!(discount0.buy, Some(1.0));
    assert_eq!(discount0.sell, Some(1.0));

    // --- upgrades: outfit and weapon upgrades come from the same sections
    let up = db
        .upgrades()
        .get("up_firsta_stalker_outfit")
        .expect("up_firsta_stalker_outfit");
    assert_eq!(up.target.as_deref(), Some("up_sect_firsta_stalker_outfit"));
    assert_eq!(up.effects, vec!["up_gr_firstcd_stalker_outfit"]);
    assert_eq!(up.scheme_index, Some((0, 0)));
    assert_eq!(up.known, Some(true));
    assert_eq!(up.property.as_deref(), Some("prop_armor"));
    assert_eq!(up.name_id.as_deref(), Some("st_up_arm_a7_name"));
    assert_eq!(
        up.icon.as_deref(),
        Some("ui_inGame2_upgrade_stalker_outfit_1")
    );
    let effect = db
        .upgrade_effects()
        .get("up_sect_firsta_stalker_outfit")
        .expect("effect");
    assert_eq!(effect.cost, Some(605));
    assert_eq!(effect.value, Some(10.0));
    assert!(effect
        .stats
        .iter()
        .any(|(k, v)| k == "fire_wound_protection" && v == "0.05"));
    assert_eq!(
        db.upgrade_groups()
            .get("up_gr_firstab_stalker_outfit")
            .map(|g| g.elements.clone()),
        Some(vec!["up_firsta_stalker_outfit".to_owned()])
    );
    // Weapon upgrades (weapons/upgrades/*.ltx, reached through the system.ltx
    // include tree) share the same shape.
    let ak = db.upgrades().get("up_firsta_ak74").expect("up_firsta_ak74");
    assert_eq!(ak.target.as_deref(), Some("up_sect_firsta_ak74"));
    assert_eq!(ak.effects, vec!["up_gr_firstcd_ak74"]);
    assert_eq!(ak.property.as_deref(), Some("prop_recoil"));
    let ak_effect = db
        .upgrade_effects()
        .get("up_sect_firsta_ak74")
        .expect("up_sect_firsta_ak74");
    assert_eq!(ak_effect.cost, Some(1600));
    assert_eq!(ak_effect.value, Some(-10.0));

    // --- technician availability tables
    assert_eq!(db.upgrade_infos().len(), 14);
    let info = db
        .upgrade_infos()
        .get("jup_b217_stalker_tech_upgr")
        .expect("jup_b217_stalker_tech_upgr");
    assert_eq!(
        info.file,
        "misc/upgrade_infos/jup_b217_stalker_tech_upgr.ltx"
    );
    assert!(info.entries.len() >= 500, "entries={}", info.entries.len());
    assert!(info
        .entries
        .iter()
        .any(|e| e.upgrade == "up_sect_firsta_ak74u"
            && e.condition.contains("jup_b217_stalker_tech_upgrade_tier_1")));

    // --- spawn section view (inherits class/visual/script through the chain)
    let spawn = db
        .spawn_sections()
        .iter()
        .find(|s| s.section == "stalker_silent")
        .expect("stalker_silent");
    assert_eq!(spawn.class.as_deref(), Some("AI_STL_S"));
    assert_eq!(
        spawn.visual.as_deref(),
        Some("actors\\stalker_hero\\stalker_hero_1.ogf")
    );
    assert_eq!(spawn.script.as_deref(), Some("bind_stalker.init"));
}

#[test]
fn real_configs_section_index_has_at_least_1000_names() {
    let Some(dir) = real_configs() else {
        eprintln!("skipped: real configs not found at {}", dir_display());
        return;
    };
    let db = ConfigDb::load_configs_dir(&dir);
    let names = db.section_names();
    assert!(names.len() >= 1000, "sections={}", names.len());
    assert!(db.section("monster_base").is_some());
    assert!(db.section("m_boar_e").is_some());
    assert!(db.section("zone_mine_field").is_some());
    assert_eq!(db.value("m_boar_e", "class"), Some("SM_BOARW"));
    assert!(db.value("actor", "class") == Some("S_ACTOR"));
    // Raw section access is case-insensitive.
    assert!(db.section("M_BOAR_E").is_some());
    // Names are sorted and lower-case.
    assert!(names.windows(2).all(|w| w[0] <= w[1]));
    assert!(names.iter().all(|n| n.to_ascii_lowercase() == *n));
}

fn dir_display() -> String {
    Path::new(REAL_GAME).display().to_string()
}

#[test]
fn trade_supplies_inherit_base_sections_and_root_trader_ltx() {
    let tree = TempTree::new("trade_addons");
    tree.write("configs/system.ltx", "[root]\nvalue = 1\n");
    tree.write(
        "configs/misc/trade/supplies_addons.ltx",
        "[supplies_addons_all]\nmy_drink = 2, 1\n[supplies_addons_medic]\nmy_pill = 1, 0.5\n",
    );
    tree.write(
        "configs/misc/trade/trade_addon_test.ltx",
        "#include \"supplies_addons.ltx\"\n\
         [trader]\n\
         buy_supplies = supplies_test\n\
         [supplies_test]:supplies_addons_all,supplies_addons_medic\n\
         bread = 9, 0.5\n\
         my_drink = 5, 0.9\n",
    );
    // `trader.ltx` in the configs root is a trader file too.
    tree.write(
        "configs/trader.ltx",
        "[trader]\nbuy_supplies = supplies_root\n[supplies_root]\nvodka = 4, 0.7\n",
    );
    let db = ConfigDb::load_configs_dir(&tree.configs_dir());
    assert_eq!(db.stats().errors, 0, "errors: {:?}", db.errors());

    let trade = db.trades().get("trade_addon_test").expect("trade_addon_test");
    assert_eq!(trade.supply_sections, vec!["supplies_test"]);
    let bread = trade
        .entries
        .iter()
        .find(|e| e.item == "bread")
        .expect("own bread entry");
    assert_eq!(bread.section, "supplies_test");
    assert_eq!(bread.count, Some(9.0));
    // Own key wins over the inherited `supplies_addons_all` line.
    let drink = trade
        .entries
        .iter()
        .find(|e| e.item == "my_drink")
        .expect("inherited my_drink entry");
    assert_eq!(drink.section, "supplies_test");
    assert_eq!(drink.count, Some(5.0));
    assert_eq!(drink.probability, Some(0.9));
    // A role section only reachable through `base` is included as well.
    let pill = trade
        .entries
        .iter()
        .find(|e| e.item == "my_pill")
        .expect("inherited my_pill entry");
    assert_eq!(pill.section, "supplies_addons_medic");
    assert_eq!(pill.count, Some(1.0));
    assert_eq!(pill.probability, Some(0.5));
    assert_eq!(trade.entries.len(), 3);

    // Root `trader.ltx`: `TradeDef` is built with its own assortment.
    let root_trader = db
        .trades()
        .get("trader")
        .expect("configs/trader.ltx must produce a TradeDef");
    assert_eq!(root_trader.file, "trader.ltx");
    assert_eq!(root_trader.buy_supplies.as_deref(), Some("supplies_root"));
    let vodka = root_trader
        .entries
        .iter()
        .find(|e| e.item == "vodka")
        .expect("root trader vodka entry");
    assert_eq!(vodka.section, "supplies_root");
    assert_eq!(vodka.count, Some(4.0));
    assert_eq!(vodka.probability, Some(0.7));
}

#[test]
fn inheritance_semantics_are_shared_and_independent_of_declaration_order() {
    // `[local]` is declared before the overlay, `[external]` lives in a file
    // included after it; the last base (`external`) must win in both the
    // config database and the asset parser (review 95 C2).
    let tree = TempTree::new("c2-order");
    tree.write(
        "configs/system.ltx",
        "[test_overlay]:local,external\n\
         class = explicit\n\
         [local]\n\
         class = O_ACTOR\n\
         local_only = yes\n\
         #include \"external.ltx\"\n",
    );
    tree.write("configs/external.ltx", "[external]\nclass = II_FOOD\n");
    let db = ConfigDb::load_configs_dir(&tree.configs_dir());
    assert_eq!(db.class_of("test_overlay"), Some("explicit"), "own key wins");
    assert_eq!(db.value("test_overlay", "local_only"), Some("yes"));

    tree.write(
        "configs/system.ltx",
        "[test_overlay]:local,external\n\
         [local]\n\
         class = O_ACTOR\n\
         #include \"external.ltx\"\n",
    );
    let db = ConfigDb::load_configs_dir(&tree.configs_dir());
    assert_eq!(
        db.class_of("test_overlay"),
        Some("II_FOOD"),
        "the last base wins even when declared later"
    );
    let assets = gwe_assets::AssetRoot::open(tree.configs_dir()).unwrap();
    let doc = gwe_assets::LtxDocument::load(&assets, "system.ltx").unwrap();
    assert_eq!(
        doc.get("test_overlay", "class"),
        Some("II_FOOD"),
        "assets parser resolves the same graph identically"
    );

    // Missing keys are cached as missing and repeated lookups stay stable.
    assert_eq!(db.value("test_overlay", "absent"), None);
    assert_eq!(db.value("test_overlay", "absent"), None);
    assert_eq!(db.value("test_overlay", "absent"), None);
    assert_eq!(
        db.resolved_items("test_overlay")
            .into_iter()
            .find(|(k, _)| k == "class")
            .map(|(_, v)| v),
        Some("II_FOOD".to_owned())
    );

    // Duplicate section headers merge their base lists as well.
    tree.write(
        "configs/system.ltx",
        "[dup]:first\n\
         [first]\n\
         class = II_FOOD\n\
         [dup]:second\n\
         [second]\n\
         class = O_ACTOR\n",
    );
    let db = ConfigDb::load_configs_dir(&tree.configs_dir());
    assert_eq!(db.class_of("dup"), Some("O_ACTOR"), "later base wins");
}

#[test]
fn inheritance_depth_limit_is_shared_between_configs_and_assets() {
    let mut text = String::from("[chain0]\nclass = ROOT\n");
    for depth in 1..=36 {
        text.push_str(&format!("[chain{depth}]:chain{}\n", depth - 1));
    }
    let tree = TempTree::new("c2-depth");
    tree.write("configs/system.ltx", &text);
    let db = ConfigDb::load_configs_dir(&tree.configs_dir());
    let doc = gwe_assets::LtxDocument::parse(&text);
    let limit = gwe_assets::MAX_INHERITANCE_DEPTH;
    assert_eq!(db.class_of(&format!("chain{limit}")), Some("ROOT"));
    assert_eq!(db.class_of(&format!("chain{}", limit + 1)), None);
    assert_eq!(
        doc.get(&format!("chain{limit}"), "class"),
        Some("ROOT")
    );
    assert_eq!(doc.get(&format!("chain{}", limit + 1), "class"), None);
    // Every depth below the limit agrees between the two readers.
    for depth in 0..=limit {
        assert_eq!(
            db.class_of(&format!("chain{depth}")),
            doc.get(&format!("chain{depth}"), "class"),
            "depth {depth}"
        );
    }
    // A cycle terminates and keeps the own keys of every section.
    tree.write(
        "configs/system.ltx",
        "[cyc_a]:cyc_b\n[cyc_b]:cyc_a\nk = own\n",
    );
    let db = ConfigDb::load_configs_dir(&tree.configs_dir());
    assert_eq!(db.value("cyc_a", "k"), Some("own"));
    let doc = gwe_assets::LtxDocument::parse("[cyc_a]:cyc_b\n[cyc_b]:cyc_a\nk = own\n");
    assert_eq!(doc.get("cyc_a", "k"), Some("own"));
}

#[test]
fn audit_observes_one_parse_and_all_diagnostics_before_sample_cap() {
    use gwe_configs::ConfigEvent;
    let tree = TempTree::new("inspect");
    let mut system = String::from("#include \"base.ltx\"\n#include \"BASE.ltx\"\n");
    for i in 0..132 {
        system.push_str(&format!("#include \"missing_{i}.ltx\"\n"));
    }
    tree.write("configs/system.ltx", &system);
    tree.write("configs/base.ltx", "[base]\nclass=II_FOOD\n");
    let mut parsed = Vec::new();
    let mut errors = Vec::new();
    let db = ConfigDb::inspect_configs_dir(&tree.configs_dir(), &mut |path, event| {
        match event {
            ConfigEvent::Parsed => parsed.push(path.to_owned()),
            ConfigEvent::Error(message) => errors.push((path.to_owned(), message.to_owned())),
            ConfigEvent::Warning(message) => panic!("{path}: {message}"),
        }
    });
    assert_eq!(parsed, ["system.ltx", "base.ltx"]);
    assert_eq!(db.class_of("base"), Some("II_FOOD"));
    assert_eq!(errors.len(), 132);
    assert_eq!(errors[131].0, "missing_131.ltx");
    assert_eq!(db.errors().len(), 128);
}
