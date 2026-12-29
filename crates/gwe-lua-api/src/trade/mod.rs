//! Trade Lua layer (wave 19A): `gwe.trade.*` natives over [`gwe_items::TradeMarket`].
//!
//! # Lua surface
//!
//! | Lua | Meaning |
//! |---|---|
//! | `gwe.trade.list_traders()` | 1-based array of trader ids (sorted) |
//! | `gwe.trade.trader(id)` | trader table (`id`, `goods`, `stock`, `sell`, `buy`, discounts, `condition_factor`, ...) or `nil` |
//! | `gwe.trade.price(trader, item[, count[, side]])` | `{ unit, total, count, side }` or `nil, err` (`side` = `"buy"` default / `"sell"`) |
//! | `gwe.trade.buy(trader, item, count)` | receipt `{ ok, trader, item, count, unit_price, total, money, stock, weight }` or `nil, err` |
//! | gwe.trade.price_instance(trader, id, side) | exact copy quote without a transaction |
//! | gwe.trade.instances([trader]) | bag copies or trader buybacks with opaque decimal string IDs |
//! | gwe.trade.sell_instance(trader, id) / buy_instance(trader, id) | exact copy receipt or nil, err |
//! | `gwe.trade.sell(trader, item, count)` | same receipt (the actor sells to the trader) or `nil, err` |
//! | `gwe.trade.stock(trader, item)` | trader stock of one item (`0` when absent) |
//! | `gwe.trade.max_weight()` / `gwe.trade.set_max_weight(kg)` | carry limit used by `buy`: `50 kg + outfit bonus` from the equipment stats unless explicitly overridden |
//! | `gwe.trade.register_trader(def)` | registers a synthetic trader (`{ id, buy = {...}, sell = {...}, goods = {...}, condition_factor, discount_buy, discount_sell }`) |
//!
//! # Error model
//!
//! * **Argument errors** (wrong Lua type, empty id, non-positive count) are
//!   raised with `error(...)` from the Lua prelude ([`TRADE_PRELUDE`]) — the
//!   same style as `gwe.logic.*`, `gwe.ai.*` and `gwe.events.*`.
//! * **Domain failures** (unknown trader / item, not enough money, out of
//!   stock, carry limit, item not traded, condition refused) return
//!   `nil, err` — the style of `gwe.inventory.add/remove`. A failed call never
//!   changes the inventory, the wallet or the trader stock.
//! * A successful `buy` / `sell` dispatches the named event
//!   `money_changed { money }` (same as `gwe.inventory.*`).
//!
//! # Data source
//!
//! Traders come from `configs/misc/trade/**` when the asset root contains a
//! configs directory ([`SharedTrade::load_configs`], called by
//! [`crate::LuaApi::open`]) and/or from Lua via `gwe.trade.register_trader`
//! (used by headless runs and tests).
//!
//! # Threading
//!
//! Lua runs on the VM thread and the host may trade from its own thread, so
//! the market lives behind [`SharedTrade`] (`Arc<Mutex<..>>`). Lock order is
//! always trade → equipment → inventory; no other layer locks the trade
//! state.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Instant;

use gwe_items::{
    validate_trade_key, validate_trader_def, TradeError, TradeGood, TradeMarket, TradeReceipt,
    TradeSide, TraderDef,
};
use gwe_script::{NativeFn, ScriptError, ScriptHost, ScriptResult, ScriptValue};

use crate::configs::LazyConfigs;
use crate::error::LuaApiError;
use crate::gameplay::{SharedEquipment, SharedInventory, SharedItems};

struct TradeInner {
    market: TradeMarket,
    items: SharedItems,
    /// Equipment state of the actor: when attached, the carry limit used by
    /// `buy` and reported by `max_weight` is `50 kg + outfit bonus` from its
    /// [`gwe_items::EquipmentStats`] (the same number
    /// `gwe.actor.state().max_weight` reports), unless the host overrode it
    /// explicitly with `set_max_weight`.
    equipment: Option<SharedEquipment>,
    /// Explicit `set_max_weight` override (`None` = derive from the equipment
    /// stats / the market default).
    max_weight_override: Option<f32>,
    /// Pending lazy configuration source: parsed on the first use.
    pending: Option<LazyConfigs>,
    /// Configuration source the lazy state was created from (kept after the
    /// first parse so `reset_to_configs` can rebuild the initial traders).
    configs: Option<LazyConfigs>,
}

impl Default for TradeInner {
    fn default() -> Self {
        Self {
            market: TradeMarket::default(),
            items: SharedItems::empty(),
            equipment: None,
            max_weight_override: None,
            pending: None,
            configs: None,
        }
    }
}

impl TradeInner {
    /// Parses the pending configs (once) and fills the market with the
    /// traders of the opened root.
    fn ensure_loaded(&mut self) {
        let Some(configs) = self.pending.take() else {
            return;
        };
        let t0 = Instant::now();
        let configs = configs.get();
        self.market = TradeMarket::new(gwe_items::TradeDb::from_config(&configs));
        log::debug!(
            target: "gwe_lua",
            "trade: loaded {} trader(s) (lazy, {:.1} ms)",
            self.market.trader_ids().len(),
            t0.elapsed().as_secs_f64() * 1000.0
        );
    }

    /// Carry limit enforced by `buy` and reported by `max_weight`: an explicit
    /// `set_max_weight` override wins, otherwise the equipment stats of the
    /// equipped set (`50 kg + outfit bonus`), otherwise the market default.
    fn effective_max_weight(&self) -> f32 {
        if let Some(override_weight) = self.max_weight_override {
            return override_weight;
        }
        match &self.equipment {
            Some(equipment) => {
                let stats = equipment.stats(&self.items);
                if stats.max_weight.is_finite() {
                    stats.max_weight.max(0.0)
                } else {
                    self.market.max_weight()
                }
            }
            None => self.market.max_weight(),
        }
    }
}

/// Shared state of the `gwe.trade.*` layer: a [`TradeMarket`] plus the item
/// registry used for prices and weights.
#[derive(Clone, Default)]
pub struct SharedTrade {
    inner: Arc<Mutex<TradeInner>>,
}

impl std::fmt::Debug for SharedTrade {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let inner = self.lock();
        f.debug_struct("SharedTrade")
            .field("loaded", &inner.pending.is_none())
            .field("traders", &inner.market.trader_ids().len())
            // Debug must not trigger the lazy config parse (no equipment
            // stats, no config load): report the pure market/override state.
            .field(
                "max_weight",
                &inner
                    .max_weight_override
                    .unwrap_or_else(|| inner.market.max_weight()),
            )
            .finish()
    }
}

impl SharedTrade {
    /// Empty trade state bound to `items` (no traders).
    pub fn new(items: SharedItems) -> Self {
        Self {
            inner: Arc::new(Mutex::new(TradeInner {
                items,
                ..TradeInner::default()
            })),
        }
    }

    /// Empty trade state without an item registry.
    pub fn empty() -> Self {
        Self::default()
    }

    /// Trade state bound to a lazily parsed shared config database: the
    /// traders of the opened root are loaded on the first trade call
    /// (`gwe.trade.list_traders`, `trader`, `price`, `buy`, `sell`, ...).
    pub fn lazy(configs: LazyConfigs, items: SharedItems) -> Self {
        Self {
            inner: Arc::new(Mutex::new(TradeInner {
                items,
                pending: Some(configs.clone()),
                configs: Some(configs),
                ..TradeInner::default()
            })),
        }
    }

    /// Eager trade state from an already built trader database.
    pub fn from_db(db: gwe_items::TradeDb, items: SharedItems) -> Self {
        let market = TradeMarket::new(db);
        log::debug!(
            target: "gwe_lua",
            "trade: {} trader(s) bound",
            market.trader_ids().len()
        );
        Self {
            inner: Arc::new(Mutex::new(TradeInner {
                market,
                items,
                ..TradeInner::default()
            })),
        }
    }

    /// Loads the trader definitions of `root` (`<game>/gamedata/configs`,
    /// `gamedata/` or `configs/`); a root without configs yields an empty
    /// market (never panics).
    pub fn load_configs(root: &Path, items: SharedItems) -> Self {
        Self::from_db(gwe_items::TradeDb::load(root), items)
    }

    /// Attaches the actor equipment whose stats define the carry limit
    /// (`50 kg + outfit bonus`): `buy` and `max_weight` use it unless a host
    /// explicitly called `set_max_weight`.
    pub fn attach_equipment(&self, equipment: SharedEquipment) {
        self.lock().equipment = Some(equipment);
    }

    fn lock(&self) -> MutexGuard<'_, TradeInner> {
        self.inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Locks the shared state and parses the pending configs on the first use.
    fn lock_loaded(&self) -> MutexGuard<'_, TradeInner> {
        let mut inner = self.lock();
        inner.ensure_loaded();
        inner
    }

    /// Whether no trader is registered.
    pub fn is_empty(&self) -> bool {
        self.lock_loaded().market.trader_ids().is_empty()
    }

    /// Number of registered traders.
    pub fn trader_count(&self) -> usize {
        self.lock_loaded().market.trader_ids().len()
    }

    /// Trader ids, sorted.
    pub fn trader_ids(&self) -> Vec<String> {
        self.lock_loaded()
            .market
            .trader_ids()
            .into_iter()
            .map(str::to_owned)
            .collect()
    }

    /// Registers (or replaces) a trader definition and seeds its stock.
    pub fn register_trader(&self, def: TraderDef) -> bool {
        self.lock_loaded().market.register_trader(def)
    }

    /// Stock of one item at `trader` (`0` when absent).
    pub fn stock(&self, trader: &str, item: &str) -> u32 {
        self.lock_loaded().market.stock(trader, item)
    }

    /// Carry limit in kg enforced by `buy`: the equipped-set limit
    /// (`50 kg + outfit bonus`) unless the host set an explicit override.
    pub fn max_weight(&self) -> f32 {
        let inner = self.lock_loaded();
        inner.effective_max_weight()
    }

    /// Sets an explicit carry limit in kg (clamped at `0`, non-finite
    /// ignored) that overrides the equipment-stats limit.
    pub fn set_max_weight(&self, max_weight: f32) {
        if !max_weight.is_finite() {
            return;
        }
        let value = max_weight.max(0.0);
        let mut inner = self.lock_loaded();
        inner.market.set_max_weight(value);
        inner.max_weight_override = Some(value);
    }

    /// Price of `count` items of `item` at `trader` for `side`
    /// (`(unit, total)`).
    pub fn quote(
        &self,
        trader: &str,
        item: &str,
        count: u32,
        side: TradeSide,
    ) -> Result<(i64, i64), TradeError> {
        let inner = self.lock_loaded();
        inner
            .market
            .quote(trader, inner.items.registry(), item, count, side)
    }

    /// Actor buys `count` items from `trader`: transactional (a failure leaves
    /// the inventory, the wallet and the stock untouched). The carry limit is
    /// the equipped-set limit (`50 kg + outfit bonus`) unless overridden.
    pub fn buy(
        &self,
        inventory: &SharedInventory,
        trader: &str,
        item: &str,
        count: u32,
    ) -> Result<TradeReceipt, TradeError> {
        let mut inner = self.lock_loaded();
        let limit = inner.effective_max_weight();
        let items = inner.items.clone();
        let registry = items.registry();
        inventory.with_lock(|inv| {
            inner
                .market
                .buy_with_limit(inv, registry, trader, item, count, limit)
        })
    }

    /// Actor sells `count` items to `trader` at full condition (transactional).
    pub fn sell(
        &self,
        inventory: &SharedInventory,
        trader: &str,
        item: &str,
        count: u32,
    ) -> Result<TradeReceipt, TradeError> {
        let mut inner = self.lock_loaded();
        let items = inner.items.clone();
        let registry = items.registry();
        inventory.with_lock(|inv| inner.market.sell(inv, registry, trader, item, count))
    }

    /// Restores the initial trade state of the opened root: rebuilds the
    /// market from the bound configs (config traders, their initial stock and
    /// the default carry limit) and drops the explicit carry-limit override.
    /// Returns `false` and changes nothing when the handle has no config
    /// source (a host-supplied database): such state cannot be re-created.
    pub fn reset_to_configs(&self) -> bool {
        let mut inner = self.lock();
        let Some(configs) = inner.pending.take().or_else(|| inner.configs.clone()) else {
            return false;
        };
        inner.market = TradeMarket::new(gwe_items::TradeDb::from_config(&configs.get()));
        inner.max_weight_override = None;
        log::debug!(
            target: "gwe_lua",
            "trade: reset to the root configs ({} trader(s))",
            inner.market.trader_ids().len()
        );
        true
    }

    /// Writes the mutable trade state (explicit carry-limit override, market
    /// carry limit, every trader definition with its current stock) to a save
    /// section payload (plan 44A). Trader configs are derived from the level
    /// root but synthetic `register_trader` entries and stock mutations are
    /// runtime state, so the full trader table travels with the save.
    ///
    /// Plan 74 S1: the whole payload is validated before a single byte is
    /// written (the same key / count / number limits registration, stock
    /// changes and the reader apply). On `Err` the error names the trader and
    /// the field, and nothing was written to `w`.
    pub fn encode_state(&self, w: &mut gwe_save::Writer) -> Result<(), String> {
        let inner = self.lock_loaded();
        validate_market_for_save(&inner.market)?;
        if let Some(value) = inner.max_weight_override {
            if !value.is_finite() || value < 0.0 {
                return Err(format!("trade: invalid max_weight override {value}"));
            }
        }
        let market_max = inner.market.max_weight();
        if !market_max.is_finite() || market_max < 0.0 {
            return Err(format!("trade: invalid market max_weight {market_max}"));
        }
        match inner.max_weight_override {
            Some(value) => {
                w.bool(true);
                w.f32(value);
            }
            None => w.bool(false),
        }
        w.f32(market_max);
        let ids = inner.market.trader_ids();
        w.u32(ids.len() as u32);
        for id in ids {
            let Some(def) = inner.market.trader(id) else {
                continue;
            };
            write_trader_def(w, def);
            let stock = inner.market.stock_list(id);
            w.u32(stock.len() as u32);
            for (section, count) in stock {
                w.str(&section);
                w.u32(count);
            }
        }
        inner.market.write_campaign(w)?;
        Ok(())
    }

    /// Restores the mutable trade state from a save section payload written
    /// by [`Self::encode_state`].
    ///
    /// Plan 74 S2: the whole payload is decoded and validated into a new
    /// trader table first (string lengths, keys, duplicates, counts, numbers
    /// — the same limits as registration and writing); only a fully valid
    /// table replaces the live one, and the replacement is complete: traders
    /// absent from the save (synthetic or config-loaded) are dropped and the
    /// saved stock list becomes the whole stock of its trader (positions
    /// absent from the list are gone). Any error leaves the live market, the
    /// carry limit and the override untouched.
    pub fn decode_state(&self, r: &mut gwe_save::Reader<'_>) -> Result<(), String> {
        let override_flag = r.bool().map_err(|e| format!("trade: max_weight override: {e}"))?;
        let max_weight_override = if override_flag {
            let value = r.f32().map_err(|e| format!("trade: max_weight override: {e}"))?;
            if !value.is_finite() || value < 0.0 {
                return Err(format!("trade: invalid max_weight override {value}"));
            }
            Some(value)
        } else {
            None
        };
        let market_max = r.f32().map_err(|e| format!("trade: market max_weight: {e}"))?;
        if !market_max.is_finite() || market_max < 0.0 {
            return Err(format!("trade: invalid market max_weight {market_max}"));
        }
        let trader_count = r.u32().map_err(|e| format!("trade: traders: {e}"))? as usize;
        if trader_count > MAX_SAVE_TRADERS {
            return Err(format!(
                "trade: {trader_count} traders exceed the limit of {MAX_SAVE_TRADERS}"
            ));
        }
        let mut traders: Vec<(TraderDef, Vec<(String, u32)>)> =
            Vec::with_capacity(trader_count.min(64));
        let mut seen_ids: BTreeSet<String> = BTreeSet::new();
        for index in 0..trader_count {
            let def = read_trader_def(r, index)?;
            let norm_id = def.id.trim().to_ascii_lowercase();
            if !seen_ids.insert(norm_id.clone()) {
                return Err(format!(
                    "trade: trader {index} repeats the id '{norm_id}'"
                ));
            }
            let stock_count = r
                .u32()
                .map_err(|e| format!("trade: trader '{}' stock: {e}", def.id))?
                as usize;
            if stock_count > MAX_SAVE_STOCK_ENTRIES {
                return Err(format!(
                    "trade: trader '{}' stock has {stock_count} entries (limit {MAX_SAVE_STOCK_ENTRIES})",
                    def.id
                ));
            }
            let mut stock = Vec::with_capacity(stock_count.min(256));
            let mut seen_stock: BTreeSet<String> = BTreeSet::new();
            for stock_index in 0..stock_count {
                let section = read_trade_str(
                    r,
                    &format!("trade: trader '{}' stock item {stock_index}", def.id),
                )?;
                validate_trade_key("trader stock item", &section).map_err(|e| {
                    format!(
                        "trade: trader '{}' stock item {stock_index}: {e}",
                        def.id
                    )
                })?;
                if !seen_stock.insert(section.trim().to_ascii_lowercase()) {
                    return Err(format!(
                        "trade: trader '{}' has a duplicate stock section '{section}'",
                        def.id
                    ));
                }
                let count = r
                    .u32()
                    .map_err(|e| format!("trade: trader '{}' stock '{section}': {e}", def.id))?;
                stock.push((section, count));
            }
            traders.push((def, stock));
        }
        let mut market=gwe_items::TradeMarket::default();
        market.replace_traders(traders)
            .map_err(|e| format!("trade: {e}"))?;
        market.read_campaign(r)?;
        market.set_max_weight(market_max);
        let mut inner=self.lock_loaded();
        inner.market=market;
        inner.max_weight_override = max_weight_override;
        Ok(())
    }
}

/// Maximum traders in a save payload (the same limit registration applies).
const MAX_SAVE_TRADERS: usize = gwe_items::MAX_TRADERS;
/// Maximum stock entries per trader in a save payload (the same limit stock
/// changes apply).
const MAX_SAVE_STOCK_ENTRIES: usize = gwe_items::MAX_STOCK_ENTRIES;
/// Maximum goods / whitelist / discount entries per trader definition in a
/// save payload.
const MAX_SAVE_TRADER_LIST: usize = gwe_items::MAX_TRADER_LIST_ENTRIES;
/// Maximum byte length of a trade string field (the same limit every trade
/// key obeys on registration, stock changes, writing and reading — plan 74
/// S1).
const MAX_TRADE_STR: usize = gwe_items::MAX_TRADE_KEY_BYTES;

/// Validates the whole trade table before a save payload is written (plan 74
/// S1): the same limits registration, stock changes and the reader apply.
/// Nothing is written on `Err`; the message names the trader and the field.
fn validate_market_for_save(market: &TradeMarket) -> Result<(), String> {
    let ids = market.trader_ids();
    if ids.len() > MAX_SAVE_TRADERS {
        return Err(format!(
            "trade: {} traders exceed the limit of {MAX_SAVE_TRADERS}",
            ids.len()
        ));
    }
    let mut seen_ids: BTreeSet<String> = BTreeSet::new();
    for id in &ids {
        let norm = id.trim().to_ascii_lowercase();
        if !seen_ids.insert(norm) {
            return Err(format!("trade: duplicate trader id '{id}'"));
        }
        let Some(def) = market.trader(id) else {
            return Err(format!("trade: trader '{id}' has no definition"));
        };
        validate_trader_def(def).map_err(|e| format!("trade: trader '{id}': {e}"))?;
        let stock = market.stock_list(id);
        if stock.len() > MAX_SAVE_STOCK_ENTRIES {
            return Err(format!(
                "trade: trader '{id}' stock has {} entries (limit {MAX_SAVE_STOCK_ENTRIES})",
                stock.len()
            ));
        }
        let mut seen_stock: BTreeSet<String> = BTreeSet::new();
        for (section, _) in &stock {
            validate_trade_key("trader stock item", section)
                .map_err(|e| format!("trade: trader '{id}': {e}"))?;
            let key = section.trim().to_ascii_lowercase();
            if !seen_stock.insert(key.clone()) {
                return Err(format!(
                    "trade: trader '{id}' has a duplicate stock section '{key}'"
                ));
            }
        }
    }
    Ok(())
}

fn read_trade_str(r: &mut gwe_save::Reader<'_>, what: &str) -> Result<String, String> {
    Ok(r.str_limited(MAX_TRADE_STR, "trade string")
        .map_err(|e| format!("{what}: {e}"))?
        .to_owned())
}

fn write_opt_str(w: &mut gwe_save::Writer, value: Option<&str>) {
    match value {
        Some(text) => {
            w.bool(true);
            w.str(text);
        }
        None => w.bool(false),
    }
}

fn read_opt_str(r: &mut gwe_save::Reader<'_>, what: &str) -> Result<Option<String>, String> {
    let present = r.bool().map_err(|e| format!("{what}: {e}"))?;
    if present {
        Ok(Some(read_trade_str(r, what)?))
    } else {
        Ok(None)
    }
}

fn write_factor(w: &mut gwe_save::Writer, value: f32) {
    w.f32(value);
}

fn read_factor(r: &mut gwe_save::Reader<'_>, what: &str, allow_negative: bool) -> Result<f32, String> {
    let value = r.f32().map_err(|e| format!("{what}: {e}"))?;
    if !value.is_finite() || (!allow_negative && value < 0.0) {
        return Err(format!("{what}: invalid value {value}"));
    }
    Ok(value)
}

fn write_factor_map(w: &mut gwe_save::Writer, map: &BTreeMap<String, f32>) {
    w.u32(map.len().min(u32::MAX as usize) as u32);
    for (section, value) in map {
        w.str(section);
        write_factor(w, *value);
    }
}

fn read_factor_map(
    r: &mut gwe_save::Reader<'_>,
    what: &str,
) -> Result<BTreeMap<String, f32>, String> {
    let count = r.u32().map_err(|e| format!("{what}: {e}"))? as usize;
    if count > MAX_SAVE_TRADER_LIST {
        return Err(format!("{what}: {count} entries exceed the limit of {MAX_SAVE_TRADER_LIST}"));
    }
    let mut map = BTreeMap::new();
    let mut seen: BTreeSet<String> = BTreeSet::new();
    for index in 0..count {
        let section = read_trade_str(r, &format!("{what}[{index}] section"))?;
        validate_trade_key(&format!("{what}[{index}] section"), &section)?;
        if !seen.insert(section.trim().to_ascii_lowercase()) {
            return Err(format!(
                "{what}: entry {index} repeats section '{section}'"
            ));
        }
        let factor = read_factor(r, &format!("{what}[{index}] factor"), false)?;
        map.insert(section, factor);
    }
    Ok(map)
}

fn write_trader_def(w: &mut gwe_save::Writer, def: &TraderDef) {
    w.str(&def.id);
    w.str(&def.file);
    write_opt_str(w, def.buy_condition.as_deref());
    write_opt_str(w, def.sell_condition.as_deref());
    write_opt_str(w, def.buy_supplies.as_deref());
    write_opt_str(w, def.price_profile.as_deref());
    w.f32(def.condition_factor);
    w.u32(def.discounts.len().min(u32::MAX as usize) as u32);
    for discount in &def.discounts {
        w.str(discount);
    }
    write_opt_str(w, def.discount_section.as_deref());
    w.f32(def.discount_buy);
    w.f32(def.discount_sell);
    write_factor_map(w, &def.buy_whitelist);
    write_factor_map(w, &def.sell_whitelist);
    w.u32(def.goods.len().min(u32::MAX as usize) as u32);
    for good in &def.goods {
        w.str(&good.section);
        w.u32(good.count);
        w.f32(good.probability);
    }
}

fn read_trader_def(r: &mut gwe_save::Reader<'_>, index: usize) -> Result<TraderDef, String> {
    let what = format!("trade: trader {index}");
    let id = read_trade_str(r, &format!("{what} id"))?;
    let file = read_trade_str(r, &format!("{what} file"))?;
    let buy_condition = read_opt_str(r, &format!("{what} buy_condition"))?;
    let sell_condition = read_opt_str(r, &format!("{what} sell_condition"))?;
    let buy_supplies = read_opt_str(r, &format!("{what} buy_supplies"))?;
    let price_profile = read_opt_str(r, &format!("{what} price_profile"))?;
    let condition_factor = read_factor(r, &format!("{what} condition_factor"), false)?;
    let discount_count = r.u32().map_err(|e| format!("{what} discounts: {e}"))? as usize;
    if discount_count > MAX_SAVE_TRADER_LIST {
        return Err(format!(
            "{what}: {discount_count} discounts exceed the limit of {MAX_SAVE_TRADER_LIST}"
        ));
    }
    let mut discounts = Vec::with_capacity(discount_count.min(32));
    for i in 0..discount_count {
        discounts.push(read_trade_str(r, &format!("{what} discount {i}"))?);
    }
    let discount_section = read_opt_str(r, &format!("{what} discount_section"))?;
    let discount_buy = read_factor(r, &format!("{what} discount_buy"), false)?;
    let discount_sell = read_factor(r, &format!("{what} discount_sell"), false)?;
    let buy_whitelist = read_factor_map(r, &format!("{what} buy_whitelist"))?;
    let sell_whitelist = read_factor_map(r, &format!("{what} sell_whitelist"))?;
    let goods_count = r.u32().map_err(|e| format!("{what} goods: {e}"))? as usize;
    if goods_count > MAX_SAVE_TRADER_LIST {
        return Err(format!(
            "{what}: {goods_count} goods exceed the limit of {MAX_SAVE_TRADER_LIST}"
        ));
    }
    let mut goods = Vec::with_capacity(goods_count.min(64));
    for i in 0..goods_count {
        let section = read_trade_str(r, &format!("{what} good {i} section"))?;
        validate_trade_key(&format!("{what} good {i} section"), &section)?;
        let count = r.u32().map_err(|e| format!("{what} good '{section}': {e}"))?;
        let probability = read_factor(r, &format!("{what} good '{section}' probability"), true)?;
        goods.push(TradeGood {
            section,
            count,
            probability,
        });
    }
    let def = TraderDef {
        id,
        file,
        buy_condition,
        sell_condition,
        buy_supplies,
        price_profile,
        condition_factor,
        discounts,
        discount_section,
        discount_buy,
        discount_sell,
        buy_whitelist,
        sell_whitelist,
        goods,
    };
    // The same definition limits registration and writing enforce: a payload
    // the writer would refuse is refused here before any state is touched.
    validate_trader_def(&def).map_err(|e| format!("{what}: {e}"))?;
    Ok(def)
}

fn native<F>(function: F) -> NativeFn
where
    F: Fn(&[ScriptValue]) -> ScriptResult<ScriptValue> + Send + Sync + 'static,
{
    Arc::new(function)
}

fn table(entries: Vec<(&str, ScriptValue)>) -> ScriptValue {
    ScriptValue::Table(
        entries
            .into_iter()
            .map(|(key, value)| (ScriptValue::Str(key.to_owned()), value))
            .collect(),
    )
}

fn array(values: Vec<ScriptValue>) -> ScriptValue {
    ScriptValue::Table(
        values
            .into_iter()
            .enumerate()
            .map(|(index, value)| (ScriptValue::Int(index as i64 + 1), value))
            .collect(),
    )
}

fn fail_table(message: String) -> ScriptValue {
    table(vec![
        ("ok", ScriptValue::Bool(false)),
        ("err", ScriptValue::Str(message)),
    ])
}

fn receipt_table(receipt: &TradeReceipt) -> ScriptValue {
    table(vec![
        ("ok", ScriptValue::Bool(true)),
        ("trader", ScriptValue::Str(receipt.trader.clone())),
        ("item", ScriptValue::Str(receipt.item.clone())),
        ("count", ScriptValue::Int(i64::from(receipt.count))),
        ("unit_price", ScriptValue::Int(receipt.unit_price)),
        ("total", ScriptValue::Int(receipt.total)),
        ("money", ScriptValue::Int(receipt.money)),
        ("stock", ScriptValue::Int(i64::from(receipt.stock))),
        ("weight", ScriptValue::Number(f64::from(receipt.weight))),
    ])
}

fn factor_table(map: &BTreeMap<String, f32>) -> ScriptValue {
    ScriptValue::Table(
        map.iter()
            .map(|(section, factor)| {
                (
                    ScriptValue::Str(section.clone()),
                    ScriptValue::Number(f64::from(*factor)),
                )
            })
            .collect(),
    )
}

/// Reads a string argument or fails with a native error (misuse of the
/// internal `gwe.trade._*` functions; the public Lua wrappers validate first).
fn str_arg<'a>(args: &'a [ScriptValue], index: usize, what: &str) -> ScriptResult<&'a str> {
    args.get(index)
        .and_then(ScriptValue::as_str)
        .ok_or_else(|| ScriptError::native(format!("gwe.trade: expected a string for `{what}`")))
}

/// Reads a positive item count (`nil` → `default`).
fn count_arg(args: &[ScriptValue], index: usize, default: u32) -> ScriptResult<u32> {
    match args.get(index) {
        None | Some(ScriptValue::Nil) => Ok(default),
        Some(ScriptValue::Int(n)) if *n > 0 => Ok(u32::try_from(*n).unwrap_or(u32::MAX)),
        Some(ScriptValue::Number(n)) if n.is_finite() && *n >= 1.0 && n.fract() == 0.0 => {
            Ok(*n as u32)
        }
        Some(other) => Err(ScriptError::native(format!(
            "gwe.trade: count must be a positive integer, got {}",
            other.type_name()
        ))),
    }
}

fn number_arg(args: &[ScriptValue], index: usize, what: &str) -> ScriptResult<f32> {
    match args.get(index) {
        Some(ScriptValue::Number(n)) if n.is_finite() => Ok(*n as f32),
        Some(ScriptValue::Int(n)) => Ok(*n as f32),
        _ => Err(ScriptError::native(format!(
            "gwe.trade: expected a number for `{what}`"
        ))),
    }
}

fn list_traders(shared: &SharedTrade, _args: &[ScriptValue]) -> ScriptResult<ScriptValue> {
    let ids = shared
        .lock_loaded()
        .market
        .trader_ids()
        .into_iter()
        .map(|id| ScriptValue::Str(id.to_owned()))
        .collect();
    Ok(array(ids))
}

fn trader_table(inner: &TradeInner, def: &TraderDef) -> ScriptValue {
    let registry = inner.items.registry();
    let goods = def
        .goods
        .iter()
        .map(|good| {
            let price = inner
                .market
                .db()
                .buy_price(&def.id, registry, &good.section)
                .ok()
                .map_or(ScriptValue::Nil, ScriptValue::Int);
            let sell_price = inner
                .market
                .db()
                .sell_price(&def.id, registry, &good.section, 1.0)
                .ok()
                .map_or(ScriptValue::Nil, ScriptValue::Int);
            table(vec![
                ("section", ScriptValue::Str(good.section.clone())),
                ("count", ScriptValue::Int(i64::from(good.count))),
                ("probability", ScriptValue::Number(f64::from(good.probability))),
                ("price", price),
                ("sell_price", sell_price),
                ("stock", ScriptValue::Int(i64::from(inner.market.stock(&def.id, &good.section)))),
            ])
        })
        .collect();
    let stock = inner
        .market
        .stock_list(&def.id)
        .into_iter()
        .map(|(section, count)| {
            table(vec![
                ("section", ScriptValue::Str(section)),
                ("count", ScriptValue::Int(i64::from(count))),
            ])
        })
        .collect();
    let opt_str = |value: &Option<String>| match value {
        Some(text) => ScriptValue::Str(text.clone()),
        None => ScriptValue::Nil,
    };
    table(vec![
        ("id", ScriptValue::Str(def.id.clone())),
        ("file", ScriptValue::Str(def.file.clone())),
        ("buy_condition", opt_str(&def.buy_condition)),
        ("sell_condition", opt_str(&def.sell_condition)),
        ("buy_supplies", opt_str(&def.buy_supplies)),
        ("price_profile", opt_str(&def.price_profile)),
        (
            "condition_factor",
            ScriptValue::Number(f64::from(def.condition_factor)),
        ),
        ("discount_section", opt_str(&def.discount_section)),
        ("discount_buy", ScriptValue::Number(f64::from(def.discount_buy))),
        ("discount_sell", ScriptValue::Number(f64::from(def.discount_sell))),
        (
            "discounts",
            array(
                def.discounts
                    .iter()
                    .map(|d| ScriptValue::Str(d.clone()))
                    .collect(),
            ),
        ),
        ("buy", factor_table(&def.buy_whitelist)),
        ("sell", factor_table(&def.sell_whitelist)),
        ("goods", array(goods)),
        ("stock", array(stock)),
        (
            "max_weight",
            ScriptValue::Number(f64::from(inner.effective_max_weight())),
        ),
    ])
}

fn trader(shared: &SharedTrade, args: &[ScriptValue]) -> ScriptResult<ScriptValue> {
    let id = str_arg(args, 0, "id")?;
    let inner = shared.lock_loaded();
    match inner.market.trader(id).cloned() {
        Some(def) => Ok(trader_table(&inner, &def)),
        None => Ok(ScriptValue::Nil),
    }
}

fn price(shared: &SharedTrade, args: &[ScriptValue]) -> ScriptResult<ScriptValue> {
    let trader_id = str_arg(args, 0, "trader")?;
    let item = str_arg(args, 1, "item")?;
    let count = count_arg(args, 2, 1)?;
    let side = match args.get(3) {
        None | Some(ScriptValue::Nil) => TradeSide::Buy,
        Some(ScriptValue::Str(text)) if text.eq_ignore_ascii_case("buy") => TradeSide::Buy,
        Some(ScriptValue::Str(text)) if text.eq_ignore_ascii_case("sell") => TradeSide::Sell,
        Some(other) => {
            return Err(ScriptError::native(format!(
                "gwe.trade: side must be \"buy\" or \"sell\", got {}",
                other.type_name()
            )))
        }
    };
    match shared.quote(trader_id, item, count, side) {
        Ok((unit, total)) => Ok(table(vec![
            ("ok", ScriptValue::Bool(true)),
            ("trader", ScriptValue::Str(trader_id.trim().to_ascii_lowercase())),
            ("item", ScriptValue::Str(item.trim().to_ascii_lowercase())),
            ("count", ScriptValue::Int(i64::from(count))),
            ("unit", ScriptValue::Int(unit)),
            ("total", ScriptValue::Int(total)),
            (
                "side",
                ScriptValue::Str(match side {
                    TradeSide::Buy => "buy".to_owned(),
                    TradeSide::Sell => "sell".to_owned(),
                }),
            ),
        ])),
        Err(err) => Ok(fail_table(err.to_string())),
    }
}

fn instance_row(v: &gwe_items::ItemInstance) -> ScriptValue {
    // Decimal strings preserve all 64 bits even on a Lua number VM.
    table(vec![
        ("id", ScriptValue::Str(v.id.to_string())),
        ("section", ScriptValue::Str(v.section.clone())),
        ("condition", ScriptValue::Number(f64::from(v.condition) / 10000.0)),
        ("modules", array(v.modules.iter().cloned().map(ScriptValue::Str).collect())),
        ("upgrades", array(v.upgrades.iter().cloned().map(ScriptValue::Str).collect())),
        ("ammo", v.magazine.as_ref().map_or(ScriptValue::Nil, |m| ScriptValue::Str(m.0.clone()))),
        ("rounds", ScriptValue::Int(v.magazine.as_ref().map_or(0, |m| i64::from(m.1)))),
    ])
}

fn buy(
    shared: &SharedTrade,
    inventory: &SharedInventory,
    args: &[ScriptValue],
) -> ScriptResult<ScriptValue> {
    let trader_id = str_arg(args, 0, "trader")?;
    let item = str_arg(args, 1, "item")?;
    let count = count_arg(args, 2, 1)?;
    Ok(match shared.buy(inventory, trader_id, item, count) {
        Ok(receipt) => receipt_table(&receipt),
        Err(err) => fail_table(err.to_string()),
    })
}

fn sell(
    shared: &SharedTrade,
    inventory: &SharedInventory,
    args: &[ScriptValue],
) -> ScriptResult<ScriptValue> {
    let trader_id = str_arg(args, 0, "trader")?;
    let item = str_arg(args, 1, "item")?;
    let count = count_arg(args, 2, 1)?;
    Ok(match shared.sell(inventory, trader_id, item, count) {
        Ok(receipt) => receipt_table(&receipt),
        Err(err) => fail_table(err.to_string()),
    })
}

fn stock(shared: &SharedTrade, args: &[ScriptValue]) -> ScriptResult<ScriptValue> {
    let trader_id = str_arg(args, 0, "trader")?;
    let item = args.get(1).and_then(ScriptValue::as_str).unwrap_or("");
    Ok(ScriptValue::Int(i64::from(shared.stock(trader_id, item))))
}

fn max_weight(shared: &SharedTrade, _args: &[ScriptValue]) -> ScriptResult<ScriptValue> {
    Ok(ScriptValue::Number(f64::from(shared.max_weight())))
}

fn set_max_weight(shared: &SharedTrade, args: &[ScriptValue]) -> ScriptResult<ScriptValue> {
    let weight = number_arg(args, 0, "kg")?;
    shared.set_max_weight(weight);
    Ok(ScriptValue::Number(f64::from(shared.max_weight())))
}

/// Reads a `section -> number` Lua table (`nil` → empty map).
///
/// Plan 74 S1: every key must obey the trade key rule (non-empty after
/// trimming, at most [`MAX_TRADE_STR`] bytes) and normalized duplicates
/// (`Bread` / `bread`) are refused with the source and the field named.
fn factor_map(args: &[ScriptValue], key: &str) -> ScriptResult<BTreeMap<String, f32>> {
    let mut out = BTreeMap::new();
    let Some(entry) = args.first().and_then(|def| def.table_get(key)) else {
        return Ok(out);
    };
    if entry.is_nil() {
        return Ok(out);
    }
    let Some(entries) = entry.as_table() else {
        return Err(ScriptError::native(format!(
            "gwe.trade.register_trader: `{key}` must be a table"
        )));
    };
    for (section, value) in entries {
        let Some(section) = section.as_str() else {
            return Err(ScriptError::native(format!(
                "gwe.trade.register_trader: `{key}` keys must be item sections"
            )));
        };
        let Some(factor) = value.as_f64() else {
            return Err(ScriptError::native(format!(
                "gwe.trade.register_trader: `{key}.{section}` must be a number"
            )));
        };
        validate_trade_key(&format!("`{key}` section"), section)
            .map_err(|e| ScriptError::native(format!("gwe.trade.register_trader: {e}")))?;
        let normalized = section.trim().to_ascii_lowercase();
        if out.contains_key(&normalized) {
            return Err(ScriptError::native(format!(
                "gwe.trade.register_trader: `{key}` repeats the section `{normalized}` in another case or with surrounding spaces"
            )));
        }
        // Only finite non-negative factors are accepted: `math.huge` / NaN /
        // negative factors would make the price overflow or invert the trade.
        let factor = factor as f32;
        if !factor.is_finite() || factor < 0.0 {
            log::warn!(
                target: "gwe_lua",
                "gwe.trade.register_trader: `{key}.{section}` factor {factor} ignored (must be a finite non-negative number)"
            );
            continue;
        }
        out.insert(normalized, factor);
    }
    Ok(out)
}

/// Reads a `section -> count` Lua table (`nil` → empty map).
///
/// Plan 74 S1: the same trade key rule (non-empty, bounded, no duplicate
/// normalized names) and a count that fits `u32` apply before any state is
/// touched.
fn goods_map(args: &[ScriptValue]) -> ScriptResult<BTreeMap<String, u32>> {
    let mut out = BTreeMap::new();
    let Some(entry) = args.first().and_then(|def| def.table_get("goods")) else {
        return Ok(out);
    };
    if entry.is_nil() {
        return Ok(out);
    }
    let Some(entries) = entry.as_table() else {
        return Err(ScriptError::native(
            "gwe.trade.register_trader: `goods` must be a table",
        ));
    };
    for (section, value) in entries {
        let Some(section) = section.as_str() else {
            return Err(ScriptError::native(
                "gwe.trade.register_trader: `goods` keys must be item sections",
            ));
        };
        let count = value.as_i64().filter(|n| *n >= 0).ok_or_else(|| {
            ScriptError::native(format!(
                "gwe.trade.register_trader: `goods.{section}` must be a non-negative integer"
            ))
        })?;
        validate_trade_key("`goods` section", section)
            .map_err(|e| ScriptError::native(format!("gwe.trade.register_trader: {e}")))?;
        let normalized = section.trim().to_ascii_lowercase();
        if out.contains_key(&normalized) {
            return Err(ScriptError::native(format!(
                "gwe.trade.register_trader: `goods` repeats the section `{normalized}` in another case or with surrounding spaces"
            )));
        }
        let count = u32::try_from(count).map_err(|_| {
            ScriptError::native(format!(
                "gwe.trade.register_trader: `goods.{section}` count {count} exceeds the limit of {}",
                u32::MAX
            ))
        })?;
        out.insert(normalized, count);
    }
    Ok(out)
}

fn opt_number_arg(args: &[ScriptValue], key: &str, default: f32) -> f32 {
    args.first()
        .and_then(|def| def.table_get(key))
        .and_then(ScriptValue::as_f64)
        .map(|v| v as f32)
        .filter(|v| v.is_finite())
        .unwrap_or(default)
}

fn register_trader(shared: &SharedTrade, args: &[ScriptValue]) -> ScriptResult<ScriptValue> {
    let Some(def) = args.first() else {
        return Ok(fail_table(
            "gwe.trade.register_trader: expected a table".to_owned(),
        ));
    };
    let Some(id) = def.table_get("id").and_then(ScriptValue::as_str) else {
        return Ok(fail_table(
            "gwe.trade.register_trader: `id` must be a non-empty string".to_owned(),
        ));
    };
    if id.trim().is_empty() {
        return Ok(fail_table(
            "gwe.trade.register_trader: `id` must be a non-empty string".to_owned(),
        ));
    }
    if let Err(err) = validate_trade_key("`id`", id) {
        return Ok(fail_table(format!("gwe.trade.register_trader: {err}")));
    }
    let buy = factor_map(args, "buy")?;
    let sell = factor_map(args, "sell")?;
    let goods = goods_map(args)?;
    let trader = TraderDef::synthetic(
        id,
        buy,
        sell,
        goods,
        opt_number_arg(args, "condition_factor", 0.3),
        opt_number_arg(args, "discount_buy", 1.0),
        opt_number_arg(args, "discount_sell", 1.0),
    );
    // Plan 74 S1: the normalized definition obeys the same limits the save
    // writer and reader apply; the refusal names the field and nothing is
    // registered.
    if let Err(err) = validate_trader_def(&trader) {
        return Ok(fail_table(format!("gwe.trade.register_trader: {err}")));
    }
    if shared.register_trader(trader) {
        Ok(ScriptValue::Bool(true))
    } else {
        Ok(fail_table(format!(
            "gwe.trade.register_trader: invalid trader id `{id}` or the trader limit of {MAX_SAVE_TRADERS} is reached"
        )))
    }
}

/// Registers every `gwe.trade.*` native function on the VM.
pub(crate) fn register_natives(
    host: &Arc<dyn ScriptHost>,
    shared: &SharedTrade,
    inventory: &SharedInventory,
) -> Result<(), LuaApiError> {
    macro_rules! reg {
        ($name:literal, $func:ident) => {{
            let shared = shared.clone();
            host.register_fn($name, native(move |args| $func(&shared, args)))?;
        }};
    }
    reg!("gwe.trade._list_traders", list_traders);
    reg!("gwe.trade._trader", trader);
    reg!("gwe.trade._price", price);
    reg!("gwe.trade._stock", stock);
    reg!("gwe.trade._max_weight", max_weight);
    reg!("gwe.trade._set_max_weight", set_max_weight);
    reg!("gwe.trade._register_trader", register_trader);
    {
        let shared = shared.clone();
        let inventory = inventory.clone();
        host.register_fn(
            "gwe.trade._buy",
            native(move |args| buy(&shared, &inventory, args)),
        )?;
    }
    {
        let shared = shared.clone();
        let inventory = inventory.clone();
        host.register_fn(
            "gwe.trade._sell",
            native(move |args| sell(&shared, &inventory, args)),
        )?;
    }
    {
        let shared = shared.clone();
        let inventory = inventory.clone();
        host.register_fn("gwe.trade.instances", native(move |args| {
            let rows = match args.first() {
                None | Some(ScriptValue::Nil) => inventory.with_lock(|inv| {
                    inv.instances().filter(|v| v.slot.is_none()).map(instance_row).collect()
                }),
                _ => {
                    let trader = str_arg(args, 0, "trader")?;
                    let inner = shared.lock_loaded();
                    let rows = inner.market.buyback_items(trader).map(instance_row).collect();
                    rows
                }
            };
            Ok(array(rows))
        }))?;
    }
    {
        let shared = shared.clone();
        let inventory = inventory.clone();
        host.register_fn("gwe.trade._price_instance", native(move |args| {
            let trader = str_arg(args, 0, "trader")?;
            let id = str_arg(args, 1, "id")?.parse::<u64>()
                .map_err(|_| ScriptError::native("invalid instance ID"))?;
            let name = str_arg(args, 2, "side")?;
            let side = match name {
                "buy" => TradeSide::Buy,
                "sell" => TradeSide::Sell,
                _ => return Err(ScriptError::native("invalid trade side")),
            };
            let inner = shared.lock_loaded();
            let quote = inventory.with_lock(|inv| {
                inner.market.quote_instance(inv, inner.items.registry(), trader, id, side)
            });
            Ok(match quote {
                Ok((section, price)) => table(vec![
                    ("ok", ScriptValue::Bool(true)),
                    ("id", ScriptValue::Str(id.to_string())),
                    ("trader", ScriptValue::Str(trader.trim().to_ascii_lowercase())),
                    ("item", ScriptValue::Str(section)),
                    ("count", ScriptValue::Int(1)),
                    ("unit", ScriptValue::Int(price)),
                    ("total", ScriptValue::Int(price)),
                    ("side", ScriptValue::Str(name.to_owned())),
                ]),
                Err(err) => fail_table(err.to_string()),
            })
        }))?;
    }
    for (name, buying) in [("gwe.trade._buy_instance", true), ("gwe.trade._sell_instance", false)] {
        let shared = shared.clone();
        let inventory = inventory.clone();
        host.register_fn(name, native(move |args| {
            let trader = str_arg(args, 0, "trader")?;
            let id = str_arg(args, 1, "id")?.parse::<u64>()
                .map_err(|_| ScriptError::native("invalid instance ID"))?;
            let mut inner = shared.lock_loaded();
            let items = inner.items.clone();
            let limit = inner.effective_max_weight();
            let result = inventory.with_lock(|inv| {
                if buying {
                    inner.market.buy_instance(inv, items.registry(), trader, id, limit)
                } else {
                    inner.market.sell_instance(inv, items.registry(), trader, id)
                }
            });
            Ok(match result {
                Ok(receipt) => receipt_table(&receipt),
                Err(err) => fail_table(err.to_string()),
            })
        }))?;
    }
    Ok(())
}

/// Lua prelude of `gwe.trade.*` (evaluated once when the VM opens).
pub(crate) const TRADE_PRELUDE: &str = r#"
gwe = gwe or {}
gwe.trade = gwe.trade or {}

local trade = gwe.trade

local function trade_str(value, what, fname, level)
    if type(value) ~= "string" or not value:match("%S") then
        error(fname .. ": " .. what .. " must be a non-empty string", level or 3)
    end
    return value
end

local function trade_count(value, fname)
    if type(value) ~= "number" or value ~= math.floor(value) or value < 1 then
        error(fname .. ": count must be a positive integer", 3)
    end
    return value
end

local function trade_result(res, fname)
    if type(res) == "table" and res.ok then
        return res
    end
    return nil, (type(res) == "table" and res.err) or (fname .. " failed")
end

local function dispatch_money(res)
    if gwe.events and gwe.events._dispatch then
        gwe.events._dispatch("money_changed", { money = res.money })
    end
end

function trade.list_traders()
    return trade._list_traders()
end

function trade.trader(id)
    if type(id) ~= "string" then
        error("gwe.trade.trader: id must be a string", 2)
    end
    return trade._trader(id)
end

function trade.price(trader_id, item, count, side)
    trade_str(trader_id, "trader", "gwe.trade.price", 2)
    trade_str(item, "item", "gwe.trade.price", 2)
    local n = count
    if n == nil then
        n = 1
    end
    trade_count(n, "gwe.trade.price")
    if side ~= nil then
        if type(side) ~= "string" or (side ~= "buy" and side ~= "sell") then
            error("gwe.trade.price: side must be \"buy\" or \"sell\"", 2)
        end
    end
    return trade_result(trade._price(trader_id, item, n, side), "gwe.trade.price")
end

function trade.buy(trader_id, item, count)
    trade_str(trader_id, "trader", "gwe.trade.buy", 2)
    trade_str(item, "item", "gwe.trade.buy", 2)
    trade_count(count, "gwe.trade.buy")
    local res = trade._buy(trader_id, item, count)
    if type(res) == "table" and res.ok then
        dispatch_money(res)
        return res
    end
    return nil, (type(res) == "table" and res.err) or "gwe.trade.buy failed"
end

function trade.sell(trader_id, item, count)
    trade_str(trader_id, "trader", "gwe.trade.sell", 2)
    trade_str(item, "item", "gwe.trade.sell", 2)
    trade_count(count, "gwe.trade.sell")
    local res = trade._sell(trader_id, item, count)
    if type(res) == "table" and res.ok then
        dispatch_money(res)
        return res
    end
    return nil, (type(res) == "table" and res.err) or "gwe.trade.sell failed"
end

local function instance_transaction(fn, trader_id, id)
    local res = fn(trader_id, id)
    if not res.ok then return nil, res.err end
    res.id = id
    dispatch_money(res)
    return res
end

function trade.price_instance(trader_id, id, side)
    return trade_result(trade._price_instance(trader_id, id, side), "gwe.trade.price_instance")
end

function trade.buy_instance(trader_id, id)
    return instance_transaction(trade._buy_instance, trader_id, id)
end

function trade.sell_instance(trader_id, id)
    return instance_transaction(trade._sell_instance, trader_id, id)
end

function trade.stock(trader_id, item)
    trade_str(trader_id, "trader", "gwe.trade.stock", 2)
    trade_str(item, "item", "gwe.trade.stock", 2)
    return trade._stock(trader_id, item)
end

function trade.max_weight()
    return trade._max_weight()
end

function trade.set_max_weight(kg)
    if type(kg) ~= "number" then
        error("gwe.trade.set_max_weight: kg must be a number", 2)
    end
    return trade._set_max_weight(kg)
end

function trade.register_trader(def)
    if type(def) ~= "table" then
        error("gwe.trade.register_trader: expected a table", 2)
    end
    trade_str(def.id, "id", "gwe.trade.register_trader", 2)
    for _, key in ipairs({ "buy", "sell", "goods" }) do
        if def[key] ~= nil and type(def[key]) ~= "table" then
            error("gwe.trade.register_trader: " .. key .. " must be a table", 2)
        end
    end
    local res = trade._register_trader(def)
    if res == true then
        return true
    end
    return nil, (type(res) == "table" and res.err) or "gwe.trade.register_trader failed"
end
"#;

#[cfg(test)]
mod tests {
    use super::*;
    use gwe_items::{Inventory, ItemRegistry};

    #[test]
    fn shared_trade_is_empty_by_default_and_keeps_limits() {
        let shared = SharedTrade::empty();
        assert!(shared.is_empty());
        assert_eq!(shared.trader_count(), 0);
        assert!(shared.trader_ids().is_empty());
        assert!((shared.max_weight() - gwe_items::DEFAULT_MAX_WEIGHT).abs() < 1e-4);
        shared.set_max_weight(12.5);
        assert!((shared.max_weight() - 12.5).abs() < 1e-4);
        shared.set_max_weight(f32::NAN);
        assert!((shared.max_weight() - 12.5).abs() < 1e-4, "non-finite ignored");
        assert!(format!("{shared:?}").contains("SharedTrade"));
    }

    #[test]
    fn register_trader_seeds_stock_and_reports_unknown_lookups() {
        let items = SharedItems::new(ItemRegistry::empty());
        let shared = SharedTrade::new(items);
        let mut buy = BTreeMap::new();
        buy.insert("bread".to_owned(), 0.5f32);
        let mut goods = BTreeMap::new();
        goods.insert("bread".to_owned(), 4u32);
        let def = TraderDef::synthetic(
            "demo",
            buy.clone(),
            buy,
            goods,
            0.3,
            1.0,
            1.0,
        );
        assert!(shared.register_trader(def));
        assert_eq!(shared.trader_count(), 1);
        assert_eq!(shared.trader_ids(), vec!["demo".to_owned()]);
        assert!(!shared.is_empty());
        assert_eq!(shared.stock("demo", "bread"), 4);
        // No item registry: the price lookup reports an unknown item instead
        // of panicking.
        assert!(matches!(
            shared.quote("demo", "bread", 1, TradeSide::Buy),
            Err(TradeError::UnknownItem(_))
        ));
        let inventory = SharedInventory::new(Inventory::new());
        assert!(matches!(
            shared.buy(&inventory, "demo", "bread", 1),
            Err(TradeError::UnknownItem(_))
        ));
    }

    use gwe_save::{Reader, Writer};

    fn synthetic(id: &str, goods: &[(&str, u32)]) -> TraderDef {
        let goods: BTreeMap<String, u32> = goods
            .iter()
            .map(|(section, count)| ((*section).to_owned(), *count))
            .collect();
        TraderDef::synthetic(
            id,
            BTreeMap::new(),
            BTreeMap::new(),
            goods,
            0.3,
            1.0,
            1.0,
        )
    }

    fn encode(shared: &SharedTrade) -> Result<Vec<u8>, String> {
        let mut w = Writer::new();
        shared.encode_state(&mut w)?;
        Ok(w.into_vec())
    }

    /// Hand-built payload in the exact `write_trader_def` layout: feeds the
    /// reader states the live API can no longer create (plan 74 S1).
    fn payload(
        traders: &[(TraderDef, Vec<(String, u32)>)],
        override_weight: Option<f32>,
        market_max: f32,
    ) -> Vec<u8> {
        let mut w = Writer::new();
        match override_weight {
            Some(value) => {
                w.bool(true);
                w.f32(value);
            }
            None => w.bool(false),
        }
        w.f32(market_max);
        w.u32(traders.len() as u32);
        for (def, stock) in traders {
            write_trader_def(&mut w, def);
            w.u32(stock.len() as u32);
            for (section, count) in stock {
                w.str(section);
                w.u32(*count);
            }
        }
        w.into_vec()
    }

    fn lua_err(value: &ScriptValue) -> String {
        value
            .table_get("err")
            .and_then(ScriptValue::as_str)
            .unwrap_or("")
            .to_owned()
    }

    fn lua_def(id: &str, goods: Vec<(ScriptValue, ScriptValue)>) -> ScriptValue {
        table(vec![
            ("id", ScriptValue::Str(id.to_owned())),
            ("goods", ScriptValue::Table(goods)),
        ])
    }

    #[test]
    fn encode_state_refuses_over_long_keys_before_writing() {
        let items = SharedItems::new(ItemRegistry::empty());
        // Boundaries through the public registration: 255 / 256 bytes pass,
        // 257 / 258 bytes are refused at registration (plan 74 S1).
        for len in [255usize, 256] {
            let shared = SharedTrade::new(items.clone());
            assert!(shared.register_trader(synthetic(&"a".repeat(len), &[("bread", 4)])));
            assert!(encode(&shared).is_ok(), "trader id of {len} bytes encodes");
        }
        for len in [257usize, 258] {
            let shared = SharedTrade::new(items.clone());
            assert!(
                !shared.register_trader(synthetic(&"a".repeat(len), &[("bread", 4)])),
                "trader id of {len} bytes refused"
            );
            assert_eq!(shared.trader_count(), 0);
        }
        // Cyrillic: 128 chars = 256 bytes accepted, 129 chars = 258 bytes
        // refused.
        let shared = SharedTrade::new(items.clone());
        assert!(shared.register_trader(synthetic(&"я".repeat(128), &[("bread", 4)])));
        assert!(encode(&shared).is_ok());
        assert!(!shared.register_trader(synthetic(&"я".repeat(129), &[("bread", 4)])));
        assert_eq!(shared.trader_count(), 1);

        // A legacy / hand-built database can still hold an over-long key (the
        // database insert does not validate): the writer refuses it before a
        // single byte is written.
        for len in [257usize, 258] {
            let mut db = gwe_items::TradeDb::empty();
            db.insert_trader(synthetic(&"l".repeat(len), &[("bread", 4)]));
            let shared = SharedTrade::from_db(db, items.clone());
            let mut w = Writer::new();
            let err = shared.encode_state(&mut w).unwrap_err();
            assert!(
                err.contains("trader id") && err.contains(&len.to_string()) && err.contains("256"),
                "{err}"
            );
            assert!(w.is_empty(), "nothing written on refusal");
        }
        // An over-long / empty goods or stock section is refused the same way.
        for key in [
            "g".repeat(257),
            "я".repeat(129),
            "   ".to_owned(),
            String::new(),
        ] {
            let mut def = synthetic("legacy", &[]);
            def.goods.push(TradeGood {
                section: key.clone(),
                count: 1,
                probability: 1.0,
            });
            let mut db = gwe_items::TradeDb::empty();
            db.insert_trader(def);
            let shared = SharedTrade::from_db(db, items.clone());
            let mut w = Writer::new();
            let err = shared.encode_state(&mut w).unwrap_err();
            assert!(err.contains("trader 'legacy'"), "{key:?}: {err}");
            assert!(w.is_empty(), "nothing written on refusal");
        }
    }

    #[test]
    fn lua_register_trader_reports_the_field_for_bad_keys() {
        let items = SharedItems::new(ItemRegistry::empty());
        let shared = SharedTrade::new(items);

        // 257-byte id -> nil, err naming the field and the limit.
        let def = lua_def(
            &"i".repeat(257),
            vec![(ScriptValue::Str("bread".to_owned()), ScriptValue::Int(1))],
        );
        let res = register_trader(&shared, &[def]).expect("native call");
        let err = lua_err(&res);
        assert!(err.contains("`id`") && err.contains("257") && err.contains("256"), "{err}");
        // 256-byte id is accepted.
        let def = lua_def(
            &"j".repeat(256),
            vec![(ScriptValue::Str("bread".to_owned()), ScriptValue::Int(1))],
        );
        let res = register_trader(&shared, &[def]).expect("native call");
        assert_eq!(res.as_bool(), Some(true), "{res:?}");
        assert_eq!(shared.trader_count(), 1);

        // Cyrillic id: 129 chars = 258 bytes refused, nothing registered.
        let def = lua_def(
            &"я".repeat(129),
            vec![(ScriptValue::Str("bread".to_owned()), ScriptValue::Int(1))],
        );
        let res = register_trader(&shared, &[def]).expect("native call");
        let err = lua_err(&res);
        assert!(err.contains("258") && err.contains("256"), "{err}");
        assert_eq!(shared.trader_count(), 1);

        // Over-long goods section (257 bytes) keeps the source and the field.
        let def = lua_def("long_goods", vec![(ScriptValue::Str("g".repeat(257)), ScriptValue::Int(1))]);
        let err = format!("{}", register_trader(&shared, &[def]).unwrap_err());
        assert!(
            err.contains("gwe.trade.register_trader") && err.contains("goods") && err.contains("257"),
            "{err}"
        );
        assert_eq!(shared.trader_count(), 1);

        // Duplicate normalized goods sections (Bread / bread) are refused.
        let def = lua_def(
            "dup_goods",
            vec![
                (ScriptValue::Str("Bread".to_owned()), ScriptValue::Int(1)),
                (ScriptValue::Str("bread".to_owned()), ScriptValue::Int(2)),
            ],
        );
        let err = format!("{}", register_trader(&shared, &[def]).unwrap_err());
        assert!(err.contains("goods") && err.contains("bread"), "{err}");
        assert_eq!(shared.trader_count(), 1);

        // Empty goods section is refused (no longer silently skipped).
        let def = lua_def("empty_goods", vec![(ScriptValue::Str(String::new()), ScriptValue::Int(1))]);
        let err = format!("{}", register_trader(&shared, &[def]).unwrap_err());
        assert!(err.contains("goods") && err.contains("empty"), "{err}");
        assert_eq!(shared.trader_count(), 1);
    }

    #[test]
    fn decode_state_refuses_bad_keys_and_keeps_the_live_market() {
        let items = SharedItems::new(ItemRegistry::empty());
        let shared = SharedTrade::new(items);
        assert!(shared.register_trader(synthetic("live", &[("bread", 3)])));
        shared.set_max_weight(42.0);
        let before = (shared.trader_ids(), shared.stock("live", "bread"));

        let good = synthetic("loaded", &[("bread", 5)]);
        let cases: Vec<(Vec<u8>, &str)> = vec![
            // Trader id 257 bytes / 258 bytes (Cyrillic).
            (
                payload(
                    &[(synthetic(&"a".repeat(257), &[]), vec![])],
                    None,
                    50.0,
                ),
                "trader 0 id",
            ),
            (
                payload(
                    &[(synthetic(&"я".repeat(129), &[]), vec![])],
                    None,
                    50.0,
                ),
                "258",
            ),
            // Empty id.
            (payload(&[(synthetic("", &[]), vec![])], None, 50.0), "trader id"),
            // Stock section 257 bytes / 258 bytes (Cyrillic) on the last trader.
            (
                payload(
                    &[
                        (good.clone(), vec![("bread".to_owned(), 1)]),
                        (synthetic("second", &[]), vec![("s".repeat(257), 1)]),
                    ],
                    None,
                    50.0,
                ),
                "stock item 0",
            ),
            (
                payload(
                    &[(synthetic("second", &[]), vec![("я".repeat(129), 1)])],
                    None,
                    50.0,
                ),
                "258",
            ),
            // Empty stock section.
            (
                payload(
                    &[(synthetic("second", &[]), vec![("   ".to_owned(), 1)])],
                    None,
                    50.0,
                ),
                "must not be empty",
            ),
            // Duplicate trader id (same name in another case).
            (
                payload(
                    &[
                        (synthetic("dup", &[]), vec![]),
                        (synthetic("DUP", &[]), vec![]),
                    ],
                    None,
                    50.0,
                ),
                "repeats the id",
            ),
            // Duplicate normalized stock sections on one trader.
            (
                payload(
                    &[(
                        synthetic("second", &[]),
                        vec![("bread".to_owned(), 1), ("Bread".to_owned(), 2)],
                    )],
                    None,
                    50.0,
                ),
                "duplicate stock section",
            ),
        ];
        for (bytes, expected) in cases {
            let err = shared
                .decode_state(&mut Reader::new(&bytes))
                .expect_err("payload must be refused");
            assert!(err.contains("trade:"), "{err}");
            assert!(err.contains(expected), "expected '{expected}' in: {err}");
            assert_eq!(
                (shared.trader_ids(), shared.stock("live", "bread")),
                before.clone(),
                "live market must be unchanged after a refused payload"
            );
            assert!((shared.max_weight() - 42.0).abs() < 1e-4, "carry limit unchanged");
        }
        // The control payload loads and replaces the live market.
        let bytes = payload(&[(good, vec![("bread".to_owned(), 5)])], None, 50.0);
        shared
            .decode_state(&mut Reader::new(&bytes))
            .expect("valid payload");
        assert_eq!(shared.trader_ids(), vec!["loaded".to_owned()]);
        assert_eq!(shared.stock("loaded", "bread"), 5);
        assert_eq!(shared.stock("live", "bread"), 0);
    }

    #[test]
    fn decode_encode_roundtrip_on_an_empty_market_matches() {
        let items = SharedItems::new(ItemRegistry::empty());
        let source = SharedTrade::new(items.clone());
        assert!(source.register_trader(synthetic("alpha", &[("bread", 4), ("medkit", 1)])));
        assert!(source.register_trader(synthetic("beta", &[("vodka", 2)])));
        source.set_max_weight(61.5);
        let bytes = encode(&source).expect("encode");

        let target = SharedTrade::new(items);
        target
            .decode_state(&mut Reader::new(&bytes))
            .expect("decode");
        assert_eq!(target.trader_ids(), source.trader_ids());
        assert_eq!(target.stock("alpha", "bread"), 4);
        assert_eq!(target.stock("alpha", "medkit"), 1);
        assert_eq!(target.stock("beta", "vodka"), 2);
        assert!((target.max_weight() - 61.5).abs() < 1e-4);
        // Re-encoding the restored state yields the same payload.
        assert_eq!(encode(&target).expect("re-encode"), bytes);
    }

    #[test]
    fn decode_state_replaces_the_whole_market_atomically() {
        let items = SharedItems::new(ItemRegistry::empty());
        let shared = SharedTrade::new(items.clone());
        // A: bread 4, medkit 1, carry override 60.
        assert!(shared.register_trader(synthetic("a", &[("bread", 4), ("medkit", 1)])));
        shared.set_max_weight(60.0);
        let saved_a = encode(&shared).expect("encode A");

        // B: `a` now has 2 breads and a second synthetic trader `b` exists.
        assert!(shared.register_trader(synthetic("a", &[("bread", 2)])));
        assert!(shared.register_trader(synthetic("b", &[("bread", 2)])));
        shared.set_max_weight(15.0);
        assert_eq!(shared.trader_ids(), vec!["a".to_owned(), "b".to_owned()]);
        assert_eq!(shared.stock("a", "bread"), 2);

        // Load A back into the same live market: only A remains, with its own
        // stock (missing positions are gone) and its own carry limit.
        shared
            .decode_state(&mut Reader::new(&saved_a))
            .expect("load A");
        assert_eq!(shared.trader_ids(), vec!["a".to_owned()]);
        assert_eq!(shared.stock("a", "bread"), 4);
        assert_eq!(shared.stock("a", "medkit"), 1);
        assert_eq!(shared.stock("b", "bread"), 0, "trader B is gone");
        assert!((shared.max_weight() - 60.0).abs() < 1e-4);

        // A failure in the last trader of the payload changes nothing: the
        // first (valid) trader of the payload must not leak into the market.
        shared.set_max_weight(33.0);
        let before = (
            shared.trader_ids(),
            shared.stock("a", "bread"),
            shared.stock("a", "medkit"),
        );
        let bad = payload(
            &[
                (synthetic("new_one", &[("bread", 9)]), vec![("bread".to_owned(), 9)]),
                (synthetic("new_two", &[]), vec![("s".repeat(257), 1)]),
            ],
            Some(77.0),
            70.0,
        );
        assert!(shared.decode_state(&mut Reader::new(&bad)).is_err());
        assert_eq!(
            (
                shared.trader_ids(),
                shared.stock("a", "bread"),
                shared.stock("a", "medkit"),
            ),
            before,
            "failed load leaves the market untouched"
        );
        assert_eq!(shared.stock("new_one", "bread"), 0);
        assert!((shared.max_weight() - 33.0).abs() < 1e-4);
    }

    #[test]
    fn reset_to_configs_rebuilds_the_initial_state_with_a_config_source() {
        let items = SharedItems::new(ItemRegistry::empty());
        // Host-supplied database without a config source: cannot be reset.
        let host = SharedTrade::new(items.clone());
        assert!(host.register_trader(synthetic("x", &[("bread", 1)])));
        assert!(!host.reset_to_configs());
        assert_eq!(host.trader_ids(), vec!["x".to_owned()]);

        // Lazy handle on a missing root: reset drops synthetic traders and the
        // carry-limit override, back to the (empty) config state.
        let root = std::env::temp_dir().join(format!(
            "gwe-trade-reset-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        let lazy = SharedTrade::lazy(crate::configs::LazyConfigs::new(&root), items);
        assert!(lazy.register_trader(synthetic("syn", &[("bread", 3)])));
        lazy.set_max_weight(70.0);
        assert!(lazy.reset_to_configs());
        assert!(lazy.is_empty());
        assert!((lazy.max_weight() - gwe_items::DEFAULT_MAX_WEIGHT).abs() < 1e-4);
        // A second reset is still possible (the config source is kept).
        assert!(lazy.register_trader(synthetic("syn2", &[("bread", 1)])));
        assert!(lazy.reset_to_configs());
        assert!(lazy.is_empty());
    }
}
