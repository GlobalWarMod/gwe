//! Gameplay handle sections (actor/inventory/equipment/trade/dialogs), items
//! and Lua hook pipeline tests.

use gwe_save::Reader;

use super::super::*;
use super::temp_root;

#[test]
fn gameplay_handle_sections_roundtrip() {
    use gwe_lua_api::{
        SharedActor, SharedDialogs, SharedEquipment, SharedInventory, SharedItems, SharedTrade,
    };
    // Inventory + actor.
    let inv = SharedInventory::empty();
    inv.add("medkit", 2);
    inv.add("bread", 3);
    inv.set_money(450);
    let actor = SharedActor::new(Default::default(), inv.clone());
    actor.set_hp(67.5);
    actor.set_stamina(55.0);
    actor.set_ammo(13);
    let mut w = Writer::new();
    inv.encode_state(&mut w).expect("encode inventory");
    let inv_bytes = w.into_vec();
    let mut w = Writer::new();
    actor.encode_state(&mut w);
    let actor_bytes = w.into_vec();
    let inv2 = SharedInventory::empty();
    inv2.decode_state(&mut Reader::new(&inv_bytes)).expect("inv");
    assert_eq!(
        inv2.list(),
        vec![("medkit".to_string(), 2), ("bread".to_string(), 3)]
    );
    assert_eq!(inv2.money(), 450);
    let actor2 = SharedActor::new(Default::default(), inv2.clone());
    actor2
        .decode_state(&mut Reader::new(&actor_bytes))
        .expect("actor");
    let snap = actor2.snapshot();
    assert_eq!(snap.hp, 67.5);
    assert_eq!(snap.stamina, 55.0);
    assert_eq!(snap.ammo, 13);
    assert_eq!(snap.money, 450);
    // Truncated payload rejected, live state untouched.
    assert!(inv2
        .decode_state(&mut Reader::new(&inv_bytes[..inv_bytes.len() - 2]))
        .is_err());
    assert_eq!(inv2.list().len(), 2);
    assert_eq!(inv2.money(), 450);
    // 1 + 4 + 2 + 4 + 3... a non-finite hp is rejected.
    let mut bad_actor = actor_bytes.clone();
    bad_actor[0..4].copy_from_slice(&f32::NAN.to_bits().to_le_bytes());
    let actor3 = SharedActor::new(Default::default(), SharedInventory::empty());
    assert!(actor3.decode_state(&mut Reader::new(&bad_actor)).is_err());

    // Equipment (empty database / empty state).
    let eq = SharedEquipment::empty();
    let mut w = Writer::new();
    eq.encode_state(&mut w);
    let eq_bytes = w.into_vec();
    let eq2 = SharedEquipment::empty();
    eq2.decode_state(&mut Reader::new(&eq_bytes)).expect("eq");
    assert!(eq2.equipped().is_empty());

    // Trade: synthetic trader with stock + explicit carry limit.
    let items = SharedItems::empty();
    let trade = SharedTrade::new(items.clone());
    let mut buy = std::collections::BTreeMap::new();
    buy.insert("bread".to_string(), 1.0f32);
    let mut goods = std::collections::BTreeMap::new();
    goods.insert("bread".to_string(), 3u32);
    let def = gwe_items::TraderDef::synthetic(
        "trader_test",
        buy,
        std::collections::BTreeMap::new(),
        goods,
        0.3,
        1.0,
        1.0,
    );
    assert!(trade.register_trader(def));
    trade.set_max_weight(60.0);
    let mut w = Writer::new();
    trade.encode_state(&mut w).expect("encode trade");
    let trade_bytes = w.into_vec();
    let trade2 = SharedTrade::new(items);
    trade2
        .decode_state(&mut Reader::new(&trade_bytes))
        .expect("trade");
    assert_eq!(trade2.trader_count(), 1);
    assert_eq!(trade2.stock("trader_test", "bread"), 3);
    assert_eq!(trade2.max_weight(), 60.0);
    assert!(trade2
        .decode_state(&mut Reader::new(&trade_bytes[..trade_bytes.len() - 3]))
        .is_err());

    // Dialogs: actor dialogue state (info portions, relation, faction).
    let dl = SharedDialogs::empty();
    dl.set_info("knows_a", true);
    dl.set_relation(4);
    dl.set_faction(Some("stalker"));
    let mut w = Writer::new();
    dl.encode_state(&mut w);
    let dl_bytes = w.into_vec();
    let dl2 = SharedDialogs::empty();
    dl2.decode_state(&mut Reader::new(&dl_bytes)).expect("dialogs");
    assert!(dl2.has_info("knows_a"));
    assert_eq!(dl2.relation(), 4);
    assert_eq!(dl2.faction().as_deref(), Some("stalker"));
    assert!(dl2
        .decode_state(&mut Reader::new(&dl_bytes[..dl_bytes.len() - 1]))
        .is_err());
}

#[test]
fn items_state_roundtrip_pickups_and_validation() {
    let registry = gwe_items::ItemRegistry::load(std::path::Path::new(r"Z:\no\such\root"));
    let world = vec![
        gwe_items::WorldItem {
            spawn_id: 10,
            section: "medkit".to_owned(),
            count: 1,
            position: [0.0, 0.5, -1.2],
            visual_index: Some(100),
            taken: false,
        },
        gwe_items::WorldItem {
            spawn_id: 11,
            section: "bread".to_owned(),
            count: 2,
            position: [3.0, 0.5, 4.0],
            visual_index: None,
            taken: false,
        },
    ];
    let mut app =
        crate::items_app::ItemsApp::from_parts(registry, world, &[(10, 100), (10, 101)]);
    let picked = app.selftest_pickup().expect("pickup");
    assert_eq!(picked.section, "medkit");
    let mut w = Writer::new();
    app.encode_state(&mut w);
    let bytes = w.into_vec();
    let registry2 = gwe_items::ItemRegistry::load(std::path::Path::new(r"Z:\no\such\root"));
    let mut app2 = crate::items_app::ItemsApp::from_parts(
        registry2,
        Vec::new(),
        &[(10, 100), (10, 101)],
    );
    app2.decode_state(&mut Reader::new(&bytes)).expect("items");
    assert_eq!(app2.total(), app.total());
    assert_eq!(app2.taken(), 1);
    assert_eq!(app2.world(), app.world());
    assert_eq!(app2.hidden_visuals(), app.hidden_visuals());
    let mut w2 = Writer::new();
    app2.encode_state(&mut w2);
    assert_eq!(w2.into_vec(), bytes, "encode(decode(x)) == x");
    // Truncated payload is rejected and leaves app2 untouched.
    let before = {
        let mut wb = Writer::new();
        app2.encode_state(&mut wb);
        wb.into_vec()
    };
    assert!(app2
        .decode_state(&mut Reader::new(&bytes[..bytes.len() - 4]))
        .is_err());
    let after = {
        let mut wa = Writer::new();
        app2.encode_state(&mut wa);
        wa.into_vec()
    };
    assert_eq!(before, after);
}

#[test]
fn lua_hooks_pipeline_collect_and_invoke_with_save_state() {
    let dir = temp_root("lua-hooks");
    let api = gwe_lua_api::LuaApi::open(&dir, gwe_lua_api::LuaApiConfig::new())
        .expect("open lua api");
    api.eval(
        r#"
state = { quest = 2, flag = true, name = "alpha" }
gwe.save.on_save(function(w)
    w:u32(3)
    w:table(state)
    w:string("hello")
    w:bool(true)
    gwe.save.write("raw_mod", function(rw) rw:u32(77) end)
end)
gwe.save.on_save(function(_w)
    error("boom in on_save")
end)
"#,
    )
    .expect("eval save hooks");
    let save = api.save();
    save.set_slot(Some("quick"));
    assert_eq!(save.slot().as_deref(), Some("quick"));
    let collection = save.collect_save_sections().expect("collect");
    assert_eq!(collection.hooks_called, 1, "the good on_save hook completed");
    assert_eq!(collection.failures.len(), 1, "the failing hook is reported");
    assert!(collection.failures[0].error.contains("boom"));
    let section = collection
        .to_section(&save.limits())
        .expect("lua section");
    assert_eq!(section.name, "Lua");
    let parsed = LuaSection::from_section(&section, &save.limits()).expect("parse");
    assert_eq!(parsed.block_count(), 2, "good hook block + raw_mod block");

    // A fresh VM with only an on_load hook receives the saved block.
    let api2 = gwe_lua_api::LuaApi::open(&dir, gwe_lua_api::LuaApiConfig::new())
        .expect("open lua api2");
    api2.eval(
        r#"
gwe.save.on_load(function(r)
    local version = r:u32()
    local state = r:table()
    local text = r:string()
    local flag = r:bool()
    gwe._loaded = { version = version, quest = state.quest, flag = state.flag, name = state.name, text = text, b = flag }
    local raw = gwe.save.read("raw_mod")
    gwe._loaded_raw = raw and #raw or -1
    gwe._is_loading = gwe.save.is_loading()
end)
"#,
    )
    .expect("eval load hook");
    let report = api2
        .save()
        .invoke_load_hooks(&parsed)
        .expect("invoke hooks");
    assert_eq!(report.hooks_called, 1);
    assert!(report.failures.is_empty(), "{:?}", report.failures);
    assert_eq!(
        api2.eval("gwe._loaded.quest").expect("quest"),
        gwe_lua_api::ScriptValue::Int(2)
    );
    assert_eq!(
        api2.eval("gwe._loaded.name").expect("name"),
        gwe_lua_api::ScriptValue::Str("alpha".to_owned())
    );
    assert_eq!(
        api2.eval("gwe._loaded.text").expect("text"),
        gwe_lua_api::ScriptValue::Str("hello".to_owned())
    );
    assert_eq!(
        api2.eval("gwe._loaded.version").expect("version"),
        gwe_lua_api::ScriptValue::Int(3)
    );
    assert_eq!(
        api2.eval("gwe._is_loading").expect("is_loading"),
        gwe_lua_api::ScriptValue::Bool(true)
    );
    let _ = std::fs::remove_dir_all(&dir);
}
