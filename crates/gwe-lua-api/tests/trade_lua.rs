//! `gwe.trade.*` and the equipment / upgrade bindings of `gwe.actor.*`
//! (wave 19A).

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use std::collections::BTreeMap;

use gwe_items::{Inventory, ItemRegistry, TraderDef};
use gwe_lua_api::{
    LuaApi, LuaApiConfig, SharedActor, SharedEquipment, SharedInventory, SharedItems, SharedTrade,
};

const ROOT: &str = r"D:\Games\GlobalWarRust";
static SEQ: AtomicU64 = AtomicU64::new(0);

fn have_root() -> bool {
    Path::new(ROOT).join("gamedata/configs").is_dir()
}

/// Minimal gamedata tree (scripts dir, no configs) so `LuaApi::open` works.
fn temp_root(tag: &str) -> PathBuf {
    let id = SEQ.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!(
        "gwe-lua-trade-{tag}-{}-{id}",
        std::process::id()
    ));
    std::fs::create_dir_all(dir.join("gamedata").join("scripts")).expect("mkdir");
    dir
}

fn eval_int(api: &LuaApi, source: &str) -> i64 {
    api.eval(source)
        .unwrap_or_else(|e| panic!("eval `{source}`: {e}"))
        .as_i64()
        .unwrap_or_else(|| panic!("eval `{source}` did not return an integer"))
}

fn eval_str(api: &LuaApi, source: &str) -> String {
    api.eval(source)
        .unwrap_or_else(|e| panic!("eval `{source}`: {e}"))
        .as_str()
        .unwrap_or_default()
        .to_owned()
}

/// Opens a Lua VM on a temp root with the real item registry and `money`
/// roubles in the shared inventory.
fn open_with_items(tag: &str, money: i64) -> LuaApi {
    let root = temp_root(tag);
    let items = SharedItems::new(ItemRegistry::load(Path::new(ROOT)));
    let inventory = SharedInventory::new(Inventory::new());
    inventory.set_money(money);
    let actor = SharedActor::new(Default::default(), inventory.clone());
    LuaApi::open(
        &root,
        LuaApiConfig::new()
            .with_items(items)
            .with_inventory(inventory.clone())
            .with_actor(actor),
    )
    .expect("open LuaApi")
}

/// Opens a Lua VM on the real game root: traders and outfits come from the
/// real configs.
fn open_real(tag: &str, money: i64) -> LuaApi {
    let items = SharedItems::new(ItemRegistry::load(Path::new(ROOT)));
    let inventory = SharedInventory::new(Inventory::new());
    inventory.set_money(money);
    let actor = SharedActor::new(Default::default(), inventory.clone());
    LuaApi::open(
        ROOT,
        LuaApiConfig::new()
            .with_vm_name(tag)
            .with_items(items)
            .with_inventory(inventory.clone())
            .with_actor(actor),
    )
    .expect("open LuaApi on the real root")
}

const REGISTER_DEMO: &str = r#"
gwe.trade.register_trader({
    id = "demo",
    buy = { bread = 0.5 },
    sell = { bread = 1.0, medkit = 1.0 },
    goods = { bread = 5, medkit = 1 },
})
"#;

#[test]
fn lua_register_list_buy_and_sell() {
    if !have_root() {
        eprintln!("skip: no test root {ROOT}");
        return;
    }
    let api = open_with_items("trade-basic", 1_000);
    assert!(eval_str(&api, REGISTER_DEMO).is_empty(), "register returns true");
    assert_eq!(
        eval_int(&api, "return #gwe.trade.list_traders()"),
        1,
        "one trader registered"
    );
    assert_eq!(
        eval_str(&api, "return gwe.trade.list_traders()[1]"),
        "demo"
    );
    // Unknown trader → nil (no error).
    assert!(api
        .eval(r#"return gwe.trade.trader("ghost") == nil"#)
        .expect("eval")
        .as_bool()
        .unwrap_or(false));

    // Trader view: assortment, prices, stock.
    assert_eq!(
        eval_int(&api, r#"local t = gwe.trade.trader("demo"); return #t.goods"#),
        2
    );
    assert_eq!(
        eval_int(&api, r#"local t = gwe.trade.trader("demo"); return t.goods[1].count"#),
        5
    );
    assert_eq!(
        eval_str(&api, r#"local t = gwe.trade.trader("demo"); return t.goods[1].section"#),
        "bread"
    );
    assert_eq!(
        eval_int(&api, r#"local t = gwe.trade.trader("demo"); return t.goods[1].price"#),
        165,
        "bread costs 165 roubles (factor 1.0, discount 1.0)"
    );
    assert_eq!(
        eval_int(&api, r#"local t = gwe.trade.trader("demo"); return t.goods[1].sell_price"#),
        82,
        "trader pays 165 * 0.5"
    );
    assert_eq!(
        eval_int(&api, r#"return gwe.trade.stock("demo", "bread")"#),
        5
    );

    // Price for a stack of two.
    assert_eq!(
        eval_int(&api, r#"local p = gwe.trade.price("demo", "bread", 2); return p.total"#),
        330
    );
    assert_eq!(
        eval_int(&api, r#"local p = gwe.trade.price("demo", "bread"); return p.unit"#),
        165,
        "count defaults to 1"
    );
    assert_eq!(
        eval_int(&api, r#"local p = gwe.trade.price("demo", "bread", 1, "sell"); return p.unit"#),
        82
    );

    // Buy two bread; money_changed is dispatched with the new balance.
    api.eval(
        r#"
_gwe_money_events = 0
_gwe_last_money = -1
gwe.events.on("money_changed", function(payload)
    _gwe_money_events = _gwe_money_events + 1
    _gwe_last_money = payload.money
end)
"#,
    )
    .expect("eval");
    assert_eq!(
        eval_int(&api, r#"local r = gwe.trade.buy("demo", "bread", 2); return r.total"#),
        330
    );
    assert_eq!(
        eval_int(&api, r#"return gwe.inventory.money()"#),
        670
    );
    assert_eq!(eval_int(&api, r#"return gwe.inventory.count("bread")"#), 2);
    assert_eq!(eval_int(&api, r#"return _gwe_money_events"#), 1);
    assert_eq!(eval_int(&api, r#"return _gwe_last_money"#), 670);
    assert_eq!(
        eval_int(&api, r#"return gwe.trade.stock("demo", "bread")"#),
        3
    );

    // Sell one back: money grows, stock grows, inventory shrinks.
    let before = eval_int(&api, "return gwe.inventory.money()");
    assert_eq!(
        eval_int(&api, r#"local r = gwe.trade.sell("demo", "bread", 1); return r.unit_price"#),
        82
    );
    assert_eq!(eval_int(&api, "return gwe.inventory.money()"), before + 82);
    assert_eq!(eval_int(&api, r#"return gwe.inventory.count("bread")"#), 1);
    assert_eq!(
        eval_int(&api, r#"return gwe.trade.stock("demo", "bread")"#),
        4
    );
    assert_eq!(eval_int(&api, r#"return _gwe_money_events"#), 2);
}

#[test]
fn lua_failed_trade_changes_nothing() {
    if !have_root() {
        eprintln!("skip: no test root {ROOT}");
        return;
    }
    let api = open_with_items("trade-fail", 1_000);
    api.eval(REGISTER_DEMO).expect("register trader");

    // Not enough money: buy something expensive with an empty wallet.
    api.eval(r#"gwe.inventory.set_money(0)"#).expect("money");
    let err = eval_str(
        &api,
        r#"
local res, err = gwe.trade.buy("demo", "bread", 1)
_gwe_err = err
return tostring(err)
"#,
    );
    assert!(err.contains("not enough money"), "err: {err}");
    assert!(api
        .eval(r#"return _gwe_err ~= nil and (gwe.trade.buy("demo", "bread", 1)) == nil"#)
        .expect("eval")
        .as_bool()
        .unwrap_or(false));
    assert_eq!(eval_int(&api, r#"return gwe.inventory.money()"#), 0);
    assert_eq!(eval_int(&api, r#"return gwe.inventory.count("bread")"#), 0);
    assert_eq!(
        eval_int(&api, r#"return gwe.trade.stock("demo", "bread")"#),
        5,
        "a failed buy does not touch the trader stock"
    );

    // Out of stock (only one medkit).
    api.eval(r#"gwe.inventory.set_money(1000000)"#).expect("money");
    let err = eval_str(&api, r#"local _, e = gwe.trade.buy("demo", "medkit", 5); return e"#);
    assert!(err.contains("has 1 of"), "err: {err}");
    assert_eq!(eval_int(&api, r#"return gwe.inventory.count("medkit")"#), 0);
    assert_eq!(
        eval_int(&api, r#"return gwe.trade.stock("demo", "medkit")"#),
        1
    );

    // Not traded at all.
    let err = eval_str(&api, r#"local _, e = gwe.trade.buy("demo", "wpn_pm_bas", 1); return e"#);
    assert!(err.contains("does not sell"), "err: {err}");
    let err = eval_str(&api, r#"local _, e = gwe.trade.sell("demo", "medkit", 1); return e"#);
    assert!(
        err.contains("not enough") || err.contains("does not buy"),
        "err: {err}"
    );

    // Sell more than held.
    let err = eval_str(&api, r#"local _, e = gwe.trade.sell("demo", "bread", 3); return e"#);
    assert!(err.contains("not enough"), "err: {err}");
    assert_eq!(eval_int(&api, r#"return gwe.inventory.count("bread")"#), 0);

    // Unknown trader / unknown item.
    let err = eval_str(&api, r#"local _, e = gwe.trade.buy("ghost", "bread", 1); return e"#);
    assert!(err.contains("unknown trader"), "err: {err}");
    let err = eval_str(&api, r#"local _, e = gwe.trade.buy("demo", "no_such_item", 1); return e"#);
    assert!(err.contains("unknown item"), "err: {err}");
    let err = eval_str(&api, r#"local _, e = gwe.trade.price("demo", "wpn_pm_bas"); return e"#);
    assert!(err.contains("does not sell"), "err: {err}");

    // Carry limit: one bread is 0.3 kg.
    api.eval(r#"gwe.trade.set_max_weight(0.1)"#).expect("limit");
    let err = eval_str(&api, r#"local _, e = gwe.trade.buy("demo", "bread", 1); return e"#);
    assert!(err.contains("too heavy"), "err: {err}");
    assert_eq!(eval_int(&api, r#"return gwe.inventory.count("bread")"#), 0);
    assert_eq!(
        eval_int(&api, r#"return gwe.trade.stock("demo", "bread")"#),
        5
    );
    api.eval(r#"gwe.trade.set_max_weight(50)"#).expect("limit");
    assert_eq!(
        eval_int(&api, r#"local r = gwe.trade.buy("demo", "bread", 1); return r and 1 or 0"#),
        1,
        "the same buy succeeds once the limit is restored"
    );

    // Argument validation raises a Lua error (gwe.input / gwe.logic style).
    assert!(api
        .eval(r#"return pcall(gwe.trade.buy, "demo", "bread", 0)"#)
        .expect("eval")
        .as_bool()
        .map(|ok| !ok)
        .unwrap_or(false));
    assert!(api
        .eval(r#"return pcall(gwe.trade.buy, "demo", "bread", 1.5)"#)
        .expect("eval")
        .as_bool()
        .map(|ok| !ok)
        .unwrap_or(false));
    assert!(api
        .eval(r#"return pcall(gwe.trade.price, "demo", 42)"#)
        .expect("eval")
        .as_bool()
        .map(|ok| !ok)
        .unwrap_or(false));
    assert!(api
        .eval(r#"return pcall(gwe.trade.price, "demo", "bread", 1, "both")"#)
        .expect("eval")
        .as_bool()
        .map(|ok| !ok)
        .unwrap_or(false));
    assert!(api
        .eval(r#"return pcall(gwe.trade.register_trader, { id = "" })"#)
        .expect("eval")
        .as_bool()
        .map(|ok| !ok)
        .unwrap_or(false));
    assert!(api
        .eval(r#"return pcall(gwe.trade.stock, "demo")"#)
        .expect("eval")
        .as_bool()
        .map(|ok| !ok)
        .unwrap_or(false));
}

#[test]
fn lua_real_traders_come_from_the_configs() {
    if !have_root() {
        eprintln!("skip: no test root {ROOT}");
        return;
    }
    let api = open_real("trade-real", 100_000);
    let count = eval_int(&api, "return #gwe.trade.list_traders()");
    eprintln!("lua: {count} real traders from the configs");
    assert!(count > 20, "traders: {count}");
    assert!(api
        .eval(
            r#"
for _, id in ipairs(gwe.trade.list_traders()) do
    if id == "trade_barman" then return true end
end
return false
"#
        )
        .expect("eval")
        .as_bool()
        .unwrap_or(false));
    // `trade_barman` sells bread (see the trade config tests).
    let trader = eval_str(&api, r#"local t = gwe.trade.trader("trade_barman"); return t.id"#);
    assert_eq!(trader, "trade_barman");
    assert_eq!(
        eval_int(
            &api,
            r#"local t = gwe.trade.trader("trade_barman"); return math.floor(t.condition_factor * 10 + 0.5)"#
        ),
        3,
        "buy_item_condition_factor = 0.3"
    );
    assert_eq!(
        eval_str(
            &api,
            r#"local t = gwe.trade.trader("trade_barman"); return tostring(t.discount_section)"#
        ),
        "discount_0"
    );
    let unit = eval_int(
        &api,
        r#"local p = gwe.trade.price("trade_barman", "bread"); return p.unit"#,
    );
    assert!(unit > 0, "bread price {unit}");
    let receipt = eval_int(
        &api,
        r#"local r, e = gwe.trade.buy("trade_barman", "bread", 1); if not r then return -1 end; return r.total"#,
    );
    assert_eq!(receipt, unit);
    assert_eq!(eval_int(&api, r#"return gwe.inventory.count("bread")"#), 1);
    assert!(eval_int(&api, "return gwe.inventory.money()") < 100_000);
    // The market is visible from Rust too.
    assert_eq!(api.trade().trader_count(), count as usize);
}

#[test]
fn lua_equipment_and_upgrades() {
    if !have_root() {
        eprintln!("skip: no test root {ROOT}");
        return;
    }
    let api = open_real("equip-real", 100_000);
    api.eval(
        r#"
_gwe_damaged = 0
_gwe_last_damage = 0
gwe.events.on("player_damaged", function(payload)
    _gwe_damaged = _gwe_damaged + 1
    _gwe_last_damage = payload.damage
end)
"#,
    )
    .expect("eval");

    // Nothing equipped: no armour, base carry limit, no weight.
    assert_eq!(eval_int(&api, r#"return gwe.actor.state().armor * 100"#), 0);
    assert_eq!(
        eval_int(&api, r#"return math.floor(gwe.actor.state().max_weight)"#),
        50
    );
    assert_eq!(eval_int(&api, r#"return #gwe.actor.equipped()"#), 0);
    assert_eq!(eval_int(&api, r#"return gwe.actor.state().weight * 10"#), 0);

    // Not held: equip is refused and nothing changes.
    let err = eval_str(&api, r#"local _, e = gwe.actor.equip("stalker_outfit"); return e"#);
    assert!(err.contains("not in the inventory"), "err: {err}");
    api.eval(r#"gwe.inventory.add("stalker_outfit", 1)"#).expect("add");
    // An item without a slot cannot be equipped.
    api.eval(r#"gwe.inventory.add("bread", 1)"#).expect("add");
    let err = eval_str(&api, r#"local _, e = gwe.actor.equip("bread"); return e"#);
    assert!(err.contains("has no slot"), "err: {err}");
    assert_eq!(eval_int(&api, r#"return gwe.inventory.count("bread")"#), 1);

    // Equip the outfit: it leaves the inventory and lands in slot 7.
    let slot = eval_int(
        &api,
        r#"local res = gwe.actor.equip("stalker_outfit"); return res.slot"#,
    );
    assert_eq!(slot, 7);
    assert_eq!(
        eval_str(&api, r#"local res, e = gwe.actor.unequip(7); return tostring(res and res.slot_name or e)"#),
        "outfit",
        "unequip(7) returns the slot name"
    );
    // Re-equip for the stats checks.
    api.eval(r#"gwe.actor.equip("stalker_outfit")"#).expect("equip");
    assert_eq!(eval_int(&api, r#"return gwe.inventory.count("stalker_outfit")"#), 0);
    assert_eq!(eval_int(&api, r#"return #gwe.actor.equipped()"#), 1);
    assert_eq!(
        eval_str(&api, r#"return gwe.actor.equipped()[1].item"#),
        "stalker_outfit"
    );
    assert_eq!(
        eval_str(&api, r#"return gwe.actor.equipped()[1].slot_name"#),
        "outfit"
    );

    // The Lua equipment calls drive the very `SharedEquipment` exposed by
    // `LuaApi::equipment()` (the same object, not a copy).
    let shared_equipped = api.equipment().equipped();
    assert_eq!(shared_equipped.len(), 1);
    assert_eq!(shared_equipped[0].section, "stalker_outfit");
    assert!(
        api.equipment().revision() > 0,
        "equip / unequip bump the shared revision"
    );

    // Stats: armour, protection, weight and the raised carry limit show up in
    // both `equipment_stats()` and `state()`.
    let armor = eval_int(&api, r#"return math.floor(gwe.actor.equipment_stats().armor * 1000)"#);
    assert!(armor > 0, "armor {armor}");
    assert_eq!(
        eval_int(&api, r#"return math.floor(gwe.actor.state().armor * 1000)"#),
        armor,
        "state() reports the same armor"
    );
    assert_eq!(
        eval_int(&api, r#"return math.floor(gwe.actor.state().max_weight)"#),
        50 + eval_int(&api, r#"return math.floor(gwe.actor.state().weight_bonus)"#),
        "max_weight = base 50 kg + outfit bonus"
    );
    // An outfit with a carry bonus raises the limit above the base 50 kg.
    let limit = eval_int(
        &api,
        r#"
gwe.actor.unequip(7)
local pick = nil
for _, section in ipairs(gwe.items.list()) do
    local def = gwe.items.get(section)
    if def and def.outfit and def.outfit.max_weight and def.outfit.max_weight > 0 then
        pick = section
        break
    end
end
if not pick then return -1 end
gwe.inventory.add(pick, 1)
if not gwe.actor.equip(pick) then return -2 end
local limit = math.floor(gwe.actor.state().max_weight)
gwe.actor.unequip(pick)
gwe.actor.equip("stalker_outfit")
return limit
"#
    );
    assert!(limit == -1 || limit > 50, "bonus outfit carry limit: {limit}");
    assert!(eval_int(&api, r#"return math.floor(gwe.actor.state().weight * 100)"#) > 0);
    // Protection is the equipped outfit's real config value, not a
    // tautology: `outfit_base` gives burn 0.0133 / shock 0.0533 and
    // `stalker_outfit` overrides hit_fraction_actor to 0.75, while
    // fire_wound_protection stays 0 (no such key in the GW configs).
    let outfit = gwe_items::EquipmentDb::load(Path::new(ROOT))
        .outfit("stalker_outfit")
        .expect("stalker_outfit in the GW configs")
        .clone();
    assert!(
        outfit.protection.burn > 0.0 && outfit.protection.shock > 0.0,
        "outfit_base protection values: {:?}",
        outfit.protection
    );
    assert!(
        (outfit.protection.hit_fraction_actor - 0.75).abs() < 1e-6,
        "hit_fraction_actor override: {}",
        outfit.protection.hit_fraction_actor
    );
    for (field, expected) in [
        ("burn", outfit.protection.burn),
        ("shock", outfit.protection.shock),
        ("fire_wound", outfit.protection.fire_wound),
        ("hit_fraction_actor", outfit.protection.hit_fraction_actor),
    ] {
        let lua = eval_int(
            &api,
            &format!(
                "return math.floor(gwe.actor.equipment_stats().protection.{field} * 1000000 + 0.5)"
            ),
        );
        let want = (f64::from(expected) * 1_000_000.0).round() as i64;
        assert_eq!(lua, want, "protection.{field} vs the config of stalker_outfit");
    }
    // The original actor fields are still there.
    assert_eq!(eval_int(&api, r#"return gwe.actor.state().hp"#), 100);
    assert_eq!(eval_int(&api, r#"return gwe.actor.state().max_hp"#), 100);
    assert_eq!(
        eval_int(&api, r#"return gwe.actor.state().money"#),
        eval_int(&api, "return gwe.inventory.money()")
    );

    // Upgrades: installable list, installation, price, refusal on repeat.
    let available = eval_int(&api, r#"return #gwe.actor.available_upgrades("stalker_outfit")"#);
    assert!(available > 0, "available upgrades: {available}");
    assert_eq!(
        eval_str(
            &api,
            r#"return gwe.actor.available_upgrades("stalker_outfit")[1].section"#
        ),
        "up_firsta_stalker_outfit"
    );
    let money_before = eval_int(&api, "return gwe.inventory.money()");
    let cost = eval_int(
        &api,
        r#"local r = gwe.actor.apply_upgrade("stalker_outfit", "up_firsta_stalker_outfit"); return r.cost"#,
    );
    assert!(cost > 0, "upgrade cost {cost}");
    assert_eq!(eval_int(&api, "return gwe.inventory.money()"), money_before - cost);
    assert_eq!(
        eval_int(&api, r#"return #gwe.actor.upgrades("stalker_outfit")"#),
        1
    );
    assert_eq!(
        eval_int(&api, r#"return gwe.actor.equipment_stats().upgrades_applied"#),
        1
    );
    assert_eq!(
        eval_int(&api, r#"return gwe.actor.state().upgrades_applied"#),
        1
    );
    let err = eval_str(
        &api,
        r#"local _, e = gwe.actor.apply_upgrade("stalker_outfit", "up_firsta_stalker_outfit"); return e"#,
    );
    assert!(err.contains("already installed"), "err: {err}");
    let err = eval_str(
        &api,
        r#"local _, e = gwe.actor.apply_upgrade("stalker_outfit", "no_such_upgrade"); return e"#,
    );
    assert!(err.contains("unknown upgrade"), "err: {err}");
    // The installed node disappears from the installable list.
    assert!(!api
        .eval(
            r#"
for _, up in ipairs(gwe.actor.available_upgrades("stalker_outfit")) do
    if up.section == "up_firsta_stalker_outfit" then return true end
end
return false
"#
        )
        .expect("eval")
        .as_bool()
        .unwrap_or(true));

    // Upgrade cost needs money.
    api.eval(r#"gwe.inventory.set_money(0)"#).expect("money");
    let err = eval_str(
        &api,
        r#"local _, e = gwe.actor.apply_upgrade("stalker_outfit", "__none__"); return e"#,
    );
    assert!(err.contains("unknown upgrade"), "err: {err}");

    // Unequip by section moves the outfit back into the inventory.
    api.eval(r#"gwe.inventory.set_money(1000)"#).expect("money");
    let section = eval_str(
        &api,
        r#"local res = gwe.actor.unequip("stalker_outfit"); return res.section"#,
    );
    assert_eq!(section, "stalker_outfit");
    assert_eq!(eval_int(&api, r#"return gwe.inventory.count("stalker_outfit")"#), 1);
    assert_eq!(eval_int(&api, r#"return #gwe.actor.equipped()"#), 0);
    let err = eval_str(&api, r#"local _, e = gwe.actor.unequip(7); return e"#);
    assert!(err.contains("empty"), "err: {err}");
    let err = eval_str(&api, r#"local _, e = gwe.actor.unequip("stalker_outfit"); return e"#);
    assert!(err.contains("not equipped"), "err: {err}");
    assert!(api
        .eval(r#"return pcall(gwe.actor.equip, 42)"#)
        .expect("eval")
        .as_bool()
        .map(|ok| !ok)
        .unwrap_or(false));
    assert!(api
        .eval(r#"return pcall(gwe.actor.unequip, true)"#)
        .expect("eval")
        .as_bool()
        .map(|ok| !ok)
        .unwrap_or(false));

    // `player_damaged` keeps firing through the existing actor mechanism.
    assert_eq!(eval_int(&api, r#"return gwe.actor.apply_damage(10).hp"#), 90);
    assert_eq!(eval_int(&api, r#"return _gwe_damaged"#), 1);
    assert_eq!(eval_int(&api, r#"return _gwe_last_damage"#), 10);
    assert_eq!(eval_int(&api, r#"return gwe.actor.state().hp"#), 90);
}

#[test]
fn lua_equipment_without_configs_is_empty_but_valid() {
    let root = temp_root("no-configs");
    let api = LuaApi::open(&root, LuaApiConfig::new()).expect("open LuaApi");
    assert_eq!(eval_int(&api, "return #gwe.trade.list_traders()"), 0);
    assert!(api
        .eval(r#"return gwe.trade.trader("demo") == nil"#)
        .expect("eval")
        .as_bool()
        .unwrap_or(false));
    let err = eval_str(
        &api,
        r#"local _, e = gwe.trade.buy("demo", "bread", 1); return e"#,
    );
    assert!(err.contains("unknown trader"), "err: {err}");
    assert_eq!(eval_int(&api, r#"return gwe.trade.max_weight()"#), 50);
    assert_eq!(eval_int(&api, r#"return #gwe.actor.equipped()"#), 0);
    assert_eq!(eval_int(&api, r#"return gwe.actor.state().armor * 100"#), 0);
    api.eval(r#"gwe.inventory.add("stalker_outfit", 1)"#).expect("add");
    let err = eval_str(&api, r#"local _, e = gwe.actor.equip("stalker_outfit"); return e"#);
    assert!(err.contains("has no slot"), "err: {err}");
    assert_eq!(eval_int(&api, r#"return #gwe.actor.available_upgrades("stalker_outfit")"#), 0);
}
#[test]
fn lua_open_loads_items_and_equipment_from_the_root_configs() {
    if !have_root() {
        eprintln!("skip: no test root {ROOT}");
        return;
    }
    // No `with_items` / `with_inventory`: `LuaApi::open` parses the configs of
    // the root, so `gwe.items.*`, `gwe.inventory.weight()` and the trade
    // prices work out of the box (this is what the headless runner does).
    let api = LuaApi::open(ROOT, LuaApiConfig::new()).expect("open LuaApi on the real root");
    let items = eval_int(&api, "return #gwe.items.list()");
    eprintln!("lua: {items} item definitions auto-loaded from the configs");
    assert!(items > 500, "items: {items}");
    assert_eq!(
        eval_str(&api, r#"return gwe.items.get("bread").kind"#),
        "item"
    );
    assert_eq!(
        eval_int(&api, "return gwe.trade.max_weight()"),
        50,
        "the carry limit does not depend on the item registry"
    );
    // A real trader can be quoted and used for a purchase.
    api.eval(r#"gwe.inventory.set_money(100000)"#).expect("money");
    let unit = eval_int(
        &api,
        r#"local p = gwe.trade.price("trade_barman", "bread"); return p.unit"#,
    );
    assert!(unit > 0, "unit price {unit}");
    let total = eval_int(
        &api,
        r#"local r, e = gwe.trade.buy("trade_barman", "bread", 2); if not r then return -1 end; return r.total"#,
    );
    assert_eq!(total, unit * 2);
    assert_eq!(eval_int(&api, r#"return gwe.inventory.count("bread")"#), 2);
    assert!(eval_int(&api, r#"return math.floor(gwe.inventory.weight() * 10 + 0.5)"#) > 0);
    // Outfits from the same configs are equippable.
    api.eval(r#"gwe.inventory.add("stalker_outfit", 1)"#).expect("add");
    assert_eq!(
        eval_int(&api, r#"local res = gwe.actor.equip("stalker_outfit"); return res.slot"#),
        7
    );
    assert!(eval_int(&api, r#"return gwe.actor.state().armor * 100"#) > 0);
}

// ---------------------------------------------------------------------------
// Review wave 19 fixes: host handles, non-finite factors, weight limit, lazy
// ---------------------------------------------------------------------------

#[test]
fn host_supplied_empty_trade_and_equipment_handles_are_respected() {
    if !have_root() {
        eprintln!("skip: no test root {ROOT}");
        return;
    }
    let items = SharedItems::new(ItemRegistry::load(Path::new(ROOT)));
    let inventory = SharedInventory::new(Inventory::new());
    let actor = SharedActor::new(Default::default(), inventory.clone());
    // Empty handles created by the host: they must NOT be replaced by the
    // config-loaded objects of the opened root.
    let trade = SharedTrade::new(items.clone());
    let equipment = SharedEquipment::empty();
    let api = LuaApi::open(
        ROOT,
        LuaApiConfig::new()
            .with_vm_name("host-handles")
            .with_items(items.clone())
            .with_inventory(inventory)
            .with_actor(actor)
            .with_trade(trade.clone())
            .with_equipment(equipment.clone()),
    )
    .expect("open LuaApi");
    // The root has real traders, but the host handle has none.
    assert_eq!(api.trade().trader_count(), 0);
    assert_eq!(eval_int(&api, "return #gwe.trade.list_traders()"), 0);
    // A trader registered from Rust after open is visible to Lua on the same
    // object (the documented `with_trade` contract).
    let mut sell = BTreeMap::new();
    sell.insert("bread".to_owned(), 1.0f32);
    let mut goods = BTreeMap::new();
    goods.insert("bread".to_owned(), 3u32);
    assert!(trade.register_trader(TraderDef::synthetic(
        "host",
        sell.clone(),
        sell,
        goods,
        0.3,
        1.0,
        1.0,
    )));
    assert_eq!(api.trade().trader_count(), 1);
    assert_eq!(eval_int(&api, "return #gwe.trade.list_traders()"), 1);
    assert_eq!(
        eval_str(&api, r#"return gwe.trade.list_traders()[1]"#),
        "host"
    );
    assert_eq!(eval_int(&api, r#"return gwe.trade.stock("host", "bread")"#), 3);
    // Equipment: the empty host handle knows no outfits, so `stalker_outfit`
    // has no slot even though the root configs define one.
    api.eval(r#"gwe.inventory.add("stalker_outfit", 1)"#)
        .expect("add");
    let err = eval_str(
        &api,
        r#"local _, e = gwe.actor.equip("stalker_outfit"); return e"#,
    );
    assert!(err.contains("has no slot"), "err: {err}");
    assert!(api.equipment().is_empty());
    assert_eq!(eval_int(&api, r#"return #gwe.actor.equipped()"#), 0);
    // The trait: the shared handle stays the one the host passed (no
    // config-loaded database sneaked in) — its revision did not move on the
    // refused Lua equip and the DB is still the empty host one.
    assert_eq!(equipment.revision(), 0, "no successful equip happened");
    assert!(equipment.equipped().is_empty());
}

#[test]
fn lua_register_trader_drops_infinite_and_nan_price_factors() {
    if !have_root() {
        eprintln!("skip: no test root {ROOT}");
        return;
    }
    let api = open_with_items("trade-nonfinite", 1_000_000);
    api.eval(
        r#"
local ok, err = gwe.trade.register_trader({
    id = "inf",
    buy = { bread = math.huge },
    sell = { bread = math.huge, medkit = 0.0 / 0.0 },
    goods = { bread = 5, medkit = 2 },
})
assert(ok, err)
"#,
    )
    .expect("eval");
    // The infinite/NaN factors are dropped: the trader sells nothing, the
    // item is not sold for a rouble.
    let err = eval_str(
        &api,
        r#"local _, e = gwe.trade.buy("inf", "bread", 1); return e"#,
    );
    assert!(err.contains("does not sell"), "err: {err}");
    // Selling is refused for the buy whitelist (the actor holds a medkit so
    // the failure is the whitelist, not the item count).
    api.eval(r#"gwe.inventory.add("medkit", 1)"#).expect("add");
    let err = eval_str(
        &api,
        r#"local _, e = gwe.trade.sell("inf", "medkit", 1); return e"#,
    );
    assert!(err.contains("does not buy"), "err: {err}");
    api.eval(r#"gwe.inventory.remove("medkit", 1)"#).expect("remove");
    assert_eq!(eval_int(&api, r#"return gwe.inventory.count("bread")"#), 0);
    assert_eq!(eval_int(&api, r#"return gwe.inventory.money()"#), 1_000_000);
    // The trader exists and still stocks the goods.
    assert_eq!(eval_int(&api, r#"return gwe.trade.stock("inf", "bread")"#), 5);
    // A finite factor on another trader is kept and priced normally.
    api.eval(
        r#"
assert(gwe.trade.register_trader({
    id = "finite",
    buy = { bread = 0.5 },
    sell = { bread = 1.0 },
    goods = { bread = 5 },
}))
"#,
    )
    .expect("eval");
    let unit = eval_int(
        &api,
        r#"local p = gwe.trade.price("finite", "bread"); return p.unit"#,
    );
    assert!(unit > 0 && unit < 1_000_000, "unit price {unit}");
}

#[test]
fn trade_weight_limit_follows_the_equipped_outfit() {
    if !have_root() {
        eprintln!("skip: no test root {ROOT}");
        return;
    }
    let api = open_real("trade-weight", 1_000_000);
    // No outfit: the base 50 kg limit is the same in trade and equipment.
    assert_eq!(eval_int(&api, r#"return math.floor(gwe.trade.max_weight())"#), 50);
    assert_eq!(
        eval_int(&api, r#"return math.floor(gwe.actor.state().max_weight)"#),
        50
    );
    // Equip an outfit with a carry bonus: the trade limit follows the
    // equipment stats (50 kg + bonus), no manual `set_max_weight` needed.
    let limit = eval_int(
        &api,
        r#"
local pick = nil
for _, section in ipairs(gwe.items.list()) do
    local def = gwe.items.get(section)
    if def and def.outfit and def.outfit.max_weight and def.outfit.max_weight > 0 then
        pick = section
        break
    end
end
if not pick then return -1 end
gwe.inventory.add(pick, 1)
if not gwe.actor.equip(pick) then return -2 end
return math.floor(gwe.trade.max_weight())
"#,
    );
    assert!(limit > 50, "equipped outfit carry limit: {limit}");
    assert_eq!(
        eval_int(&api, r#"return math.floor(gwe.actor.state().max_weight)"#),
        limit,
        "gwe.trade.max_weight() == gwe.actor.state().max_weight"
    );
    assert_eq!(
        eval_int(
            &api,
            r#"return math.floor(gwe.actor.equipment_stats().max_weight)"#
        ),
        limit
    );
    // Buying above the base 50 kg is allowed with the outfit equipped ...
    api.eval(
        r#"
gwe.trade.register_trader({
    id = "bulk",
    buy = { bread = 1.0 },
    sell = { bread = 1.0 },
    goods = { bread = 5000 },
})
"#,
    )
    .expect("trader");
    let bought = eval_int(
        &api,
        r#"
local w = gwe.items.get("bread").weight
local limit = gwe.trade.max_weight()
local worn = gwe.inventory.weight()
if worn <= 0 or math.abs(worn - gwe.actor.equipment_stats().weight) > 0.001 then return -5 end
local n = math.floor((limit - worn - 0.5) / w)
if n < 10 then return -1 end
local r, e = gwe.trade.buy("bulk", "bread", n)
if not r then return -2 end
if r.weight <= 50 then return -3 end
if r.weight > limit then return -4 end
if math.abs(r.weight - worn - n * w) > 0.001 then return -6 end
return n
"#,
    );
    assert!(bought > 0, "buy above the base 50 kg limit: {bought}");
    // ... an explicit override still wins over the equipment stats.
    api.eval(r#"gwe.trade.set_max_weight(5)"#).expect("override");
    assert_eq!(eval_int(&api, r#"return math.floor(gwe.trade.max_weight())"#), 5);
    let err = eval_str(
        &api,
        r#"local _, e = gwe.trade.buy("bulk", "bread", 1); return e"#,
    );
    assert!(err.contains("too heavy"), "err: {err}");
    // Restoring an explicit high limit allows the buy again.
    api.eval(r#"gwe.trade.set_max_weight(500)"#).expect("override");
    assert_eq!(eval_int(&api, r#"return math.floor(gwe.trade.max_weight())"#), 500);
    assert_eq!(
        eval_int(
            &api,
            r#"local r = gwe.trade.buy("bulk", "bread", 1); return r and 1 or 0"#
        ),
        1
    );
}

#[test]
fn open_defers_equipment_and_trade_configs_until_first_use() {
    if !have_root() {
        eprintln!("skip: no test root {ROOT}");
        return;
    }
    let items = SharedItems::new(ItemRegistry::load(Path::new(ROOT)));
    let inventory = SharedInventory::new(Inventory::new());
    let actor = SharedActor::new(Default::default(), inventory.clone());
    let t0 = std::time::Instant::now();
    let api = LuaApi::open(
        ROOT,
        LuaApiConfig::new()
            .with_vm_name("lazy-open")
            .with_items(items)
            .with_inventory(inventory)
            .with_actor(actor),
    )
    .expect("open LuaApi on the real root");
    let open_ms = t0.elapsed().as_secs_f64() * 1000.0;
    eprintln!("lua: LuaApi::open on the real root took {open_ms:.1} ms (items supplied by the host)");
    assert!(open_ms < 600.0, "open {open_ms:.1} ms");
    // Nothing is parsed at open time: both layers are still pending.
    assert!(
        format!("{:?}", api.trade()).contains("loaded: false"),
        "{:?}",
        api.trade()
    );
    assert!(
        format!("{:?}", api.equipment()).contains("loaded: false"),
        "{:?}",
        api.equipment()
    );
    // The first trade call parses the shared config database once.
    let count = eval_int(&api, "return #gwe.trade.list_traders()");
    assert!(count > 20, "traders: {count}");
    assert!(format!("{:?}", api.trade()).contains("loaded: true"));
    // The equipment layer reuses that same parse (and is loaded on its own
    // first use, independently of the trade layer).
    assert!(format!("{:?}", api.equipment()).contains("loaded: false"));
    let stats = api.equipment().stats(api.items());
    assert!((stats.max_weight - 50.0).abs() < 1e-4, "{}", stats.max_weight);
    assert!(format!("{:?}", api.equipment()).contains("loaded: true"));
}

#[test]
fn exact_copy_trade_by_opaque_id() {
    if !have_root() {
        return;
    }
    let api = open_with_items("trade-exact", 10000);
    eval_str(&api, REGISTER_DEMO);
    api.inventory().with_lock(|bag| {
        bag.add("bread", 2);
        let a = bag.identify("bread").unwrap();
        bag.identify("bread").unwrap();
        bag.wear(a, 1000);
    });
    assert_eq!(eval_int(&api, r#"
        local t = gwe.trade
        local items = t.instances()
        local a,b = items[1].id, items[2].id
        assert(type(b) == "string" and a ~= b)
        local pa = assert(t.price_instance("demo", a, "sell"))
        local pb = assert(t.price_instance("demo", b, "sell"))
        assert(pa.total <= pb.total and pa.id == a and #t.instances() == 2)
        assert(not t.price_instance("demo", b, "buy"))
        local sold = assert(t.sell_instance("demo", b))
        assert(sold.id == b and sold.total == pb.total)
        assert(t.instances()[1].id == a)
        assert(t.sell_instance("demo", a))
        assert(#t.instances("demo") == 2)
        assert(not t.buy_instance("other", b))
        local quote = assert(t.price_instance("demo", b, "buy"))
        assert(not t.price_instance("demo", b, "sell"))
        local bought = assert(t.buy_instance("demo", b))
        assert(bought.id == b and bought.total == quote.total)
        assert(not t.buy_instance("demo", b))
        assert(t.instances("demo")[1].id == a)
        assert(t.instances()[1].condition == 1)
        return #t.instances()
    "#), 1);
}
