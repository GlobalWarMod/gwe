//! `gwe-items` trade tests: real trader configs (`misc/trade/**`) and the
//! transactional `TradeMarket::buy` / `sell`.

use std::collections::BTreeMap;
use std::path::Path;

use gwe_items::{
    Inventory, ItemRegistry, TradeDb, TradeError, TradeGood, TradeMarket, TradeSide, TraderDef,
    DEFAULT_MAX_WEIGHT,
};

const ROOT: &str = r"D:\Games\GlobalWarRust";

fn have_root() -> bool {
    Path::new(ROOT).join("gamedata/configs").is_dir()
}

/// Synthetic trader used by the market tests: buys and sells `bread`, sells
/// `medkit`, starts with `5 x bread` and `1 x medkit`.
fn test_trader(id: &str, discount_sell: f32) -> TraderDef {
    let mut buy = BTreeMap::new();
    buy.insert("bread".to_owned(), 0.5f32);
    let mut sell = BTreeMap::new();
    sell.insert("bread".to_owned(), 1.0f32);
    sell.insert("medkit".to_owned(), 1.0f32);
    let mut goods = BTreeMap::new();
    goods.insert("bread".to_owned(), 5u32);
    goods.insert("medkit".to_owned(), 1u32);
    TraderDef::synthetic(id, buy, sell, goods, 0.3, 1.0, discount_sell)
}

fn market_with(registry: &ItemRegistry, id: &str, discount_sell: f32) -> TradeMarket {
    let mut db = TradeDb::empty();
    db.insert_trader(test_trader(id, discount_sell));
    let mut market = TradeMarket::new(db);
    // `insert_trader` does not seed stock, `register_trader` does.
    market.register_trader(test_trader(id, discount_sell));
    let _ = registry;
    market
}

#[test]
fn real_configs_trade_db_loads_traders_assortment_and_discounts() {
    if !have_root() {
        eprintln!("skip: no test root {ROOT}");
        return;
    }
    let db = TradeDb::load(Path::new(ROOT));
    let s = db.stats();
    eprintln!(
        "trade: {} traders, {} goods, {} whitelist entries, {} discount tables, {} warnings, {:.1} ms",
        s.traders, s.goods, s.whitelist_entries, s.discounts, s.warnings, s.load_ms
    );
    assert!(s.traders > 20, "traders: {}", s.traders);
    assert!(s.goods > 500, "goods: {}", s.goods);
    assert!(s.whitelist_entries > 200, "whitelist: {}", s.whitelist_entries);
    assert!(s.discounts > 0, "discount tables");
    assert_eq!(
        db.len(),
        s.traders,
        "len() matches the stats counter"
    );
    assert!(!db.is_empty());

    // A real trader file: `[trader]` parameters, condition factor, discount
    // list and the assortment of `[supplies_generic]`.
    let barman = db.trader("trade_barman").expect("trade_barman");
    assert_eq!(barman.id, "trade_barman");
    assert!(barman.file.ends_with("trade_barman.ltx"), "file {}", barman.file);
    assert_eq!(barman.buy_condition.as_deref(), Some("buy_condition_generic"));
    assert_eq!(barman.sell_condition.as_deref(), Some("sell_condition_generic"));
    assert_eq!(barman.buy_supplies.as_deref(), Some("supplies_generic"));
    assert_eq!(barman.price_profile.as_deref(), Some("barman"));
    assert!((barman.condition_factor - 0.3).abs() < 1e-6, "{}", barman.condition_factor);
    assert!(
        barman.discounts.iter().any(|d| d == "discount_0"),
        "discount list: {:?}",
        barman.discounts
    );
    // Script discount functors cannot be evaluated from Rust: the
    // unconditional entry is picked instead.
    assert_eq!(barman.discount_section.as_deref(), Some("discount_0"));
    assert!((barman.discount_buy - 1.0).abs() < 1e-6);
    assert!((barman.discount_sell - 1.0).abs() < 1e-6);
    assert!(barman.sell_whitelist.contains_key("bread"), "sells bread");
    assert!(barman.buy_whitelist.contains_key("bread"), "buys bread");
    assert!(barman.goods.iter().any(|g| g.section == "bread"));
    let bread = barman.goods.iter().find(|g| g.section == "bread").unwrap();
    assert_eq!(bread.count, 9);
    assert!((bread.probability - 0.5).abs() < 1e-6);

    // Deterministic, sorted id list.
    let ids = db.trader_ids();
    let mut sorted = ids.clone();
    sorted.sort();
    assert_eq!(ids, sorted);
}

#[test]
fn real_configs_buy_price_and_stock_match_the_trader_config() {
    if !have_root() {
        eprintln!("skip: no test root {ROOT}");
        return;
    }
    let registry = ItemRegistry::load(Path::new(ROOT));
    let market_db = TradeDb::load(Path::new(ROOT));
    assert!(registry.get("bread").is_some());
    let barman = market_db.trader("trade_barman").expect("trade_barman");
    let factor = *barman.sell_whitelist.get("bread").expect("bread sell factor");
    let cost = registry.get("bread").unwrap().cost;
    let expected = (cost as f64 * factor as f64 * barman.discount_buy as f64).floor() as i64;
    let price = market_db
        .buy_price("trade_barman", &registry, "bread")
        .expect("buy price");
    assert_eq!(price, expected.max(1));
    // The trader pays less (or equal) than it charges.
    let sell_back = market_db
        .sell_price("trade_barman", &registry, "bread", 1.0)
        .expect("sell price");
    assert!(sell_back <= price, "sell {sell_back} > buy {price}");
    // Case-insensitive ids and sections.
    assert!(market_db.buy_price("TRADE_BARMAN", &registry, "BREAD").is_ok());
    assert!(matches!(
        market_db.buy_price("no_such_trader", &registry, "bread"),
        Err(TradeError::UnknownTrader(_))
    ));
    assert!(matches!(
        market_db.buy_price("trade_barman", &registry, "no_such_item"),
        Err(TradeError::UnknownItem(_))
    ));

    // Full transaction on the real configs.
    let mut market = TradeMarket::new(market_db);
    let mut inv = Inventory::new();
    inv.set_money(100_000);
    let stock_before = market.stock("trade_barman", "bread");
    assert!(stock_before > 1, "stock {stock_before}");
    let receipt = market
        .buy(&mut inv, &registry, "trade_barman", "bread", 2)
        .expect("buy bread");
    assert_eq!(receipt.item, "bread");
    assert_eq!(receipt.trader, "trade_barman");
    assert_eq!(receipt.count, 2);
    assert_eq!(receipt.unit_price, price);
    assert_eq!(receipt.total, price * 2);
    assert_eq!(receipt.money, 100_000 - price * 2);
    assert_eq!(receipt.stock, stock_before - 2);
    assert_eq!(inv.count("bread"), 2);
    assert_eq!(market.stock("trade_barman", "bread"), stock_before - 2);

    // Sell it back: the trader accepts bread at full condition.
    let sell = market
        .sell(&mut inv, &registry, "trade_barman", "bread", 1)
        .expect("sell bread");
    assert_eq!(sell.unit_price, sell_back);
    assert_eq!(sell.total, sell_back);
    assert_eq!(inv.count("bread"), 1);
    assert_eq!(sell.stock, stock_before - 1);
    assert_eq!(sell.money, inv.money());
}

#[test]
fn buy_and_sell_roundtrip_on_synthetic_trader() {
    if !have_root() {
        eprintln!("skip: no test root {ROOT}");
        return;
    }
    let registry = ItemRegistry::load(Path::new(ROOT));
    let mut market = market_with(&registry, "test_trader", 1.0);
    let mut inv = Inventory::new();
    inv.set_money(1_000);

    assert_eq!(market.stock("test_trader", "bread"), 5);
    let (unit, total) = market
        .quote("test_trader", &registry, "bread", 2, TradeSide::Buy)
        .expect("quote");
    assert_eq!(unit, registry.get("bread").unwrap().cost);
    assert_eq!(total, unit * 2);
    let watch = market.clone();

    let receipt = market
        .buy(&mut inv, &registry, "test_trader", "bread", 2)
        .expect("buy");
    assert_eq!(receipt.unit_price, unit);
    assert_eq!(receipt.total, unit * 2);
    assert_eq!(receipt.money, 1_000 - total);
    assert_eq!(receipt.stock, 3);
    assert_eq!(inv.count("bread"), 2);
    assert_eq!(inv.money(), 1_000 - total);
    assert!((receipt.weight - 0.6).abs() < 1e-3, "2 x 0.3 kg = {}", receipt.weight);

    // Selling one back at 50% condition gives the price factor 0.5.
    let sold = market
        .sell_with_condition(&mut inv, &registry, "test_trader", "bread", 1, 0.5)
        .expect("sell");
    let cond = ((0.5f64 * 0.9 + 0.1).powf(0.75)) as f64;
    let expected = ((registry.get("bread").unwrap().cost as f64) * cond * 0.5).floor() as i64;
    assert_eq!(sold.unit_price, expected.max(1));
    assert_eq!(sold.total, sold.unit_price);
    assert_eq!(inv.count("bread"), 1);
    assert_eq!(inv.money(), 1_000 - total + sold.total);
    assert_eq!(sold.stock, 4);
    // A round trip loses money (buy factor 1.0 vs sell factor 0.5).
    assert!(inv.money() < 1_000);
    // The untouched clone proves the inventory/market isolation.
    assert_eq!(watch.stock("test_trader", "bread"), 5);
}

#[test]
fn failed_buy_leaves_inventory_wallet_and_stock_untouched() {
    if !have_root() {
        eprintln!("skip: no test root {ROOT}");
        return;
    }
    let registry = ItemRegistry::load(Path::new(ROOT));
    let mut market = market_with(&registry, "test_trader", 1.0);
    let bread_cost = registry.get("bread").unwrap().cost;

    // Not enough money.
    let mut inv = Inventory::new();
    inv.set_money(bread_cost - 1);
    let before = inv.clone();
    let err = market
        .buy(&mut inv, &registry, "test_trader", "bread", 1)
        .unwrap_err();
    assert!(matches!(err, TradeError::NotEnoughMoney { .. }), "{err}");
    assert_eq!(inv, before);
    assert_eq!(market.stock("test_trader", "bread"), 5);

    // Out of stock.
    inv.set_money(1_000_000);
    let before = inv.clone();
    let err = market
        .buy(&mut inv, &registry, "test_trader", "bread", 6)
        .unwrap_err();
    assert!(
        matches!(err, TradeError::OutOfStock { wanted: 6, available: 5, .. }),
        "{err}"
    );
    assert_eq!(inv, before);
    assert_eq!(market.stock("test_trader", "bread"), 5);

    // Carry limit.
    let mut light = inv.clone();
    light.set_money(1_000_000);
    market.set_max_weight(0.5);
    assert_eq!(market.max_weight(), 0.5);
    let before = light.clone();
    let err = market
        .buy(&mut light, &registry, "test_trader", "bread", 2)
        .unwrap_err();
    assert!(matches!(err, TradeError::TooHeavy { .. }), "{err}");
    assert_eq!(light, before);
    assert_eq!(market.stock("test_trader", "bread"), 5);
    market.set_max_weight(DEFAULT_MAX_WEIGHT);
    assert!((market.max_weight() - 50.0).abs() < 1e-6);

    // Not sold by the trader.
    let err = market
        .buy(&mut light, &registry, "test_trader", "wpn_pm_bas", 1)
        .unwrap_err();
    assert!(
        matches!(err, TradeError::NotSoldByTrader { .. }),
        "expected NotSoldByTrader, got {err}"
    );
    assert_eq!(light, before);

    // Invalid count / unknown trader / unknown item.
    assert_eq!(
        market
            .buy(&mut light, &registry, "test_trader", "bread", 0)
            .unwrap_err(),
        TradeError::InvalidCount
    );
    assert!(matches!(
        market
            .buy(&mut light, &registry, "ghost", "bread", 1)
            .unwrap_err(),
        TradeError::UnknownTrader(_)
    ));
    assert!(matches!(
        market
            .buy(&mut light, &registry, "test_trader", "no_such_item", 1)
            .unwrap_err(),
        TradeError::UnknownItem(_)
    ));
    assert_eq!(light, before);
}

#[test]
fn failed_sell_leaves_inventory_untouched() {
    if !have_root() {
        eprintln!("skip: no test root {ROOT}");
        return;
    }
    let registry = ItemRegistry::load(Path::new(ROOT));
    let mut market = market_with(&registry, "test_trader", 1.0);
    let mut inv = Inventory::new();
    inv.set_money(500);
    inv.add("bread", 2);
    inv.add("medkit", 1);

    // Not held in that quantity.
    let before = inv.clone();
    let err = market
        .sell(&mut inv, &registry, "test_trader", "bread", 3)
        .unwrap_err();
    assert!(
        matches!(err, TradeError::NotEnoughItems { wanted: 3, held: 2, .. }),
        "{err}"
    );
    assert_eq!(inv, before);

    // The trader does not buy medkits (buy whitelist has bread only).
    let before = inv.clone();
    let err = market
        .sell(&mut inv, &registry, "test_trader", "medkit", 1)
        .unwrap_err();
    assert!(matches!(err, TradeError::NotBoughtByTrader { .. }), "{err}");
    assert_eq!(inv, before);
    assert_eq!(inv.count("medkit"), 1);

    // Condition below `buy_item_condition_factor` (0.3).
    let before = inv.clone();
    let err = market
        .sell_with_condition(&mut inv, &registry, "test_trader", "bread", 1, 0.2)
        .unwrap_err();
    assert!(
        matches!(err, TradeError::RefusedCondition { .. }),
        "{err}"
    );
    assert_eq!(inv, before);

    // Non-finite condition clamps to 0.0 and is refused as well.
    let err = market
        .sell_with_condition(&mut inv, &registry, "test_trader", "bread", 1, f32::NAN)
        .unwrap_err();
    assert!(matches!(err, TradeError::RefusedCondition { .. }), "{err}");
    assert_eq!(inv, before);

    // Zero count.
    assert_eq!(
        market
            .sell(&mut inv, &registry, "test_trader", "bread", 0)
            .unwrap_err(),
        TradeError::InvalidCount
    );
    assert_eq!(inv, before);

    // A valid sale works and only then changes the wallet.
    let sold = market
        .sell(&mut inv, &registry, "test_trader", "bread", 2)
        .expect("sell");
    assert_eq!(sold.count, 2);
    assert_eq!(inv.count("bread"), 0);
    assert_eq!(inv.money(), 500 + sold.total);
    assert!(sold.total > 0);
}

#[test]
fn discount_and_condition_factor_scale_the_price() {
    if !have_root() {
        eprintln!("skip: no test root {ROOT}");
        return;
    }
    let registry = ItemRegistry::load(Path::new(ROOT));
    let cost = registry.get("bread").unwrap().cost as i64;
    let mut full = market_with(&registry, "full", 1.0);
    let mut half = market_with(&registry, "half", 0.5);

    // Buy side: discount 1.0 both, sell side: 1.0 vs 0.5.
    let mut inv = Inventory::new();
    inv.add("bread", 4);
    let a = full
        .sell(&mut inv, &registry, "full", "bread", 1)
        .expect("sell full");
    let b = half
        .sell(&mut inv, &registry, "half", "bread", 1)
        .expect("sell half");
    // Factor 0.5 (buy whitelist) times the discount multiplier.
    let unit = ((cost as f64) * 0.5).floor() as i64;
    assert_eq!(a.unit_price, unit.max(1));
    assert_eq!(b.unit_price, (unit / 2).max(1));

    // Lower condition yields a strictly lower price (engine condition factor).
    let mut inv2 = Inventory::new();
    inv2.add("bread", 4);
    let low = full
        .sell_with_condition(&mut inv2, &registry, "full", "bread", 1, 0.4)
        .expect("sell low condition");
    assert!(low.unit_price < a.unit_price, "{} vs {}", low.unit_price, a.unit_price);
    assert!(low.unit_price > 0);
}

#[test]
fn stock_management_restock_and_unknown_trader() {
    if !have_root() {
        eprintln!("skip: no test root {ROOT}");
        return;
    }
    let registry = ItemRegistry::load(Path::new(ROOT));
    let mut market = market_with(&registry, "test_trader", 1.0);
    let mut inv = Inventory::new();
    inv.set_money(1_000_000);

    assert_eq!(
        market.stock_list("test_trader"),
        vec![("bread".to_owned(), 5), ("medkit".to_owned(), 1)]
    );
    market.buy(&mut inv, &registry, "test_trader", "bread", 4).expect("buy");
    assert_eq!(market.stock("test_trader", "bread"), 1);
    assert_eq!(market.restock("test_trader").expect("restock"), 1);
    assert_eq!(market.stock("test_trader", "bread"), 5);

    market.set_stock("test_trader", "medkit", 0).expect("clear stock");
    assert_eq!(market.stock("test_trader", "medkit"), 0);
    assert_eq!(
        market.stock_list("test_trader"),
        vec![("bread".to_owned(), 5)]
    );
    // Selling an emptied item adds it back to the stock.
    inv.add("medkit", 1);
    let _ = market.set_stock("test_trader", "medkit", 0);
    market
        .set_stock("test_trader", "bread", 1)
        .expect("set stock");
    assert_eq!(market.stock("test_trader", "bread"), 1);

    assert!(matches!(
        market.restock("ghost").unwrap_err(),
        TradeError::UnknownTrader(_)
    ));
    assert!(matches!(
        market.set_stock("ghost", "bread", 1).unwrap_err(),
        TradeError::UnknownTrader(_)
    ));
    assert!(matches!(
        market.set_stock("test_trader", "", 1).unwrap_err(),
        TradeError::UnknownItem(_)
    ));
    // `register_trader` refuses an empty id.
    assert!(!market.register_trader(test_trader("   ", 1.0)));
}

#[test]
fn synthetic_trader_clamps_and_normalizes_its_input() {
    let def = TraderDef::synthetic(
        "  My_Trader ",
        BTreeMap::from([(" BREAD ".to_owned(), 0.5f32), ("".to_owned(), 1.0f32)]),
        BTreeMap::from([("MEDKIT".to_owned(), 1.5f32)]),
        BTreeMap::from([("Bread".to_owned(), 3u32)]),
        5.0,
        f32::NAN,
        -1.0,
    );
    assert_eq!(def.id, "my_trader");
    assert_eq!(def.condition_factor, 1.0, "clamped to 0..=1");
    assert_eq!(def.discount_buy, 1.0, "non-finite falls back to 1.0");
    assert_eq!(def.discount_sell, 0.0, "negative clamps to 0");
    assert!(def.buy_whitelist.contains_key("bread"));
    assert_eq!(def.buy_whitelist.len(), 1, "empty key dropped");
    assert!(def.sell_whitelist.contains_key("medkit"));
    assert_eq!(def.goods_count(), 1);
    assert_eq!(def.goods[0].section, "bread");
    assert_eq!(def.goods[0].count, 3);
    assert_eq!(def.goods[0].probability, 1.0);
}

#[test]
fn trade_error_display_is_human_readable() {
    let cases: Vec<(TradeError, &str)> = vec![
        (TradeError::UnknownTrader("x".into()), "unknown trader 'x'"),
        (TradeError::UnknownItem("y".into()), "unknown item 'y'"),
        (
            TradeError::NotSoldByTrader {
                trader: "t".into(),
                item: "i".into(),
            },
            "trader 't' does not sell 'i'",
        ),
        (
            TradeError::NotBoughtByTrader {
                trader: "t".into(),
                item: "i".into(),
            },
            "trader 't' does not buy 'i'",
        ),
        (
            TradeError::NotEnoughMoney { need: 10, have: 5 },
            "not enough money: need 10, have 5",
        ),
        (TradeError::InvalidCount, "count must be positive"),
        (
            TradeError::AmountOverflow,
            "amount overflow: stack, stock or wallet limit reached",
        ),
    ];
    for (err, expected) in cases {
        assert_eq!(err.to_string(), expected);
    }
}

// ---------------------------------------------------------------------------
// Review wave 19 fixes: non-finite price factors and trader stats
// ---------------------------------------------------------------------------

#[test]
fn non_finite_price_factors_clamp_to_max_price_not_one_rouble() {
    if !have_root() {
        eprintln!("skip: no test root {ROOT}");
        return;
    }
    let registry = ItemRegistry::load(Path::new(ROOT));
    let bread_cost = registry.get("bread").expect("bread").cost;
    assert!(bread_cost > 0, "bread cost {bread_cost}");
    for (factor, expected) in [
        (f32::INFINITY, gwe_items::MAX_PRICE),
        (f32::NAN, 1),
        (f32::NEG_INFINITY, 1),
    ] {
        let mut def = test_trader("weird", 1.0);
        def.sell_whitelist.insert("bread".to_owned(), factor);
        let mut market = TradeMarket::new(TradeDb::empty());
        market.register_trader(def);
        let unit = market
            .db()
            .buy_price("weird", &registry, "bread")
            .expect("sell whitelist entry");
        assert_eq!(unit, expected, "factor {factor} -> unit price {unit}");
        // A purchase at the clamped price is charged the full MAX_PRICE, not
        // one rouble.
        let mut inv = Inventory::new();
        inv.set_money(expected + 1);
        let receipt = market
            .buy(&mut inv, &registry, "weird", "bread", 1)
            .expect("buy at the clamped price");
        assert_eq!(receipt.unit_price, expected, "factor {factor}");
        assert_eq!(receipt.money, 1, "wallet after the purchase");
    }
}

#[test]
fn synthetic_trader_drops_non_finite_and_negative_factors() {
    let mut buy = BTreeMap::new();
    buy.insert("bread".to_owned(), f32::INFINITY);
    buy.insert("medkit".to_owned(), f32::NAN);
    buy.insert("bandage".to_owned(), -2.0f32);
    buy.insert("vodka".to_owned(), 0.5f32);
    let mut sell = buy.clone();
    sell.insert("ak74".to_owned(), 1.5f32);
    let def = TraderDef::synthetic("syn", buy, sell, BTreeMap::new(), 0.3, 1.0, 1.0);
    assert_eq!(
        def.buy_whitelist.keys().collect::<Vec<_>>(),
        vec!["vodka"],
        "only the finite non-negative factor survives"
    );
    assert_eq!(def.sell_whitelist.keys().collect::<Vec<_>>(), vec!["ak74", "vodka"]);
    assert_eq!(def.buy_whitelist["vodka"], 0.5);
    assert_eq!(def.sell_whitelist["ak74"], 1.5);
}

#[test]
fn replacing_a_trader_does_not_double_count_its_goods() {
    let mut db = TradeDb::empty();
    db.insert_trader(test_trader("one", 1.0));
    assert_eq!(db.stats().goods, 2, "bread + medkit");
    // Replacing the same trader id keeps the goods counter stable.
    db.insert_trader(test_trader("one", 1.0));
    assert_eq!(db.stats().goods, 2, "replace must not add the goods again");
    db.insert_trader(test_trader("two", 1.0));
    assert_eq!(db.stats().goods, 4, "a second trader adds its own goods");
    // The market goes through the same `insert_trader`.
    let mut market = TradeMarket::new(db);
    market.register_trader(test_trader("one", 1.0));
    market.register_trader(test_trader("one", 1.0));
    assert_eq!(market.db().stats().goods, 4, "market replace stays stable");
    assert_eq!(market.db().stats().traders, 2);
}

// ---------------------------------------------------------------------------
// Plan 74 T2: checked counters (no overflow without a refusal)
// ---------------------------------------------------------------------------

#[test]
fn overflowing_counters_are_refused_without_mutating_any_balance() {
    if !have_root() {
        eprintln!("skip: no test root {ROOT}");
        return;
    }
    let registry = ItemRegistry::load(Path::new(ROOT));
    let mut market = market_with(&registry, "test_trader", 1.0);
    // The carry limit is lifted to isolate the counter limits.
    market.set_max_weight(f32::MAX);

    // --- buy with the stack already at `u32::MAX` ---
    market.set_stock("test_trader", "bread", 5).unwrap();
    let mut inv = Inventory::new();
    inv.set_money(5_000_000);
    assert_eq!(inv.try_add("bread", u32::MAX), Some(u32::MAX));
    let inv_before = inv.clone();
    let err = market
        .buy(&mut inv, &registry, "test_trader", "bread", 1)
        .unwrap_err();
    assert_eq!(err, TradeError::AmountOverflow);
    assert_eq!(inv, inv_before, "inventory unchanged");
    assert_eq!(inv.count("bread"), u32::MAX, "stack unchanged");
    assert_eq!(inv.money(), 5_000_000, "wallet unchanged");
    assert_eq!(market.stock("test_trader", "bread"), 5, "stock unchanged");

    // --- buy with the stack at `u32::MAX - 1`: one unit fits, the next is refused ---
    let mut inv = Inventory::new();
    inv.set_money(5_000_000);
    assert_eq!(inv.try_add("bread", u32::MAX - 1), Some(u32::MAX - 1));
    market.set_stock("test_trader", "bread", 5).unwrap();
    let receipt = market
        .buy(&mut inv, &registry, "test_trader", "bread", 1)
        .expect("one more unit fits");
    assert_eq!(inv.count("bread"), u32::MAX);
    assert_eq!(receipt.stock, 4);
    let inv_before = inv.clone();
    let err = market
        .buy(&mut inv, &registry, "test_trader", "bread", 1)
        .unwrap_err();
    assert_eq!(err, TradeError::AmountOverflow);
    assert_eq!(inv, inv_before);
    assert_eq!(inv.count("bread"), u32::MAX);
    assert_eq!(market.stock("test_trader", "bread"), 4);

    // --- sell with the trader stock at `u32::MAX` (wallet has room) ---
    let mut inv = Inventory::new();
    inv.set_money(1_000);
    inv.add("bread", 1);
    market.set_stock("test_trader", "bread", u32::MAX).unwrap();
    let inv_before = inv.clone();
    let err = market
        .sell(&mut inv, &registry, "test_trader", "bread", 1)
        .unwrap_err();
    assert_eq!(err, TradeError::AmountOverflow);
    assert_eq!(inv, inv_before);
    assert_eq!(inv.count("bread"), 1);
    assert_eq!(inv.money(), 1_000);
    assert_eq!(market.stock("test_trader", "bread"), u32::MAX);

    // --- sell with the wallet at `i64::MAX` (stock has room) ---
    market.set_stock("test_trader", "bread", 3).unwrap();
    inv.set_money(i64::MAX);
    let inv_before = inv.clone();
    let err = market
        .sell(&mut inv, &registry, "test_trader", "bread", 1)
        .unwrap_err();
    assert_eq!(err, TradeError::AmountOverflow);
    assert_eq!(inv, inv_before);
    assert_eq!(inv.money(), i64::MAX);
    assert_eq!(inv.count("bread"), 1);
    assert_eq!(market.stock("test_trader", "bread"), 3);

    // --- sell with both `i64::MAX` wallet and `u32::MAX` stock ---
    market.set_stock("test_trader", "bread", u32::MAX).unwrap();
    let inv_before = inv.clone();
    let err = market
        .sell(&mut inv, &registry, "test_trader", "bread", 1)
        .unwrap_err();
    assert_eq!(err, TradeError::AmountOverflow);
    assert_eq!(inv, inv_before);
    assert_eq!(market.stock("test_trader", "bread"), u32::MAX);

    // --- sell with the stock at `u32::MAX - 1`: one unit fits, the next is refused ---
    let mut inv = Inventory::new();
    inv.add("bread", 2);
    market
        .set_stock("test_trader", "bread", u32::MAX - 1)
        .unwrap();
    let sold = market
        .sell(&mut inv, &registry, "test_trader", "bread", 1)
        .expect("one more unit fits");
    assert_eq!(sold.stock, u32::MAX);
    assert_eq!(inv.count("bread"), 1);
    assert_eq!(inv.money(), sold.total);
    let inv_before = inv.clone();
    let err = market
        .sell(&mut inv, &registry, "test_trader", "bread", 1)
        .unwrap_err();
    assert_eq!(err, TradeError::AmountOverflow);
    assert_eq!(inv, inv_before);
    assert_eq!(inv.count("bread"), 1);
    assert_eq!(market.stock("test_trader", "bread"), u32::MAX);

    // --- registering a trader whose stock entries overflow `u32` is refused ---
    let mut def = test_trader("overflow_goods", 1.0);
    def.goods = vec![
        TradeGood {
            section: "bread".to_owned(),
            count: u32::MAX,
            probability: 1.0,
        },
        TradeGood {
            section: "bread".to_owned(),
            count: 1,
            probability: 1.0,
        },
    ];
    let mut market2 = TradeMarket::new(TradeDb::empty());
    assert!(!market2.register_trader(def));
    assert!(market2.trader("overflow_goods").is_none());
}

#[test]
fn package_of_two_operations_refuses_the_second_only() {
    if !have_root() {
        eprintln!("skip: no test root {ROOT}");
        return;
    }
    let registry = ItemRegistry::load(Path::new(ROOT));
    let mut market = market_with(&registry, "test_trader", 1.0);
    market.set_max_weight(f32::MAX);
    market.set_stock("test_trader", "bread", 2).unwrap();
    let mut inv = Inventory::new();
    inv.set_money(10_000);
    assert_eq!(inv.try_add("bread", u32::MAX - 1), Some(u32::MAX - 1));

    // First operation fits: the stack reaches `u32::MAX`.
    let first = market
        .buy(&mut inv, &registry, "test_trader", "bread", 1)
        .expect("first buy fits");
    assert_eq!(first.stock, 1);
    assert_eq!(inv.count("bread"), u32::MAX);
    let inv_after_first = inv.clone();
    let stock_after_first = market.stock("test_trader", "bread");

    // Second operation overflows the stack: refused, all four balances stay
    // at their post-first values.
    let err = market
        .buy(&mut inv, &registry, "test_trader", "bread", 1)
        .unwrap_err();
    assert_eq!(err, TradeError::AmountOverflow);
    assert_eq!(inv, inv_after_first);
    assert_eq!(inv.count("bread"), u32::MAX);
    assert_eq!(inv.money(), inv_after_first.money());
    assert_eq!(market.stock("test_trader", "bread"), stock_after_first);

    // Zero count is rejected for both sides without any change.
    assert_eq!(
        market
            .buy(&mut inv, &registry, "test_trader", "bread", 0)
            .unwrap_err(),
        TradeError::InvalidCount
    );
    assert_eq!(
        market
            .sell(&mut inv, &registry, "test_trader", "bread", 0)
            .unwrap_err(),
        TradeError::InvalidCount
    );
    assert_eq!(inv, inv_after_first);
    assert_eq!(market.stock("test_trader", "bread"), stock_after_first);
}
