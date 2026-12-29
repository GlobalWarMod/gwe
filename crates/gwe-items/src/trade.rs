//! Trade model: trader configs (`trader.ltx`, `misc/trade/*`), prices, assortments
//! and transactional `buy` / `sell` between a trader and an [`Inventory`].
//!
//! # Data source
//!
//! [`TradeDb`] is built on top of [`gwe_configs::ConfigDb`] typed views:
//!
//! * [`gwe_configs::TradeDef`] — one trader per trade file (`[trader]` +
//!   `[supplies_*]` assortment, `buy_condition` / `sell_condition`,
//!   `buy_item_condition_factor`, `discounts`, `price_profile`);
//! * [`gwe_configs::TradeProfileDef`] — resolved `[buy_*]` / `[sell_*]`
//!   whitelists (`item = price_factor, probability`); an entry **without** a
//!   value is an explicit "no trade" mark (the engine disables such items), so
//!   only entries carrying a factor become the trader whitelist;
//! * [`gwe_configs::DiscountDef`] — `[discount_*]` (`buy` / `sell` multipliers).
//!
//! # Semantics (matching `xray-16/src/xrGame/trade2.cpp`)
//!
//! * `buy` in this module = the **actor buys from the trader**: the item must be
//!   in the trader's `sell_condition` whitelist (`[sell_*]` price factor) and
//!   in stock; the price is `cost * condition_factor * sell_factor *
//!   discount.buy`.
//! * `sell` in this module = the **actor sells to the trader**: the item must
//!   be in the trader's `buy_condition` whitelist (`[buy_*]` price factor),
//!   its condition must be at least `buy_item_condition_factor`; the price is
//!   `cost * condition_factor * buy_factor * discount.sell`.
//! * `condition_factor` is the engine formula
//!   `(condition * 0.9 + 0.1) ^ 0.75` (condition `1.0` yields `1.0`); prices
//!   are floored and clamped to `1..=1_000_000`.
//! * Script discount functors (`{= heavy_pockets_functor_5} discount_...`)
//!   cannot be evaluated from Rust: the unconditional entry of the `discounts`
//!   list (the one printed without a `{= ...}` prefix, usually `discount_0`) is
//!   used as the base discount.
//!
//! # Transactions
//!
//! [`TradeMarket::buy`] / [`TradeMarket::sell`] validate everything first
//! (trader, item, whitelist, stock, money, weight, item count) and only then
//! apply the whole change to a clone of the [`Inventory`] which replaces the
//! original on success. Any error leaves the inventory, the wallet and the
//! trader stock untouched.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::path::Path;
use std::time::Instant;

use gwe_configs::{ConfigDb, DiscountDef};

use crate::{Inventory, ItemRegistry};

/// Default carry limit in kg (the base STALKER actor limit; an outfit adds
/// `additional_inventory_weight2` to it via the equipment layer).
pub const DEFAULT_MAX_WEIGHT: f32 = 50.0;

/// Maximum price of a single item unit (engine clamp, `trade2.cpp:244`).
pub const MAX_PRICE: i64 = 1_000_000;

/// Maximum byte length (UTF-8) of one trade key (trader id, item section,
/// discount / condition section name): one limit for registration, stock
/// changes and both directions of the save payload (plan 74 S1).
pub const MAX_TRADE_KEY_BYTES: usize = 256;
/// Maximum number of traders in one market / save payload.
pub const MAX_TRADERS: usize = 4_096;
/// Maximum number of stock entries of one trader in one market / save
/// payload.
pub const MAX_STOCK_ENTRIES: usize = 65_536;
/// Maximum number of entries of a trader list (`goods`, a whitelist, the
/// discount list) in one definition / save payload.
pub const MAX_TRADER_LIST_ENTRIES: usize = 65_536;

/// Validates one trade key (trader id, item / stock / discount section
/// name): the string is kept as-is (never truncated), must not be empty
/// after trimming and must fit in [`MAX_TRADE_KEY_BYTES`] bytes (UTF-8, the
/// byte length the save reader accepts). `field` names the caller's field so
/// the refusal says where the bad key came from.
pub fn validate_trade_key(field: &str, value: &str) -> Result<(), String> {
    let len = value.len();
    if len > MAX_TRADE_KEY_BYTES {
        return Err(format!("{field} is {len} bytes (limit {MAX_TRADE_KEY_BYTES})"));
    }
    if value.trim().is_empty() {
        return Err(format!("{field} must not be empty"));
    }
    Ok(())
}

/// Validates a whole [`TraderDef`] against the trade limits the save writer
/// and reader enforce: key lengths and emptiness of the id, goods, whitelist
/// and discount sections, no duplicate normalized keys, entry counts and
/// finite non-negative factors (plan 74 S1). Every refusal names the field.
pub fn validate_trader_def(def: &TraderDef) -> Result<(), String> {
    validate_trade_key("trader id", &def.id)?;
    validate_bounded_str("file", &def.file)?;
    for (field, value) in [
        ("buy_condition", &def.buy_condition),
        ("sell_condition", &def.sell_condition),
        ("buy_supplies", &def.buy_supplies),
        ("price_profile", &def.price_profile),
        ("discount_section", &def.discount_section),
    ] {
        if let Some(text) = value {
            validate_bounded_str(field, text)?;
        }
    }
    validate_factor("condition_factor", def.condition_factor)?;
    validate_factor("discount_buy", def.discount_buy)?;
    validate_factor("discount_sell", def.discount_sell)?;
    if def.discounts.len() > MAX_TRADER_LIST_ENTRIES {
        return Err(format!(
            "discounts has {} entries (limit {MAX_TRADER_LIST_ENTRIES})",
            def.discounts.len()
        ));
    }
    for (index, discount) in def.discounts.iter().enumerate() {
        validate_trade_key(&format!("discounts[{index}]"), discount)?;
    }
    validate_factor_map("buy", &def.buy_whitelist)?;
    validate_factor_map("sell", &def.sell_whitelist)?;
    if def.goods.len() > MAX_TRADER_LIST_ENTRIES {
        return Err(format!(
            "goods has {} entries (limit {MAX_TRADER_LIST_ENTRIES})",
            def.goods.len()
        ));
    }
    let mut seen = BTreeSet::new();
    for (index, good) in def.goods.iter().enumerate() {
        validate_trade_key(&format!("goods[{index}]"), &good.section)?;
        if !good.probability.is_finite() {
            return Err(format!(
                "goods[{index}] probability {} is not finite",
                good.probability
            ));
        }
        let key = good.section.trim().to_ascii_lowercase();
        if !seen.insert(key.clone()) {
            return Err(format!("goods has a duplicate section '{key}'"));
        }
    }
    Ok(())
}

/// Length-only check of an optional / metadata string (`file`, condition
/// section names): an empty value is allowed, the save shows it as-is.
fn validate_bounded_str(field: &str, value: &str) -> Result<(), String> {
    let len = value.len();
    if len > MAX_TRADE_KEY_BYTES {
        return Err(format!("{field} is {len} bytes (limit {MAX_TRADE_KEY_BYTES})"));
    }
    Ok(())
}

/// Check of a multiplier / condition factor: the save reader rejects
/// non-finite and negative values.
fn validate_factor(field: &str, value: f32) -> Result<(), String> {
    if !value.is_finite() || value < 0.0 {
        return Err(format!(
            "{field} must be a finite non-negative number, got {value}"
        ));
    }
    Ok(())
}

fn validate_factor_map(field: &str, map: &BTreeMap<String, f32>) -> Result<(), String> {
    if map.len() > MAX_TRADER_LIST_ENTRIES {
        return Err(format!(
            "{field} has {} entries (limit {MAX_TRADER_LIST_ENTRIES})",
            map.len()
        ));
    }
    let mut seen = BTreeSet::new();
    for (section, factor) in map {
        validate_trade_key(field, section)?;
        let key = section.trim().to_ascii_lowercase();
        if !seen.insert(key.clone()) {
            return Err(format!("{field} has a duplicate section '{key}'"));
        }
        validate_factor(&format!("{field}.{section}"), *factor)?;
    }
    Ok(())
}

/// One entry of a trader's `[supplies_*]` assortment.
#[derive(Clone, Debug, PartialEq)]
pub struct TradeGood {
    /// Item section (lower-case).
    pub section: String,
    /// Number of items the trader receives per resupply (`count`).
    pub count: u32,
    /// Spawn probability (`probability`, `0..=1`; informational, the base
    /// model stocks the full `count` deterministically).
    pub probability: f32,
}

/// Typed trader definition (one trade file).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct TraderDef {
    /// Trade id — lower-case file stem (`trade_barman`, `trade_generic`, ...).
    pub id: String,
    /// Trade file relative to `configs/` (`misc/trade/trade_barman.ltx`).
    pub file: String,
    /// `buy_condition` section name (items the trader buys **from** the actor).
    pub buy_condition: Option<String>,
    /// `sell_condition` section name (items the trader sells **to** the actor).
    pub sell_condition: Option<String>,
    /// `buy_supplies` section name (the resupply assortment list).
    pub buy_supplies: Option<String>,
    /// `price_profile` value as written in the config (`barman`, `default`).
    pub price_profile: Option<String>,
    /// `buy_item_condition_factor` (minimum condition of items the trader
    /// accepts from the actor; `0.3` in the base configs).
    pub condition_factor: f32,
    /// Discount section names from the `discounts` list (functor prefixes
    /// stripped, lower-case).
    pub discounts: Vec<String>,
    /// The unconditional discount section picked from the list (first entry
    /// without a script functor, `discount_0` normally).
    pub discount_section: Option<String>,
    /// `buy` multiplier of the picked discount (`1.0` when absent).
    pub discount_buy: f32,
    /// `sell` multiplier of the picked discount (`1.0` when absent).
    pub discount_sell: f32,
    /// Items the trader buys from the actor: section -> price factor
    /// (first value of the `[buy_*]` entry, the engine "friendly" factor).
    pub buy_whitelist: BTreeMap<String, f32>,
    /// Items the trader sells to the actor: section -> price factor
    /// (first value of the `[sell_*]` entry).
    pub sell_whitelist: BTreeMap<String, f32>,
    /// Initial assortment (`[supplies_*]` entries).
    pub goods: Vec<TradeGood>,
}

impl TraderDef {
    /// Creates a synthetic trader definition from Lua-supplied tables (used by
    /// `gwe.trade.register_trader` and tests): `buy` / `sell` are
    /// `section -> price factor` maps, `goods` is `section -> count`.
    pub fn synthetic(
        id: &str,
        buy: BTreeMap<String, f32>,
        sell: BTreeMap<String, f32>,
        goods: BTreeMap<String, u32>,
        condition_factor: f32,
        discount_buy: f32,
        discount_sell: f32,
    ) -> Self {
        let goods = goods
            .into_iter()
            .map(|(section, count)| TradeGood {
                section: section.trim().to_ascii_lowercase(),
                count,
                probability: 1.0,
            })
            .filter(|good| !good.section.is_empty())
            .collect::<Vec<_>>();
        let lower = |map: BTreeMap<String, f32>| {
            map.into_iter()
                .map(|(k, v)| (k.trim().to_ascii_lowercase(), v))
                // Only finite non-negative price factors are kept: an
                // infinite/NaN factor would make the price overflow.
                .filter(|(k, v)| !k.is_empty() && v.is_finite() && *v >= 0.0)
                .collect::<BTreeMap<_, _>>()
        };
        Self {
            id: id.trim().to_ascii_lowercase(),
            file: String::new(),
            buy_condition: None,
            sell_condition: None,
            buy_supplies: None,
            price_profile: None,
            condition_factor: if condition_factor.is_finite() {
                condition_factor.clamp(0.0, 1.0)
            } else {
                0.3
            },
            discounts: Vec::new(),
            discount_section: None,
            discount_buy: if discount_buy.is_finite() {
                discount_buy.max(0.0)
            } else {
                1.0
            },
            discount_sell: if discount_sell.is_finite() {
                discount_sell.max(0.0)
            } else {
                1.0
            },
            buy_whitelist: lower(buy),
            sell_whitelist: lower(sell),
            goods,
        }
    }

    /// Number of goods in the initial assortment.
    pub fn goods_count(&self) -> usize {
        self.goods.len()
    }
}

/// Counters of [`TradeDb::load`] / [`TradeDb::from_config`].
#[derive(Clone, Debug, Default, PartialEq)]
pub struct TradeDbStats {
    /// Number of traders (`[trader]` sections) loaded.
    pub traders: usize,
    /// Total assortment entries (`[supplies_*]`).
    pub goods: usize,
    /// Total whitelist entries (`buy_*` + `sell_*` with a price factor).
    pub whitelist_entries: usize,
    /// Number of discount tables seen.
    pub discounts: usize,
    /// Warnings collected while building the trade database.
    pub warnings: usize,
    /// Load duration in milliseconds.
    pub load_ms: f64,
}

/// Trade database: trader definitions + discount tables built from the game
/// configs (`misc/trade/`, `trader.ltx`).
#[derive(Clone, Debug, Default)]
pub struct TradeDb {
    traders: BTreeMap<String, TraderDef>,
    discounts: BTreeMap<String, DiscountDef>,
    warnings: Vec<String>,
    stats: TradeDbStats,
}

impl TradeDb {
    /// Empty database.
    pub fn empty() -> Self {
        Self::default()
    }

    /// Loads the trade database from `root` (`<game>` or `gamedata/` or
    /// `configs/`) via [`ConfigDb::load`]. Never panics; config errors end up
    /// in [`TradeDb::warnings`].
    pub fn load(root: &Path) -> Self {
        let _z = gwe_profiler::zone!("items/load_trade");
        let t0 = Instant::now();
        let configs = ConfigDb::load(root);
        let mut db = Self::from_config(&configs);
        for err in configs.errors() {
            push_warning(&mut db.warnings, format!("configs: {err}"));
        }
        db.stats.warnings = db.warnings.len();
        db.stats.load_ms = t0.elapsed().as_secs_f64() * 1000.0;
        db
    }

    /// Builds the trade database from an already loaded [`ConfigDb`].
    pub fn from_config(configs: &ConfigDb) -> Self {
        let mut db = Self {
            discounts: configs.discounts().clone(),
            ..Self::default()
        };
        for (id, def) in configs.trades() {
            let trader_id = def.section.to_ascii_lowercase();
            let buy_whitelist = resolve_whitelist(configs, def.buy_condition.as_deref());
            let sell_whitelist = resolve_whitelist(configs, def.sell_condition.as_deref());
            let (discount_section, discount_buy, discount_sell) =
                pick_discount(configs, def.discounts_raw.as_deref());
            let mut goods: Vec<TradeGood> = def
                .entries
                .iter()
                .map(|e| TradeGood {
                    section: e.item.to_ascii_lowercase(),
                    count: e.count.unwrap_or(0.0).max(0.0).round() as u32,
                    probability: e.probability.unwrap_or(1.0),
                })
                .collect();
            goods.sort_by(|a, b| a.section.cmp(&b.section));
            goods.dedup_by(|a, b| a.section == b.section);
            if def.section != trader_id {
                push_warning(
                    &mut db.warnings,
                    format!("[{id}]: trader section mismatch ({})", def.section),
                );
            }
            db.stats.goods += goods.len();
            db.stats.whitelist_entries += buy_whitelist.len() + sell_whitelist.len();
            let trader = TraderDef {
                id: trader_id.clone(),
                file: def.file.clone(),
                buy_condition: def.buy_condition.clone(),
                sell_condition: def.sell_condition.clone(),
                buy_supplies: def.buy_supplies.clone(),
                price_profile: def.price_profile.clone(),
                condition_factor: def
                    .buy_item_condition_factor
                    .filter(|v| v.is_finite())
                    .unwrap_or(0.3)
                    .clamp(0.0, 1.0),
                discounts: def.discounts.clone(),
                discount_section,
                discount_buy,
                discount_sell,
                buy_whitelist,
                sell_whitelist,
                goods,
            };
            db.traders.insert(trader_id, trader);
        }
        db.stats.traders = db.traders.len();
        db.stats.discounts = db.discounts.len();
        db.stats.warnings = db.warnings.len();
        db
    }

    /// Number of traders.
    pub fn len(&self) -> usize {
        self.traders.len()
    }

    /// Whether the database has no traders.
    pub fn is_empty(&self) -> bool {
        self.traders.is_empty()
    }

    /// Trader ids, sorted (deterministic order).
    pub fn trader_ids(&self) -> Vec<&str> {
        self.traders.keys().map(String::as_str).collect()
    }

    /// Trader definition by id (case-insensitive).
    pub fn trader(&self, id: &str) -> Option<&TraderDef> {
        self.traders.get(&id.trim().to_ascii_lowercase())
    }

    /// All trader definitions (sorted by id).
    pub fn traders(&self) -> &BTreeMap<String, TraderDef> {
        &self.traders
    }

    /// Registers or replaces a trader definition (synthetic/Lua traders).
    pub fn insert_trader(&mut self, def: TraderDef) {
        let id = def.id.trim().to_ascii_lowercase();
        if id.is_empty() {
            return;
        }
        // Replacing an existing trader must not double-count its assortment
        // in `stats.goods`: drop the old entry's goods first.
        if let Some(old) = self.traders.get(&id) {
            self.stats.goods = self.stats.goods.saturating_sub(old.goods.len());
        }
        self.stats.goods += def.goods.len();
        self.traders.insert(id, def);
        self.stats.traders = self.traders.len();
    }

    /// Discount tables (`misc/trade/profiles/discounts.ltx`).
    pub fn discounts(&self) -> &BTreeMap<String, DiscountDef> {
        &self.discounts
    }

    /// Warnings collected while loading.
    pub fn warnings(&self) -> &[String] {
        &self.warnings
    }

    /// Load counters.
    pub fn stats(&self) -> &TradeDbStats {
        &self.stats
    }

    /// Unit price the actor pays when buying `section` from `trader_id`
    /// (condition `1.0`), or `Err` when the trader does not sell the item.
    pub fn buy_price(
        &self,
        trader_id: &str,
        registry: &ItemRegistry,
        section: &str,
    ) -> Result<i64, TradeError> {
        let trader = self
            .trader(trader_id)
            .ok_or_else(|| TradeError::UnknownTrader(trader_id.to_owned()))?;
        let def = registry
            .get(section)
            .ok_or_else(|| TradeError::UnknownItem(section.to_owned()))?;
        let factor = *trader
            .sell_whitelist
            .get(&def.section)
            .ok_or_else(|| TradeError::NotSoldByTrader {
                trader: trader.id.clone(),
                item: def.section.clone(),
            })?;
        Ok(unit_price(def.cost, factor, trader.discount_buy, 1.0))
    }

    /// Unit price the trader pays when the actor sells `section` to
    /// `trader_id` at `condition` (`0..=1`), or `Err`.
    pub fn sell_price(
        &self,
        trader_id: &str,
        registry: &ItemRegistry,
        section: &str,
        condition: f32,
    ) -> Result<i64, TradeError> {
        let trader = self
            .trader(trader_id)
            .ok_or_else(|| TradeError::UnknownTrader(trader_id.to_owned()))?;
        let def = registry
            .get(section)
            .ok_or_else(|| TradeError::UnknownItem(section.to_owned()))?;
        let factor =
            *trader
                .buy_whitelist
                .get(&def.section)
                .ok_or_else(|| TradeError::NotBoughtByTrader {
                    trader: trader.id.clone(),
                    item: def.section.clone(),
                })?;
        Ok(unit_price(def.cost, factor, trader.discount_sell, condition))
    }
}

/// Trade operation side.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TradeSide {
    /// The actor buys from the trader.
    Buy,
    /// The actor sells to the trader.
    Sell,
}

/// Successful trade transaction receipt.
#[derive(Clone, Debug, PartialEq)]
pub struct TradeReceipt {
    /// Trader id.
    pub trader: String,
    /// Item section.
    pub item: String,
    /// Number of items transferred.
    pub count: u32,
    /// Price of one item in roubles.
    pub unit_price: i64,
    /// Total price (`unit_price * count`).
    pub total: i64,
    /// Wallet balance after the transaction.
    pub money: i64,
    /// Trader stock of the item after the transaction.
    pub stock: u32,
    /// Inventory weight after the transaction (kg, against the registry).
    pub weight: f32,
}

/// Trade failure reason; a failed operation changes nothing.
#[derive(Clone, Debug, PartialEq)]
pub enum TradeError {
    /// Trader id is not registered.
    UnknownTrader(String),
    /// Item section is not in the item registry.
    UnknownItem(String),
    /// The trader does not sell this item (`sell_condition` whitelist).
    NotSoldByTrader {
        /// Trader id.
        trader: String,
        /// Item section.
        item: String,
    },
    /// The trader does not buy this item (`buy_condition` whitelist).
    NotBoughtByTrader {
        /// Trader id.
        trader: String,
        /// Item section.
        item: String,
    },
    /// The trader has fewer items in stock than requested.
    OutOfStock {
        /// Trader id.
        trader: String,
        /// Item section.
        item: String,
        /// Requested count.
        wanted: u32,
        /// Available stock.
        available: u32,
    },
    /// The actor holds fewer items than requested.
    NotEnoughItems {
        /// Item section.
        item: String,
        /// Requested count.
        wanted: u32,
        /// Held count.
        held: u32,
    },
    /// The wallet does not cover the total price.
    NotEnoughMoney {
        /// Price of the transaction.
        need: i64,
        /// Current wallet balance.
        have: i64,
    },
    /// The purchase would exceed the carry limit.
    TooHeavy {
        /// Resulting weight in kg.
        weight: f32,
        /// Carry limit in kg.
        max_weight: f32,
    },
    /// The item condition is below the trader's `buy_item_condition_factor`.
    RefusedCondition {
        /// Item condition (`0..=1`).
        condition: f32,
        /// Minimum accepted condition.
        min_condition: f32,
    },
    /// The operation would overflow a counter (item stack, trader stock or
    /// wallet balance). Everything is left untouched.
    AmountOverflow,
    /// Count must be a positive integer.
    InvalidCount,
    /// A key, list or table violates the trade state limits (key length,
    /// entry counts, duplicate normalized key); the message names the field.
    InvalidState(String),
}

impl fmt::Display for TradeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::UnknownTrader(id) => write!(f, "unknown trader '{id}'"),
            Self::UnknownItem(item) => write!(f, "unknown item '{item}'"),
            Self::NotSoldByTrader { trader, item } => {
                write!(f, "trader '{trader}' does not sell '{item}'")
            }
            Self::NotBoughtByTrader { trader, item } => {
                write!(f, "trader '{trader}' does not buy '{item}'")
            }
            Self::OutOfStock {
                trader,
                item,
                wanted,
                available,
            } => write!(
                f,
                "trader '{trader}' has {available} of '{item}', wanted {wanted}"
            ),
            Self::NotEnoughItems { item, wanted, held } => {
                write!(f, "not enough '{item}': have {held}, wanted {wanted}")
            }
            Self::NotEnoughMoney { need, have } => {
                write!(f, "not enough money: need {need}, have {have}")
            }
            Self::TooHeavy { weight, max_weight } => {
                write!(f, "too heavy: {weight:.1} kg > {max_weight:.1} kg")
            }
            Self::RefusedCondition {
                condition,
                min_condition,
            } => write!(
                f,
                "item condition {condition:.2} is below the accepted {min_condition:.2}"
            ),
            Self::InvalidCount => write!(f, "count must be positive"),
            Self::InvalidState(reason) => write!(f, "invalid trade state: {reason}"),
            Self::AmountOverflow => {
                write!(f, "amount overflow: stack, stock or wallet limit reached")
            }
        }
    }
}

impl std::error::Error for TradeError {}

/// Live trade state: a [`TradeDb`] plus per-trader stock and the actor's carry
/// limit.
///
/// The inventory/wallet is passed explicitly to [`TradeMarket::buy`] /
/// [`TradeMarket::sell`] so the market never owns actor state; the Lua layer
/// shares it through `SharedInventory`.
#[derive(Clone, Debug)]
pub struct TradeMarket {
    db: TradeDb,
    stock: BTreeMap<String, BTreeMap<String, u32>>,
    max_weight: f32,
    deliveries: BTreeMap<String, u64>,
    buyback: BTreeMap<u64, (String, u64, crate::ItemInstance)>,
}

impl Default for TradeMarket {
    fn default() -> Self {
        Self::new(TradeDb::empty())
    }
}

impl TradeMarket {
    /// Builds a market from `db`; each trader starts with the stock of its
    /// `[supplies_*]` assortment (`count` per entry).
    pub fn new(db: TradeDb) -> Self {
        let mut stock = BTreeMap::new();
        for (id, trader) in &db.traders {
            let mut goods = BTreeMap::new();
            for good in &trader.goods {
                if delivered(id, good, 0) {
                    goods.insert(good.section.clone(), good.count);
                }
            }
            stock.insert(id.clone(), goods);
        }
        Self {
            db,
            stock,
            max_weight: DEFAULT_MAX_WEIGHT,
            deliveries: BTreeMap::new(),
            buyback: BTreeMap::new(),
        }
    }

    /// Trade database.
    pub fn db(&self) -> &TradeDb {
        &self.db
    }

    /// Carry limit in kg.
    pub fn max_weight(&self) -> f32 {
        self.max_weight
    }

    /// Sets the carry limit in kg (clamped to `>= 0`, non-finite ignored).
    pub fn set_max_weight(&mut self, max_weight: f32) {
        if max_weight.is_finite() {
            self.max_weight = max_weight.max(0.0);
        }
    }

    /// Trader ids, sorted.
    pub fn trader_ids(&self) -> Vec<&str> {
        self.db.trader_ids()
    }

    /// Trader definition by id.
    pub fn trader(&self, id: &str) -> Option<&TraderDef> {
        self.db.trader(id)
    }

    /// Registers a synthetic trader (replaces an existing one with the same
    /// id) and seeds its stock from `def.goods`.
    ///
    /// Plan 74 S1: the definition is validated before any mutation (key
    /// lengths / emptiness, duplicate normalized keys, entry counts, finite
    /// non-negative factors) and the trader count is bounded by
    /// [`MAX_TRADERS`]; an invalid definition leaves the market unchanged and
    /// returns `false`.
    pub fn register_trader(&mut self, def: TraderDef) -> bool {
        let id = def.id.trim().to_ascii_lowercase();
        if id.is_empty() || self.buyback.values().any(|(owner, _, _)| owner == &id) {
            return false;
        }
        if let Err(err) = validate_trader_def(&def) {
            log::warn!(target: "items", "trade: trader '{id}' refused: {err}");
            return false;
        }
        if !self.db.traders.contains_key(&id) && self.db.traders.len() >= MAX_TRADERS {
            log::warn!(
                target: "items",
                "trade: trader '{id}' refused: the trader limit of {MAX_TRADERS} is reached"
            );
            return false;
        }
        let mut goods = BTreeMap::new();
        for good in &def.goods {
            if !delivered(&id, good, 0) {
                continue;
            }
            let slot = goods.entry(good.section.clone()).or_insert(0u32);
            let Some(sum) = slot.checked_add(good.count) else {
                return false;
            };
            *slot = sum;
        }
        if let Some(old) = self.stock.remove(&id) {
            log::debug!(
                target: "items",
                "trade: trader '{id}' replaced ({} old stock entries)",
                old.len()
            );
        }
        self.stock.insert(id, goods);
        self.db.insert_trader(def);
        true
    }

    /// Replaces **every** trader definition and its stock in one atomic step
    /// (plan 74 S2): the whole `traders` list is validated first (definitions,
    /// unique normalized ids, stock keys and limits, no duplicate normalized
    /// stock sections) and the live table is only swapped when every entry
    /// passed. On `Err` the market is unchanged. The discount tables of the
    /// current database are kept; a saved stock list becomes the complete
    /// stock of its trader (entries absent from the list are gone).
    pub fn replace_traders(
        &mut self,
        traders: Vec<(TraderDef, Vec<(String, u32)>)>,
    ) -> Result<(), TradeError> {
        if traders.len() > MAX_TRADERS {
            return Err(TradeError::InvalidState(format!(
                "{} traders exceed the limit of {MAX_TRADERS}",
                traders.len()
            )));
        }
        let mut db = TradeDb {
            traders: BTreeMap::new(),
            discounts: self.db.discounts.clone(),
            warnings: Vec::new(),
            stats: TradeDbStats {
                discounts: self.db.discounts.len(),
                load_ms: self.db.stats.load_ms,
                ..TradeDbStats::default()
            },
        };
        let mut stock: BTreeMap<String, BTreeMap<String, u32>> = BTreeMap::new();
        let mut seen_ids: BTreeSet<String> = BTreeSet::new();
        let mut whitelist_entries = 0usize;
        for (def, entries) in traders {
            validate_trader_def(&def).map_err(TradeError::InvalidState)?;
            let id = def.id.trim().to_ascii_lowercase();
            if !seen_ids.insert(id.clone()) {
                return Err(TradeError::InvalidState(format!("duplicate trader id '{id}'")));
            }
            if entries.len() > MAX_STOCK_ENTRIES {
                return Err(TradeError::InvalidState(format!(
                    "trader '{id}' stock has {} entries (limit {MAX_STOCK_ENTRIES})",
                    entries.len()
                )));
            }
            let mut goods = BTreeMap::new();
            for (section, count) in entries {
                validate_trade_key("trader stock item", &section)
                    .map_err(|e| TradeError::InvalidState(format!("trader '{id}': {e}")))?;
                let key = section.trim().to_ascii_lowercase();
                if goods.insert(key.clone(), count).is_some() {
                    return Err(TradeError::InvalidState(format!(
                        "trader '{id}' has a duplicate stock section '{key}'"
                    )));
                }
            }
            whitelist_entries += def.buy_whitelist.len() + def.sell_whitelist.len();
            db.insert_trader(def);
            stock.insert(id, goods);
        }
        db.stats.whitelist_entries = whitelist_entries;
        db.stats.traders = db.traders.len();
        self.db = db;
        self.stock = stock;
        self.deliveries.clear();
        self.buyback.clear();
        Ok(())
    }

    /// Current stock of `section` at `trader_id` (`0` when absent).
    pub fn stock(&self, trader_id: &str, section: &str) -> u32 {
        let id = trader_id.trim().to_ascii_lowercase();
        let key = section.trim().to_ascii_lowercase();
        self.stock
            .get(&id)
            .and_then(|goods| goods.get(&key))
            .copied()
            .unwrap_or(0)
    }

    /// Full stock list of a trader, sorted by section.
    pub fn stock_list(&self, trader_id: &str) -> Vec<(String, u32)> {
        let id = trader_id.trim().to_ascii_lowercase();
        self.stock
            .get(&id)
            .map(|goods| goods.iter().map(|(k, v)| (k.clone(), *v)).collect())
            .unwrap_or_default()
    }

    /// Refills the trader stock from its `[supplies_*]` assortment counts
    /// (max of current stock and assortment count) and returns the number of
    /// entries refilled.
    pub fn restock(&mut self, trader_id: &str) -> Result<usize, TradeError> {
        let id = trader_id.trim().to_ascii_lowercase();
        let trader = self
            .db
            .traders
            .get(&id)
            .ok_or_else(|| TradeError::UnknownTrader(trader_id.to_owned()))?;
        let batch = self.deliveries.entry(id.clone()).or_default();
        *batch = batch.checked_add(1).ok_or(TradeError::AmountOverflow)?;
        let goods = self.stock.entry(id.clone()).or_default();
        self.buyback.retain(|_, (owner, expiry, v)| {
            if *owner == id && *expiry <= *batch {
                if let Some(n) = goods.get_mut(&v.section) {
                    *n = n.saturating_sub(1);
                }
                false
            } else {
                true
            }
        });
        let mut reserved = BTreeMap::new();
        for (owner, _, v) in self.buyback.values() {
            if *owner == id {
                *reserved.entry(v.section.as_str()).or_insert(0u32) += 1;
            }
        }
        let mut refilled = 0usize;
        for good in &trader.goods {
            if !delivered(&id, good, *batch) {
                continue;
            }
            let target = good
                .count
                .saturating_add(reserved.get(good.section.as_str()).copied().unwrap_or(0));
            let slot = goods.entry(good.section.clone()).or_insert(0);
            if *slot < target {
                *slot = target;
                refilled += 1;
            }
        }
        Ok(refilled)
    }

    /// Sets the stock of one item directly (`0` removes it from the list);
    /// returns `Err` for an unknown trader, an invalid / over-long section key
    /// or when the trader stock would exceed [`MAX_STOCK_ENTRIES`]. A refusal
    /// changes nothing (plan 74 S1).
    pub fn set_stock(&mut self, trader_id: &str, section: &str, count: u32) -> Result<(), TradeError> {
        let id = trader_id.trim().to_ascii_lowercase();
        if !self.db.traders.contains_key(&id) {
            return Err(TradeError::UnknownTrader(trader_id.to_owned()));
        }
        if let Err(err) = validate_trade_key("trader stock item", section) {
            log::warn!(target: "items", "trade: trader '{id}' stock refused: {err}");
            return Err(TradeError::UnknownItem(section.to_owned()));
        }
        let key = section.trim().to_ascii_lowercase();
        if self
            .buyback
            .values()
            .filter(|(owner, _, v)| owner == &id && v.section == key)
            .count()
            > count as usize
        {
            return Err(TradeError::InvalidState("reserved buyback stock".into()));
        }
        let goods = self.stock.entry(id).or_default();
        if count == 0 {
            goods.remove(&key);
            return Ok(());
        }
        if !goods.contains_key(&key) && goods.len() >= MAX_STOCK_ENTRIES {
            return Err(TradeError::InvalidState(format!(
                "trader stock has {} entries (limit {MAX_STOCK_ENTRIES})",
                goods.len()
            )));
        }
        goods.insert(key, count);
        Ok(())
    }

    /// Total price of `count` items for `side` at condition `1.0`
    /// (`unit_price * count`), or `Err` when the trader does not trade it.
    pub fn quote(
        &self,
        trader_id: &str,
        registry: &ItemRegistry,
        section: &str,
        count: u32,
        side: TradeSide,
    ) -> Result<(i64, i64), TradeError> {
        if count == 0 {
            return Err(TradeError::InvalidCount);
        }
        let unit = match side {
            TradeSide::Buy => self.db.buy_price(trader_id, registry, section)?,
            TradeSide::Sell => self.db.sell_price(trader_id, registry, section, 1.0)?,
        };
        let total = unit
            .checked_mul(i64::from(count))
            .ok_or(TradeError::AmountOverflow)?;
        Ok((unit, total))
    }

    /// Price one specific copy without changing stock, money or ownership.
    /// The transaction still checks wallet, capacity and availability at commit.
    pub fn quote_instance(
        &self,
        inventory: &Inventory,
        registry: &ItemRegistry,
        trader_id: &str,
        id: u64,
        side: TradeSide,
    ) -> Result<(String, i64), TradeError> {
        let key = trader_id.trim().to_ascii_lowercase();
        let trader = self.db.traders.get(&key)
            .ok_or_else(|| TradeError::UnknownTrader(key.clone()))?;
        let item = match side {
            TradeSide::Buy => self.buyback.get(&id)
                .filter(|(owner, _, _)| owner == &key)
                .map(|(_, _, v)| v)
                .ok_or_else(|| TradeError::InvalidState("unknown buyback item".into()))?,
            TradeSide::Sell => inventory.instances.get(&id)
                .filter(|v| v.slot.is_none())
                .ok_or_else(|| TradeError::InvalidState("item not in bag".into()))?,
        };
        let section = &item.section;
        let condition = f32::from(item.condition) / 10000.0;
        let (factor, discount) = match side {
            TradeSide::Buy => (
                *trader.sell_whitelist.get(section).ok_or_else(|| TradeError::NotSoldByTrader {
                    trader: key, item: section.clone(),
                })?,
                trader.discount_buy,
            ),
            TradeSide::Sell => {
                let factor = *trader.buy_whitelist.get(section)
                    .ok_or_else(|| TradeError::NotBoughtByTrader {
                        trader: key, item: section.clone(),
                    })?;
                if condition < trader.condition_factor {
                    return Err(TradeError::RefusedCondition {
                        condition, min_condition: trader.condition_factor,
                    });
                }
                (factor, trader.discount_sell)
            }
        };
        Ok((section.clone(), unit_price(item.cost(registry)?, factor, discount, condition)))
    }

    /// Actor buys `count` items of `section` from `trader_id`.
    ///
    /// Checks (in this order): trader, count, item definition, sell
    /// whitelist, trader stock, wallet, carry weight. On success the item is
    /// added to `inventory`, `total` roubles are spent and the stock is
    /// reduced; on any error `inventory`, the wallet and the stock are left
    /// exactly as they were.
    pub fn buy(
        &mut self,
        inventory: &mut Inventory,
        registry: &ItemRegistry,
        trader_id: &str,
        section: &str,
        count: u32,
    ) -> Result<TradeReceipt, TradeError> {
        let max_weight = self.max_weight;
        self.buy_with_limit(inventory, registry, trader_id, section, count, max_weight)
    }

    /// Same as [`TradeMarket::buy`] with an explicit carry limit in kg.
    ///
    /// The Lua layer passes `50 kg + outfit bonus` from the equipment stats
    /// here (unless the host overrode `gwe.trade.set_max_weight`), so the
    /// trade weight limit matches `gwe.actor.state().max_weight`.
    pub fn buy_with_limit(
        &mut self,
        inventory: &mut Inventory,
        registry: &ItemRegistry,
        trader_id: &str,
        section: &str,
        count: u32,
        max_weight: f32,
    ) -> Result<TradeReceipt, TradeError> {
        self.buy_selected(inventory, registry, trader_id, section, count, max_weight, None)
    }

    /// The trader owns these specific items until they are bought back or expire.
    pub fn buyback_items(&self, trader_id: &str) -> impl Iterator<Item = &crate::ItemInstance> {
        let trader = trader_id.trim().to_ascii_lowercase();
        self.buyback.values().filter_map(move |(owner, _, item)| {
            (owner == &trader).then_some(item)
        })
    }

    /// Buy the exact copy chosen by the actor. Never substitute ordinary stock.
    pub fn buy_instance(
        &mut self,
        inventory: &mut Inventory,
        registry: &ItemRegistry,
        trader_id: &str,
        id: u64,
        max_weight: f32,
    ) -> Result<TradeReceipt, TradeError> {
        let section = self.buyback.get(&id)
            .filter(|(owner, _, _)| owner.eq_ignore_ascii_case(trader_id.trim()))
            .ok_or_else(|| TradeError::InvalidState("unknown buyback item".into()))?
            .2.section.clone();
        self.buy_selected(inventory, registry, trader_id, &section, 1, max_weight, Some(id))
    }

    #[allow(clippy::too_many_arguments)]
    fn buy_selected(
        &mut self,
        inventory: &mut Inventory,
        registry: &ItemRegistry,
        trader_id: &str,
        section: &str,
        count: u32,
        max_weight: f32,
        selected: Option<u64>,
    ) -> Result<TradeReceipt, TradeError> {
        let max_weight = if max_weight.is_finite() {
            max_weight.max(0.0)
        } else {
            DEFAULT_MAX_WEIGHT
        };
        if count == 0 {
            return Err(TradeError::InvalidCount);
        }
        let trader_id = trader_id.trim().to_ascii_lowercase();
        let trader = self
            .db
            .traders
            .get(&trader_id)
            .ok_or_else(|| TradeError::UnknownTrader(trader_id.clone()))?
            .clone();
        let item = registry
            .get(section)
            .ok_or_else(|| TradeError::UnknownItem(section.to_owned()))?;
        let item_section = item.section.clone();
        let factor =
            *trader
                .sell_whitelist
                .get(&item_section)
                .ok_or_else(|| TradeError::NotSoldByTrader {
                    trader: trader_id.clone(),
                    item: item_section.clone(),
                })?;
        let available = self.stock(&trader_id, &item_section);
        if available < count {
            return Err(TradeError::OutOfStock {
                trader: trader_id.clone(),
                item: item_section,
                wanted: count,
                available,
            });
        }
        let reserved = match selected {
            Some(id) => Some(self.buyback.get(&id)
                .ok_or_else(|| TradeError::InvalidState("unknown buyback item".into()))?.2.clone()),
            None => self.buyback_items(&trader_id).find(|v| v.section == item_section).cloned(),
        };
        let (cost, condition, extra) = if let Some(v) = &reserved {
            if count != 1 || inventory.instances.contains_key(&v.id) || inventory.instances.len() >= 65536 {
                return Err(TradeError::InvalidState(
                    "buy back individual items separately".into(),
                ));
            }
            (
                v.cost(registry)?,
                f32::from(v.condition) / 10000.0,
                v.extra_weight(registry),
            )
        } else {
            (item.cost, 1.0, 0.0)
        };
        let unit_price = unit_price(cost, factor, trader.discount_buy, condition);
        let total = unit_price
            .checked_mul(i64::from(count))
            .ok_or(TradeError::AmountOverflow)?;
        if inventory.money() < total {
            return Err(TradeError::NotEnoughMoney {
                need: total,
                have: inventory.money(),
            });
        }
        let weight_after = inventory.total_weight(registry) + item.weight.max(0.0) * count as f32 + extra;
        if weight_after > max_weight + 1e-4 {
            return Err(TradeError::TooHeavy {
                weight: weight_after,
                max_weight,
            });
        }
        // The resulting stack must fit in `u32` (checked before any change).
        if inventory.count(&item_section).checked_add(count).is_none() {
            return Err(TradeError::AmountOverflow);
        }
        // Transaction: apply on a clone, commit only when every step holds.
        let mut next = inventory.clone();
        if !next.spend_money(total) {
            return Err(TradeError::NotEnoughMoney {
                need: total,
                have: inventory.money(),
            });
        }
        if next.try_add(&item_section, count).is_none() {
            return Err(TradeError::AmountOverflow);
        }
        let new_stock = available - count;
        if let Some(v) = reserved {
            self.buyback.remove(&v.id);
            next.serial = next.serial.max(v.id);
            next.instances.insert(v.id, v);
        }
        if let Some(goods) = self.stock.get_mut(&trader_id) {
            if new_stock == 0 {
                goods.remove(&item_section);
            } else {
                goods.insert(item_section.clone(), new_stock);
            }
        }
        let money = next.money();
        let weight = next.total_weight(registry);
        *inventory = next;
        Ok(TradeReceipt {
            trader: trader_id,
            item: item_section,
            count,
            unit_price,
            total,
            money,
            stock: new_stock,
            weight,
        })
    }

    /// Actor sells `count` items of `section` to `trader_id` (condition `1.0`).
    ///
    /// Checks (in this order): trader, count, item definition, held count,
    /// buy whitelist, item condition (`buy_item_condition_factor`). On success
    /// the items are removed from `inventory`, `total` roubles are added and
    /// the trader stock grows; on any error nothing changes.
    pub fn sell(
        &mut self,
        inventory: &mut Inventory,
        registry: &ItemRegistry,
        trader_id: &str,
        section: &str,
        count: u32,
    ) -> Result<TradeReceipt, TradeError> {
        self.sell_with_condition(inventory, registry, trader_id, section, count, 1.0)
    }

    /// Same as [`TradeMarket::sell`] with an explicit item condition
    /// (`0..=1`): prices scale with the engine condition factor and conditions
    /// below the trader's `buy_item_condition_factor` are refused.
    pub fn sell_with_condition(
        &mut self,
        inventory: &mut Inventory,
        registry: &ItemRegistry,
        trader_id: &str,
        section: &str,
        count: u32,
        condition: f32,
    ) -> Result<TradeReceipt, TradeError> {
        self.sell_selected(inventory, registry, trader_id, section, count, condition, None)
    }

    pub fn sell_instance(
        &mut self,
        inventory: &mut Inventory,
        registry: &ItemRegistry,
        trader_id: &str,
        id: u64,
    ) -> Result<TradeReceipt, TradeError> {
        let section = inventory
            .instances
            .get(&id)
            .filter(|v| v.slot.is_none())
            .ok_or_else(|| TradeError::InvalidState("item not in bag".into()))?
            .section
            .clone();
        self.sell_selected(inventory, registry, trader_id, &section, 1, 1.0, Some(id))
    }

    #[allow(clippy::too_many_arguments)]
    fn sell_selected(
        &mut self,
        inventory: &mut Inventory,
        registry: &ItemRegistry,
        trader_id: &str,
        section: &str,
        count: u32,
        condition: f32,
        requested: Option<u64>,
    ) -> Result<TradeReceipt, TradeError> {
        if count == 0 {
            return Err(TradeError::InvalidCount);
        }
        let condition = if condition.is_finite() {
            condition.clamp(0.0, 1.0)
        } else {
            0.0
        };
        let trader_id = trader_id.trim().to_ascii_lowercase();
        let trader = self
            .db
            .traders
            .get(&trader_id)
            .ok_or_else(|| TradeError::UnknownTrader(trader_id.clone()))?
            .clone();
        let item = registry
            .get(section)
            .ok_or_else(|| TradeError::UnknownItem(section.to_owned()))?;
        let item_section = item.section.clone();
        let held = inventory.count(&item_section);
        if held < count {
            return Err(TradeError::NotEnoughItems {
                item: item_section,
                wanted: count,
                held,
            });
        }
        let factor =
            *trader
                .buy_whitelist
                .get(&item_section)
                .ok_or_else(|| TradeError::NotBoughtByTrader {
                    trader: trader_id.clone(),
                    item: item_section.clone(),
                })?;
        let selected = inventory
            .instances()
            .find(|v| v.in_bag(&item_section) && requested.is_none_or(|id| id == v.id))
            .cloned();
        let (cost, condition) = if let Some(v) = &selected {
            if count != 1 || self.buyback.contains_key(&v.id) || self.buyback.len() >= 65536 {
                return Err(TradeError::InvalidState(
                    "sell individual items separately".into(),
                ));
            }
            (v.cost(registry)?, f32::from(v.condition) / 10000.0)
        } else {
            (item.cost, condition)
        };
        if condition < trader.condition_factor {
            return Err(TradeError::RefusedCondition {
                condition,
                min_condition: trader.condition_factor,
            });
        }
        let unit_price = unit_price(cost, factor, trader.discount_sell, condition);
        let total = unit_price
            .checked_mul(i64::from(count))
            .ok_or(TradeError::AmountOverflow)?;
        // Check every counter before mutating anything: the wallet credit and
        // the trader stock must both fit as well.
        let money_after = inventory
            .money()
            .checked_add(total)
            .ok_or(TradeError::AmountOverflow)?;
        let new_stock = self
            .stock(&trader_id, &item_section)
            .checked_add(count)
            .ok_or(TradeError::AmountOverflow)?;
        // Transaction: apply on a clone, commit only when every step holds.
        let mut next = inventory.clone();
        if let Some(v) = &selected {
            next.instances.remove(&v.id);
        }
        if !next.remove(&item_section, count) {
            return Err(TradeError::NotEnoughItems {
                item: item_section,
                wanted: count,
                held,
            });
        }
        let money = next.try_add_money(total).ok_or(TradeError::AmountOverflow)?;
        debug_assert_eq!(money, money_after);
        if let Some(v) = selected {
            let expiry = self
                .deliveries
                .get(&trader_id)
                .copied()
                .unwrap_or(0)
                .checked_add(3)
                .ok_or(TradeError::AmountOverflow)?;
            self.buyback.insert(v.id, (trader_id.clone(), expiry, v));
        }
        let goods = self.stock.entry(trader_id.clone()).or_default();
        goods.insert(item_section.clone(), new_stock);
        let weight = next.total_weight(registry);
        *inventory = next;
        Ok(TradeReceipt {
            trader: trader_id,
            item: item_section,
            count,
            unit_price,
            total,
            money,
            stock: new_stock,
            weight,
        })
    }
}

/// Engine price formula (`trade2.cpp:162,230`): base cost scaled by the
/// condition factor `(condition * 0.9 + 0.1) ^ 0.75`, the profile price factor
/// and the discount multiplier, floored and clamped to `1..=MAX_PRICE`.
fn unit_price(cost: i64, factor: f32, discount: f32, condition: f32) -> i64 {
    let condition = if condition.is_finite() {
        condition.clamp(0.0, 1.0)
    } else {
        0.0
    };
    let condition_factor = ((condition * 0.9 + 0.1) as f64).powf(0.75);
    let raw = (cost.max(0) as f64) * condition_factor * (factor.max(0.0) as f64) * (discount.max(0.0) as f64);
    // Non-finite products: positive infinity clamps to `MAX_PRICE` (the item
    // is not sold for 1 rouble), NaN / negative infinity fall back to 1.
    let price = if raw.is_finite() {
        raw.floor() as i64
    } else if raw > 0.0 {
        MAX_PRICE
    } else {
        1
    };
    price.clamp(1, MAX_PRICE)
}

/// Resolves a `buy_condition` / `sell_condition` section into the trader
/// whitelist: only profile entries carrying a price factor are tradable
/// (an entry without a value disables the item in the engine).
fn resolve_whitelist(configs: &ConfigDb, condition: Option<&str>) -> BTreeMap<String, f32> {
    let mut out = BTreeMap::new();
    let Some(name) = condition.map(|s| s.trim().to_ascii_lowercase()) else {
        return out;
    };
    if name.is_empty() {
        return out;
    }
    if let Some(profile) = configs.trade_profiles().get(&name) {
        for entry in &profile.entries {
            if let Some(price) = entry.price {
                if price.is_finite() {
                    out.insert(entry.item.clone(), price.max(0.0));
                }
            }
        }
    }
    out
}

/// Picks the unconditional discount section from a raw `discounts` value
/// (`{= functor} discount_achievement_3, discount_0` → `discount_0`) and
/// returns `(section, buy, sell)`.
fn pick_discount(configs: &ConfigDb, raw: Option<&str>) -> (Option<String>, f32, f32) {
    let Some(raw) = raw else {
        return (None, 1.0, 1.0);
    };
    let mut picked: Option<String> = None;
    for part in raw.split(',') {
        let token = part.trim();
        if token.is_empty() || token.starts_with('{') {
            // Conditional entry (`{= functor}`): script functors are not
            // evaluated from Rust.
            continue;
        }
        let name = token.trim().trim_matches('"').to_ascii_lowercase();
        if !name.is_empty() {
            picked = Some(name);
        }
    }
    let Some(section) = picked else {
        return (None, 1.0, 1.0);
    };
    let (buy, sell) = configs
        .discounts()
        .get(&section)
        .map(|d| {
            (
                d.buy.filter(|v| v.is_finite()).unwrap_or(1.0),
                d.sell.filter(|v| v.is_finite()).unwrap_or(1.0),
            )
        })
        .unwrap_or((1.0, 1.0));
    (Some(section), buy, sell)
}

fn push_warning(warnings: &mut Vec<String>, message: String) {
    if warnings.len() < 64 {
        warnings.push(message);
    }
}

// Fixed campaign seed, stable across platforms, independent of iteration order.
fn delivered(trader: &str, good: &TradeGood, batch: u64) -> bool {
    if good.probability >= 1.0 {
        return true;
    }
    if good.probability <= 0.0 {
        return false;
    }
    let mut x = 0xcbf29ce484222325u64;
    for b in trader
        .bytes()
        .chain([0])
        .chain(good.section.bytes())
        .chain(batch.to_le_bytes())
    {
        x = (x ^ u64::from(b)).wrapping_mul(0x100000001b3);
    }
    // Diffuse adjacent batch numbers before sampling 24 bits (SplitMix64 finalizer).
    x = (x ^ (x >> 30)).wrapping_mul(0xbf58476d1ce4e5b9);
    x = (x ^ (x >> 27)).wrapping_mul(0x94d049bb133111eb);
    x ^= x >> 31;
    ((x >> 40) as f32) < good.probability * 16777216.0
}

impl TradeMarket {
    /// At most one delivery per monotonically increasing campaign event.
    pub fn restock_at(&mut self, trader: &str, event: u64) -> Result<usize, TradeError> {
        let id = trader.trim().to_ascii_lowercase();
        if self.trader(&id).is_none() {
            return Err(TradeError::UnknownTrader(id));
        }
        if self.deliveries.get(&id).copied().unwrap_or(0) >= event {
            return Ok(0);
        }
        self.deliveries.insert(id.clone(), event - 1);
        self.restock(&id)
    }

    pub fn write_campaign(&self, w: &mut gwe_save::Writer) -> Result<(), String> {
        if self.deliveries.is_empty() && self.buyback.is_empty() {
            return Ok(());
        }
        w.u32(0x54524401);
        w.u32(self.deliveries.len() as u32);
        for (k, v) in &self.deliveries {
            w.str(k);
            w.u64(*v);
        }
        w.u32(self.buyback.len() as u32);
        for (owner, expiry, item) in self.buyback.values() {
            w.str(owner);
            w.u64(*expiry);
            item.write(w)?;
        }
        Ok(())
    }

    pub fn read_campaign(&mut self, r: &mut gwe_save::Reader<'_>) -> Result<(), String> {
        if r.remaining() == 0 {
            return Ok(());
        }
        // A legacy payload may omit the extension entirely, but any
        // extension must have room for its complete four-byte tag.
        if r.remaining() < 4 {
            return Err(format!(
                "section 'Trade' has {} trailing byte(s): incomplete extension tag",
                r.remaining()
            ));
        }
        if r.u32().map_err(|e| e.to_string())? != 0x54524401 {
            return Err("invalid market extension".into());
        }
        let mut batches = BTreeMap::new();
        let n = r.u32().map_err(|e| e.to_string())? as usize;
        if n > MAX_TRADERS {
            return Err("too many delivery records".into());
        }
        for _ in 0..n {
            let id = r
                .str_limited(256, "trader")
                .map_err(|e| e.to_string())?
                .to_owned();
            let batch = r.u64().map_err(|e| e.to_string())?;
            if !self.stock.contains_key(&id) || batches.insert(id, batch).is_some() {
                return Err("invalid delivery".into());
            }
        }
        let mut reserved = BTreeMap::new();
        let mut bought = BTreeMap::new();
        let n = r.u32().map_err(|e| e.to_string())?;
        if n > 65536 {
            return Err("too many buybacks".into());
        }
        for _ in 0..n {
            let id = r
                .str_limited(256, "trader")
                .map_err(|e| e.to_string())?
                .to_owned();
            let expiry = r.u64().map_err(|e| e.to_string())?;
            let v = crate::ItemInstance::read(r)?;
            let count = reserved.entry((id.clone(), v.section.clone())).or_insert(0u32);
            *count += 1;
            if v.slot.is_some()
                || expiry <= batches.get(&id).copied().unwrap_or(0)
                || *count > self.stock(&id, &v.section)
                || bought.insert(v.id, (id, expiry, v)).is_some()
            {
                return Err("invalid buyback".into());
            }
        }
        if r.remaining() != 0 {
            return Err("trailing market data".into());
        }
        self.deliveries = batches;
        self.buyback = bought;
        Ok(())
    }
}
