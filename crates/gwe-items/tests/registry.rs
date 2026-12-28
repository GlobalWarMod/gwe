//! Registry tests for `gwe-items` (plan 45 §4.3, API-2a): synthetic item root
//! plus the real `D:\Games\GlobalWarRust` root when present.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};

use gwe_items::entry_registry::BUILTIN_PROVIDER;
use gwe_items::{ItemDef, ItemKind, ItemRegistries, ItemRegistry, WeaponStats};
use gwe_registry::{
    AddonId, ConflictPolicy, Ctx, Owner, PatchLayer, PatchOp, PatchTarget, RegisterOutcome, RegistryError,
    RegistryHub, Scope, Value,
};

const REAL_ROOT: &str = r"D:\Games\GlobalWarRust";

static NEXT_ID: AtomicUsize = AtomicUsize::new(0);

struct TempRoot {
    root: PathBuf,
}

impl TempRoot {
    fn new(tag: &str) -> Self {
        let id = NEXT_ID.fetch_add(1, Ordering::SeqCst);
        let root = std::env::temp_dir().join(format!(
            "gwe-items-registry-{}-{}-{}",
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
}

impl Drop for TempRoot {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

fn addon() -> AddonId {
    AddonId::parse("test_addon").unwrap()
}

fn fixture_registry() -> (TempRoot, ItemRegistry) {
    let tree = TempRoot::new("synthetic");
    tree.write(
        "gamedata/configs/system.ltx",
        "[wpn_sys]\n\
         inv_name = st_wpn_sys\n\
         class = WP_TEST\n\
         inv_weight = 2.0\n\
         cost = 100\n",
    );
    tree.write(
        "gamedata/configs/weapons/w_test.ltx",
        "[wpn_ak_test]\n\
         inv_name = st_wpn_ak_test\n\
         class = WP_AK_TEST\n\
         inv_weight = 3.5\n\
         cost = 1500\n\
         hit_power = 2.0\n\
         rpm = 600\n\
         fire_modes = 1, -1\n\
         ammo_class = ammo_9x18_fmj, ammo_9x18_pmm\n\
         ammo_mag_size = 30\n",
    );
    tree.write(
        "gamedata/configs/misc/items/items.ltx",
        "[medkit_test]\n\
         inv_name = st_medkit_test\n\
         class = II_MEDKIT\n\
         inv_weight = 0.4\n\
         cost = 50\n",
    );
    tree.write(
        "gamedata/configs/misc/outfit/outfit.ltx",
        "[outfit_test]\n\
         inv_name = st_outfit_test\n\
         class = EQU_TEST\n\
         inv_weight = 5.0\n\
         cost = 500\n\
         additional_inventory_weight = 10\n",
    );
    let reg = ItemRegistry::load(&tree.root);
    assert!(reg.warnings().is_empty(), "{:?}", reg.warnings());
    (tree, reg)
}

#[test]
fn builtins_match_the_item_registry_counts_and_order() {
    let (_tree, items) = fixture_registry();
    assert_eq!(items.len(), 4);
    assert_eq!(items.stats().weapons, 2);
    let reg = ItemRegistries::from_items(&items);
    assert_eq!(reg.len(), items.len());
    assert_eq!(reg.len(), 4);
    assert_eq!(reg.weapon_count(), items.stats().weapons);
    assert_eq!(reg.weapon_count(), 2);
    // Lookup by id (case-insensitive) and registration order equals load order.
    let ak = reg.lookup("wpn_ak_test").expect("wpn_ak_test");
    assert_eq!(ak.kind, ItemKind::Weapon);
    assert_eq!(ak.cost, 1500);
    assert_eq!(
        reg.lookup("WPN_AK_TEST").map(|d| d.section.as_str()),
        Some("wpn_ak_test")
    );
    assert_eq!(reg.lookup("medkit_test").unwrap().kind, ItemKind::Item);
    assert_eq!(reg.lookup("outfit_test").unwrap().kind, ItemKind::Outfit);
    assert!(reg.lookup("nope").is_none());
    let order: Vec<&str> = reg.items().iter().map(|(k, _)| k.as_str()).collect();
    let expected: Vec<String> = items
        .defs()
        .iter()
        .map(|d| d.section.to_ascii_lowercase())
        .collect();
    assert_eq!(order, expected);
    // Weapon record.
    let weapon = reg.weapon("wpn_ak_test").expect("ak weapon stats");
    assert_eq!(weapon.mag_size, Some(30));
    assert_eq!(weapon.fire_modes, vec![1, -1]);
    assert_eq!(weapon.ammo_class.len(), 2);
    assert!(reg.weapon("medkit_test").is_none());
    // Builtin owner, no conflicts.
    assert_eq!(
        reg.owner_of("wpn_ak_test"),
        Some(&Owner::builtin(BUILTIN_PROVIDER))
    );
    assert!(reg.items().conflicts().is_empty());
    assert!(reg.weapons().conflicts().is_empty());
}

#[test]
fn real_root_registry_matches_the_item_registry_when_present() {
    if !Path::new(REAL_ROOT).join("gamedata/configs").is_dir() {
        eprintln!("skip: no real root {REAL_ROOT}");
        return;
    }
    let items = ItemRegistry::load(Path::new(REAL_ROOT));
    let reg = ItemRegistries::from_items(&items);
    assert_eq!(reg.len(), items.len());
    assert_eq!(reg.weapon_count(), items.stats().weapons);
    assert!(reg.len() > 0, "real root has item definitions");
    assert!(reg.weapon_count() > 0, "real root has weapons");
    for def in items.defs() {
        let found = reg.lookup(&def.section).expect("every def registered");
        assert_eq!(found.section, def.section);
    }
}

#[test]
fn addon_item_added_overridden_and_removed_via_scope() {
    let (_tree, items) = fixture_registry();
    let mut reg = ItemRegistries::from_items(&items);
    let before = reg.len();
    let mut ctx = Ctx::addon(addon());
    let def = ItemDef {
        section: "my_mod_artefact".into(),
        name_id: "st_my_mod_artefact".into(),
        weight: 0.5,
        cost: 2500,
        visual: Some("artefact\\mod".into()),
        kind: ItemKind::Item,
        class: "ARTEFACT".into(),
        weapon: None,
        outfit: None,
        eat_health: 0.0,
        boost_health_restore: 0.0,
    };
    assert_eq!(
        reg.register_item(def, &mut ctx).unwrap(),
        RegisterOutcome::Inserted
    );
    assert_eq!(reg.len(), before + 1);
    assert_eq!(reg.lookup("my_mod_artefact").unwrap().cost, 2500);
    // Addon weapon.
    let stats = WeaponStats {
        hit_power: Some(1.5),
        rpm: Some(300.0),
        fire_modes: vec![1],
        ammo_class: vec!["ammo_mod".into()],
        mag_size: Some(10),
        ..WeaponStats::default()
    };
    assert_eq!(
        reg.register_weapon("wpn_mod", stats, &mut ctx).unwrap(),
        RegisterOutcome::Inserted
    );
    assert_eq!(reg.weapon_count(), 3);
    // Scope cleanup removes the addon item + weapon; builtins stay.
    let scope = Scope::new(Owner::addon(addon()));
    assert_eq!(reg.remove_owner(scope.owner()), (1, 1));
    assert_eq!(reg.len(), before);
    assert_eq!(reg.weapon_count(), 2);
    assert!(reg.lookup("my_mod_artefact").is_none());
    assert!(reg.lookup("medkit_test").is_some());
    // Foreign override of a builtin item: replaced + conflict recorded
    // (gwe-registry transfers the entry to the incoming owner).
    let mut copy = reg.lookup("medkit_test").unwrap().clone();
    copy.cost = 99;
    assert_eq!(
        reg.register_item(copy.clone(), &mut ctx).unwrap(),
        RegisterOutcome::ReplacedConflict
    );
    assert_eq!(reg.lookup("medkit_test").unwrap().cost, 99);
    assert_eq!(reg.items().conflicts().len(), 1);
    assert_eq!(reg.owner_of("medkit_test"), Some(&Owner::addon(addon())));
    assert_eq!(
        reg.register_item(copy, &mut ctx).unwrap(),
        RegisterOutcome::ReplacedSameOwner
    );
    assert_eq!(reg.items().conflicts().len(), 1);
    // Deny policy rejects foreign duplicates.
    let mut deny = ItemRegistries::from_items(&items);
    deny.items_mut().set_policy(ConflictPolicy::Deny);
    let mut copy = deny.lookup("medkit_test").unwrap().clone();
    copy.cost = 1;
    let err = deny
        .register_item(copy, &mut Ctx::addon(AddonId::parse("other").unwrap()))
        .unwrap_err();
    assert!(matches!(err, RegistryError::Duplicate { .. }), "{err}");
}

#[test]
fn patch_layer_applies_and_rolls_back_item_and_weapon_records() {
    let (_tree, items) = fixture_registry();
    let reg = ItemRegistries::from_items(&items);
    let mut value = gwe_items::item_value(reg.lookup("wpn_ak_test").unwrap());
    assert_eq!(value.get("cost").and_then(Value::as_i64), Some(1500));
    let mut layer = PatchLayer::new();
    let mut ctx = Ctx::addon(addon());
    layer.push_with_ctx(
        PatchTarget::field("items", "wpn_ak_test", "cost"),
        PatchOp::Set(Value::Int(2000)),
        &mut ctx,
    );
    layer.push_with_ctx(
        PatchTarget::field("items", "wpn_ak_test", "weight"),
        PatchOp::Set(Value::Float(4.0)),
        &mut ctx,
    );
    let report = layer
        .apply_record("items", "wpn_ak_test", &mut value, &|_| true)
        .unwrap();
    assert_eq!(report.applied, 2);
    assert_eq!(value.get("cost").and_then(Value::as_i64), Some(2000));
    assert_eq!(value.get("weight").and_then(Value::as_f64), Some(4.0));
    let before = value.clone();
    let mut bad = PatchLayer::new();
    bad.push_with_ctx(
        PatchTarget::field("items", "wpn_ak_test", "cost"),
        PatchOp::Set(Value::Int(1)),
        &mut ctx,
    );
    bad.push_with_ctx(
        PatchTarget::field("items", "wpn_ak_test", "cost"),
        PatchOp::Append(Value::Int(1)),
        &mut ctx,
    );
    assert!(bad
        .apply_record("items", "wpn_ak_test", &mut value, &|_| true)
        .is_err());
    assert_eq!(value, before, "rollback");
    // Weapon record: append an ammo class, then roll back a failing batch.
    let mut weapon = gwe_items::weapon_value(reg.weapon("wpn_ak_test").unwrap());
    let mut wlayer = PatchLayer::new();
    wlayer.push_with_ctx(
        PatchTarget::field("weapons", "wpn_ak_test", "ammo_class"),
        PatchOp::Append(Value::Str("ammo_mod".into())),
        &mut ctx,
    );
    let report = wlayer
        .apply_record("weapons", "wpn_ak_test", &mut weapon, &|_| true)
        .unwrap();
    assert_eq!(report.applied, 1);
    assert_eq!(
        weapon.get("ammo_class").and_then(Value::as_list).map(Vec::len),
        Some(3)
    );
    let before = weapon.clone();
    let mut wbad = PatchLayer::new();
    wbad.push_with_ctx(
        PatchTarget::field("weapons", "wpn_ak_test", "rpm"),
        PatchOp::Set(Value::Float(900.0)),
        &mut ctx,
    );
    wbad.push_with_ctx(
        PatchTarget::field("weapons", "wpn_ak_test", "rpm"),
        PatchOp::Append(Value::Int(1)),
        &mut ctx,
    );
    assert!(wbad
        .apply_record("weapons", "wpn_ak_test", &mut weapon, &|_| true)
        .is_err());
    assert_eq!(weapon, before, "rollback");
}

#[test]
fn item_registries_are_send_sync_and_fit_the_hub() {
    fn assert_send_sync<T: Send + Sync>() {}
    assert_send_sync::<ItemRegistries>();
    let (_tree, items) = fixture_registry();
    let hub = RegistryHub::new();
    let handle = ItemRegistries::from_items(&items).into_hub(&hub).unwrap();
    assert_eq!(handle.name(), "gwe-items.registries");
    assert_eq!(handle.read().len(), 4);
    assert!(hub.contains::<ItemRegistries>());
}

#[test]
fn shared_item_generation_includes_external_bases_and_standalone_items() {
    use std::sync::Arc;
    let tree = TempRoot::new("generation");
    tree.write(
        "gamedata/configs/system.ltx",
        "#include \"defs/*.ltx\"\n#include \"items.ltx\"\n",
    );
    tree.write(
        "gamedata/configs/defs/a.ltx",
        "[base]\nclass = II_FOOD\ninv_weight=1\n",
    );
    tree.write("gamedata/configs/defs/b.ltx", "[base]\ninv_weight=2\n");
    tree.write("gamedata/configs/items.ltx", "[test]:base\ninv_name=st_item\n");
    tree.write(
        "gamedata/configs/weapons/gun.ltx",
        "[scope]\nclass=WP_SCOPE\ninv_name=st_scope\n",
    );
    tree.write(
        "gamedata/configs/misc/items/extra.ltx",
        "[ammo]\nclass=S_VOG25\ninv_name=st_ammo\n",
    );
    let db = Arc::new(gwe_configs::ConfigDb::load(&tree.root));
    let items = ItemRegistry::from_config(db.clone());
    assert!(Arc::ptr_eq(items.configs().unwrap(), &db));
    assert_eq!(items.len(), 3);
    assert_eq!(items.get("TEST").unwrap().weight, 2.0);
    assert_eq!(items.get("test").unwrap().class, "II_FOOD");
    assert_eq!(items.get("scope").unwrap().kind, ItemKind::Item);
    assert!(items.get("scope").unwrap().weapon.is_none());
    assert_eq!(items.get("ammo").unwrap().kind, ItemKind::Ammo);
    assert_eq!(
        items.defs(),
        ItemRegistry::load(&tree.root.join("gamedata")).defs()
    );
    tree.write("gamedata/configs/defs/b.ltx", "[base]\ninv_weight=3\n");
    assert_eq!(ItemRegistry::from_config(db).defs(), items.defs());
    assert_eq!(ItemRegistry::load(&tree.root).get("test").unwrap().weight, 3.0);
}

#[test]
fn definitions_65536_are_stable_across_loads() {
    use std::fmt::Write as _;
    let tree = TempRoot::new("bulk");
    let mut ltx = String::from("[base]\nclass=II_FOOD\n");
    for i in 0..65_536 {
        writeln!(ltx, "[item_{i}]:base\ninv_name=name_{i}\ncost={i}").unwrap();
    }
    tree.write("gamedata/configs/system.ltx", &ltx);
    let first = ItemRegistry::load(&tree.root);
    let second = ItemRegistry::load(&tree.root.join("gamedata/configs"));
    assert_eq!(first.len(), 65_536);
    assert_eq!(first.get("ITEM_65535").unwrap().cost, 65_535);
    assert_eq!(first.defs(), second.defs());
    eprintln!(
        "65536 definitions: {:.1} / {:.1} ms",
        first.stats().load_ms,
        second.stats().load_ms
    );
}

#[test]
fn real_spawn_22081_and_item_classes_match_the_generation() {
    let path = Path::new(REAL_ROOT).join("gamedata/spawns/all.spawn");
    if !path.is_file() {
        eprintln!("skipping external fixture {}", path.display());
        return;
    }
    let items = ItemRegistry::load(Path::new(REAL_ROOT));
    let db = items.configs().unwrap();
    assert!(items.len() >= 1281);
    assert_eq!(items.get("bandage").unwrap().class, "II_FOOD");
    assert_eq!(items.get("animation_hit_wpn_knife").unwrap().class, "WP_KNIFE");
    assert_eq!(
        db.value_owner("animation_hit_wpn_knife", "class").as_deref(),
        Some("wpn_knife")
    );
    assert_eq!(
        db.value_owner("wpn_ak74_n", "hit_power").as_deref(),
        Some("default_weapon_params")
    );
    assert_eq!(
        items
            .get("wpn_ak74_n")
            .unwrap()
            .weapon
            .as_ref()
            .unwrap()
            .hit_power,
        Some(0.08)
    );
    assert_eq!(
        items.get("wpn_m79").unwrap().weapon.as_ref().unwrap().hit_power,
        Some(0.95)
    );
    let repeated = ItemRegistry::load(&Path::new(REAL_ROOT).join("gamedata"));
    assert_eq!(items.defs(), repeated.defs());
    for def in items.defs() {
        assert_eq!(
            def.class,
            db.class_of(&def.section).unwrap_or(""),
            "{}",
            def.section
        );
        if matches!(def.class.as_str(), "WP_SCOPE" | "WP_SILEN" | "WP_GLAUN") {
            assert!(def.weapon.is_none(), "{} is an attachment", def.section);
        }
        if let Some(stats) = &def.weapon {
            let ammo: Vec<_> = db
                .value(&def.section, "ammo_class")
                .unwrap_or_default()
                .split(',')
                .map(|s| s.trim().trim_matches('"').to_ascii_lowercase())
                .filter(|s| !s.is_empty())
                .collect();
            assert_eq!(stats.ammo_class, ammo, "{}", def.section);
        }
    }
    let t = std::time::Instant::now();
    let spawn = gwe_alife::spawn::SpawnFile::load_all_spawn_file(&path).unwrap();
    assert_eq!(spawn.objects.len(), 22_081);
    let classes = || {
        spawn
            .objects
            .iter()
            .map(|o| db.class_of(&o.section))
            .collect::<Vec<_>>()
    };
    let first = classes();
    assert!(first.iter().any(Option::is_some));
    assert_eq!(first, classes());
    eprintln!(
        "{} items, {} weapons, {} ammo in {:.1} ms, {} spawn records in {:?}",
        items.len(),
        items.stats().weapons,
        items.stats().ammo,
        items.stats().load_ms,
        first.len(),
        t.elapsed()
    );
}

#[test]
fn instance_trade_rejection_buyback_and_save_round_trip() {
    use gwe_items::{Inventory, TradeDb, TradeMarket, TraderDef};
    use gwe_save::{Reader, Writer};
    let (_tree, reg) = fixture_registry();
    let key = "wpn_ak_test";
    let mut db = TradeDb::empty();
    db.insert_trader(TraderDef::synthetic(
        "shop",
        [(key.to_string(), 0.5)].into(),
        [(key.to_string(), 1.0)].into(),
        Default::default(),
        0.3,
        1.0,
        1.0,
    ));
    let mut market = TradeMarket::new(db);
    let mut bag = Inventory::new();
    bag.add(key, 2);
    let a = bag.identify(key).unwrap();
    let b = bag.identify(key).unwrap();
    bag.wear(a, 2000);
    bag.wear(b, 9000);
    bag.set_money(5000);
    let sold = market.sell(&mut bag, &reg, "shop", key, 1).unwrap().total;
    assert!(sold > 0 && sold < 750);
    let before = bag.clone();
    assert!(market.sell(&mut bag, &reg, "shop", key, 1).is_err());
    assert_eq!(bag, before);
    let mut w = Writer::new();
    bag.write_instances(&mut w).unwrap();
    let mut loaded = Inventory::new();
    loaded.add(key, 1);
    loaded.set_money(bag.money());
    loaded.read_instances(&mut Reader::new(&w.into_vec())).unwrap();
    assert_eq!(loaded, bag);
    let mut w = Writer::new();
    market.write_campaign(&mut w).unwrap();
    let mut restored = TradeMarket::new(market.db().clone());
    restored.set_stock("shop", key, 1).unwrap();
    restored.read_campaign(&mut Reader::new(&w.into_vec())).unwrap();
    let paid = restored.buy(&mut loaded, &reg, "shop", key, 1).unwrap().total;
    assert!(paid > sold && paid < 1500);
    assert_eq!(
        loaded
            .instances()
            .map(|v| (v.id, v.condition))
            .collect::<Vec<_>>(),
        vec![(a, 8000), (b, 1000)]
    );
    assert_eq!(loaded.money(), 5000 + sold - paid);
}

#[test]
fn buyback_uses_selected_copy_even_with_matching_stock() {
    use gwe_items::{Inventory, TradeDb, TradeMarket, TraderDef};
    let (_tree, reg) = fixture_registry();
    let key = "wpn_ak_test";
    let mut db = TradeDb::empty();
    db.insert_trader(TraderDef::synthetic(
        "shop",
        [(key.to_string(), 0.5)].into(),
        [(key.to_string(), 1.0)].into(),
        Default::default(),
        0.3,
        1.0,
        1.0,
    ));
    let mut market = TradeMarket::new(db);
    let mut bag = Inventory::new();
    bag.add(key, 2);
    let first = bag.identify(key).unwrap();
    let second = bag.identify(key).unwrap();
    bag.wear(second, 1000);
    bag.set_money(5000);
    market.sell_instance(&mut bag, &reg, "shop", second).unwrap();
    market.sell_instance(&mut bag, &reg, "shop", first).unwrap();
    let before = bag.clone();
    assert!(market.buy_instance(&mut bag, &reg, "shop", second, 0.0).is_err());
    assert_eq!(bag, before);
    assert_eq!(market.buyback_items("shop").count(), 2);
    market.buy_instance(&mut bag, &reg, "shop", second, 50.0).unwrap();
    let restored = bag.instances().next().unwrap();
    assert_eq!((restored.id, restored.condition), (second, 9000));
    assert!(market.buy_instance(&mut bag, &reg, "shop", second, 50.0).is_err());
    assert_eq!(market.buyback_items("shop").next().unwrap().id, first);
}
