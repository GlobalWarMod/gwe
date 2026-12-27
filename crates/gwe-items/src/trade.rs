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

use std::collections::BTreeMap;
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
                section: section.to_ascii_lowercase(),
                count,
                probability: 1.0,
            })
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
        let id = def.id.to_ascii_lowercase();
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
    pub fn buy_price(&self, trader_id: &str, registry: &ItemRegistry, section: &str) -> Result<i64, TradeError> {
        let trader = self
            .trader(trader_id)
            .ok_or_else(|| TradeError::UnknownTrader(trader_id.to_owned()))?;
        let def = registry
            .get(section)
            .ok_or_else(|| TradeError::UnknownItem(section.to_owned()))?;
        let factor = *trader.sell_whitelist.get(&def.section).ok_or_else(|| {
            TradeError::NotSoldByTrader {
                trader: trader.id.clone(),
                item: def.section.clone(),
            }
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
        let factor = *trader.buy_whitelist.get(&def.section).ok_or_else(|| {
            TradeError::NotBoughtByTrader {
                trader: trader.id.clone(),
                item: def.section.clone(),
            }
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
            Self::NotEnoughItems {
                item,
                wanted,
                held,
            } => write!(f, "not enough '{item}': have {held}, wanted {wanted}"),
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
                goods.insert(good.section.clone(), good.count);
            }
            stock.insert(id.clone(), goods);
        }
        Self {
            db,
            stock,
            max_weight: DEFAULT_MAX_WEIGHT,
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
    pub fn register_trader(&mut self, def: TraderDef) -> bool {
        let id = def.id.trim().to_ascii_lowercase();
        if id.is_empty() {
            return false;
        }
        let mut goods = BTreeMap::new();
        for good in &def.goods {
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
        let goods = self.stock.entry(id).or_default();
        let mut refilled = 0usize;
        for good in &trader.goods {
            let slot = goods.entry(good.section.clone()).or_insert(0);
            if *slot < good.count {
                *slot = good.count;
                refilled += 1;
            }
        }
        Ok(refilled)
    }

    /// Sets the stock of one item directly (`0` removes it from the list);
    /// returns `Err` for an unknown trader.
    pub fn set_stock(&mut self, trader_id: &str, section: &str, count: u32) -> Result<(), TradeError> {
        let id = trader_id.trim().to_ascii_lowercase();
        if !self.db.traders.contains_key(&id) {
            return Err(TradeError::UnknownTrader(trader_id.to_owned()));
        }
        let key = section.trim().to_ascii_lowercase();
        if key.is_empty() {
            return Err(TradeError::UnknownItem(section.to_owned()));
        }
        let goods = self.stock.entry(id).or_default();
        if count == 0 {
            goods.remove(&key);
        } else {
            goods.insert(key, count);
        }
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
        let factor = *trader.sell_whitelist.get(&item_section).ok_or_else(|| {
            TradeError::NotSoldByTrader {
                trader: trader_id.clone(),
                item: item_section.clone(),
            }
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
        let unit_price = unit_price(item.cost, factor, trader.discount_buy, 1.0);
        let total = unit_price
            .checked_mul(i64::from(count))
            .ok_or(TradeError::AmountOverflow)?;
        if inventory.money() < total {
            return Err(TradeError::NotEnoughMoney {
                need: total,
                have: inventory.money(),
            });
        }
        let weight_after = inventory.total_weight(registry) + item.weight.max(0.0) * count as f32;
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
        let factor = *trader.buy_whitelist.get(&item_section).ok_or_else(|| {
            TradeError::NotBoughtByTrader {
                trader: trader_id.clone(),
                item: item_section.clone(),
            }
        })?;
        if condition < trader.condition_factor {
            return Err(TradeError::RefusedCondition {
                condition,
                min_condition: trader.condition_factor,
            });
        }
        let unit_price = unit_price(item.cost, factor, trader.discount_sell, condition);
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
        if !next.remove(&item_section, count) {
            return Err(TradeError::NotEnoughItems {
                item: item_section,
                wanted: count,
                held,
            });
        }
        let money = next
            .try_add_money(total)
            .ok_or(TradeError::AmountOverflow)?;
        debug_assert_eq!(money, money_after);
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
        let name = token
            .trim()
            .trim_matches('"')
            .to_ascii_lowercase();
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
