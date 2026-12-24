//! Trader / trade profile view (`configs/misc/trade/**`, `trader.ltx`).
//!
//! Real format (GlobalWar / Call of Chernobyl):
//!
//! * every `misc/trade/trade_*.ltx` (and the other trader files) starts with
//!   `#include "profiles\profiles.ltx"` (and `supplies_addons.ltx`) and defines
//!   exactly one `[trader]` section with the trader parameters:
//!   `buy_condition`, `sell_condition`, `buy_item_condition_factor`,
//!   `buy_supplies`, `price_profile`, `discounts`;
//! * the same file defines `[supplies_*]` sections that list the resupply
//!   assortment as `item_section = count, probability` (and inherit
//!   `supplies_addons_*` roles from `supplies_addons.ltx` which are empty in
//!   the base and patched by addons);
//! * `misc/trade/profiles/**` defines shared price lists
//!   (`[buy_*]` / `[sell_*]`: `item_section = price, probability`) and
//!   `[discount_*]` sections (`buy = 1.0`, `sell = 0.98`);
//! * `[buy_condition_*]` / `[sell_condition_*]` sections only inherit the
//!   item lists (`buy_sell_base`, `buy_weapons`, ...), so the resolver turns
//!   them into the concrete item whitelists of a trader.
//!
//! Because every trader file re-declares `[trader]` and `[supplies_generic]`
//! the global merged section map cannot hold them; trade files are kept as
//! per-file snapshots and resolved against the global map for `base` lookups.

use std::collections::BTreeMap;

use gwe_assets::LtxSection;

use crate::raw::{clean_value, lookup, parse_f32, resolve_items, section as section_of, SectionMap};

/// Own sections of one trade file (as parsed from that file, includes not
/// merged) — needed because `[trader]` / `[supplies_generic]` repeat in every
/// trader file.
#[derive(Debug, Clone, Default)]
pub(crate) struct TradeFileSnapshot {
    pub file: String,
    pub sections: Vec<LtxSection>,
}

/// One assortment entry of a `[supplies_*]` section.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct TradeEntry {
    /// Section the entry was declared in (`supplies_generic`, ...).
    pub section: String,
    /// Item section name (lower-case).
    pub item: String,
    /// Number of items the trader receives (`count`, first value).
    pub count: Option<f32>,
    /// Spawn probability (`probability`, second value).
    pub probability: Option<f32>,
}

/// Typed view of one trader file.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct TradeDef {
    /// Trade id: the file stem (lower-case), e.g. `trade_barman`.
    pub section: String,
    /// Path of the file relative to `configs/`, e.g. `misc/trade/trade_barman.ltx`.
    pub file: String,
    /// Name of the trader section (`trader`).
    pub trader_section: String,
    /// `buy_condition` value (section name of the buy whitelist).
    pub buy_condition: Option<String>,
    /// `sell_condition` value (section name of the sell whitelist).
    pub sell_condition: Option<String>,
    /// `buy_item_condition_factor` (0.3 in the base).
    pub buy_item_condition_factor: Option<f32>,
    /// `buy_supplies` value: section with the resupply assortment.
    pub buy_supplies: Option<String>,
    /// `price_profile` value as written in the config (`barman`, `all`, ...).
    pub price_profile: Option<String>,
    /// Discount section names parsed from `discounts` (leading
    /// `{= functor}` prefixes stripped, lower-case).
    pub discounts: Vec<String>,
    /// Raw `discounts` value (functor expressions kept).
    pub discounts_raw: Option<String>,
    /// Assortment entries of the own `[supplies_*]` sections of this file.
    pub entries: Vec<TradeEntry>,
    /// Own non-trader section names (usually `supplies_generic`).
    pub supply_sections: Vec<String>,
}

/// One item entry of a shared price / condition list.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct TradeProfileEntry {
    /// Item section name (lower-case).
    pub item: String,
    /// Price factor (`price`), `None` for whitelist entries without a value.
    pub price: Option<f32>,
    /// Probability (`probability`), `None` when absent.
    pub probability: Option<f32>,
}

/// Typed view of a `[buy_*]` / `[sell_*]` profile section
/// (`profiles/*.ltx` and `profiles/modded/*.ltx`), with inheritance resolved.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct TradeProfileDef {
    /// Section name (lower-case).
    pub section: String,
    /// Path of the file relative to `configs/`.
    pub file: String,
    /// Resolved items sorted by item name.
    pub entries: Vec<TradeProfileEntry>,
}

/// Typed view of a `[discount_*]` section.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct DiscountDef {
    /// Section name (lower-case).
    pub section: String,
    /// Path of the file relative to `configs/`.
    pub file: String,
    /// `buy` multiplier.
    pub buy: Option<f32>,
    /// `sell` multiplier.
    pub sell: Option<f32>,
}

/// Resolves `key` inside one per-file section, falling back to global `base`
/// sections (in reverse base order, like the parser).
fn owner_lookup<'a>(sections: &'a SectionMap, sec: &'a LtxSection, key: &str) -> Option<&'a str> {
    if let Some(v) = sec.get(key) {
        return Some(v);
    }
    for base in sec.base.iter().rev() {
        if *base == sec.name {
            continue;
        }
        if let Some(v) = lookup(sections, base, key) {
            return Some(v);
        }
    }
    None
}

fn owner_owned(sections: &SectionMap, sec: &LtxSection, key: &str) -> Option<String> {
    let v = clean_value(owner_lookup(sections, sec, key)?);
    if v.is_empty() {
        None
    } else {
        Some(v.to_owned())
    }
}

fn file_stem(file: &str) -> &str {
    let name = file.rsplit('/').next().unwrap_or(file);
    name.strip_suffix(".ltx").unwrap_or(name)
}

/// Splits a `price, probability` value.
fn split_pair(raw: &str) -> (Option<f32>, Option<f32>) {
    let cleaned = clean_value(raw);
    if cleaned.is_empty() {
        return (None, None);
    }
    let mut parts = cleaned.split(',');
    let first = parts.next().unwrap_or("").trim();
    let second = parts.next().map(|p| p.trim());
    let price = first
        .split_whitespace()
        .next()
        .unwrap_or("")
        .parse::<f32>()
        .ok()
        .filter(|v| v.is_finite());
    let probability = second
        .and_then(|p| p.split_whitespace().next())
        .and_then(|p| p.parse::<f32>().ok())
        .filter(|v| v.is_finite());
    (price, probability)
}

/// Parses the `discounts` value: comma separated `{= functor} section` tokens.
fn parse_discounts(raw: &str) -> Vec<String> {
    let mut out = Vec::new();
    for part in raw.split(',') {
        let p = part.trim();
        if p.is_empty() {
            continue;
        }
        let rest = if p.starts_with('{') {
            match p.find('}') {
                Some(close) => p[close + 1..].trim(),
                None => p,
            }
        } else {
            p
        };
        let name = clean_value(rest).to_ascii_lowercase();
        if !name.is_empty() {
            out.push(name);
        }
    }
    out
}

/// Resolves the assortment of one `[supplies_*]` section of a trade file
/// together with its `base` sections: bases are looked up in the per-file
/// snapshot first (a base declared in the same file) and then in the global
/// section map (`supplies_addons_*` comes from `supplies_addons.ltx`, an
/// include of the trade file), later bases override earlier ones and own keys
/// override every base. `out` maps the lower-case item to
/// `(declaring_section, raw_value)`.
fn collect_supply_entries(
    sections: &SectionMap,
    snapshot: &BTreeMap<&str, &LtxSection>,
    name: &str,
    visited: &mut Vec<String>,
    out: &mut BTreeMap<String, (String, String)>,
) {
    if visited.iter().any(|seen| seen == name) {
        return;
    }
    let Some(sec) = snapshot
        .get(name)
        .copied()
        .or_else(|| section_of(sections, name))
    else {
        return;
    };
    visited.push(name.to_owned());
    for base in &sec.base {
        if base != name {
            collect_supply_entries(sections, snapshot, base, visited, out);
        }
    }
    for (key, value) in &sec.items {
        let item = clean_value(key).to_ascii_lowercase();
        if item.is_empty() {
            continue;
        }
        out.insert(item, (sec.name.clone(), value.clone()));
    }
    visited.pop();
}

/// Builds trader definitions from the per-file snapshots.
pub(crate) fn build_trades(
    sections: &SectionMap,
    snapshots: &[TradeFileSnapshot],
) -> BTreeMap<String, TradeDef> {
    let mut out = BTreeMap::new();
    for snap in snapshots {
        let Some(trader) = snap.sections.iter().find(|s| s.name == "trader") else {
            continue;
        };
        let id = file_stem(&snap.file).to_ascii_lowercase();
        let mut snapshot_by_name: BTreeMap<&str, &LtxSection> = BTreeMap::new();
        for sec in &snap.sections {
            snapshot_by_name.entry(sec.name.as_str()).or_insert(sec);
        }
        let mut entries = Vec::new();
        let mut supply_sections = Vec::new();
        for sec in &snap.sections {
            if sec.name == "trader" {
                continue;
            }
            supply_sections.push(sec.name.clone());
            // Own keys + inherited `base` sections (`[supplies_generic]:
            // supplies_addons_all,...`): the resolved assortment includes the
            // goods addons put into `[supplies_addons_*]`.
            let mut resolved: BTreeMap<String, (String, String)> = BTreeMap::new();
            let mut visited = Vec::new();
            collect_supply_entries(
                sections,
                &snapshot_by_name,
                sec.name.as_str(),
                &mut visited,
                &mut resolved,
            );
            for (item, (declared_in, raw)) in resolved {
                let (count, probability) = split_pair(&raw);
                entries.push(TradeEntry {
                    section: declared_in,
                    item,
                    count,
                    probability,
                });
            }
        }
        let discounts_raw = owner_lookup(sections, trader, "discounts")
            .map(clean_value)
            .filter(|s| !s.is_empty())
            .map(|s| s.to_owned());
        let discounts = discounts_raw
            .as_deref()
            .map(parse_discounts)
            .unwrap_or_default();
        let def = TradeDef {
            section: id.clone(),
            file: snap.file.clone(),
            trader_section: trader.name.clone(),
            buy_condition: owner_owned(sections, trader, "buy_condition"),
            sell_condition: owner_owned(sections, trader, "sell_condition"),
            buy_item_condition_factor: owner_lookup(sections, trader, "buy_item_condition_factor")
                .and_then(parse_f32),
            buy_supplies: owner_owned(sections, trader, "buy_supplies"),
            price_profile: owner_owned(sections, trader, "price_profile"),
            discounts,
            discounts_raw,
            entries,
            supply_sections,
        };
        out.insert(id, def);
    }
    out
}

/// Builds shared price / condition profiles and discount tables.
pub(crate) fn build_profiles(
    sections: &SectionMap,
    profile_sections: &[(String, String)],
) -> (
    BTreeMap<String, TradeProfileDef>,
    BTreeMap<String, DiscountDef>,
) {
    let mut profiles = BTreeMap::new();
    let mut discounts = BTreeMap::new();
    for (name, file) in profile_sections {
        if name.starts_with("discount_") {
            if discounts.contains_key(name) {
                continue;
            }
            discounts.insert(
                name.clone(),
                DiscountDef {
                    section: name.clone(),
                    file: file.clone(),
                    buy: lookup(sections, name, "buy").and_then(parse_f32),
                    sell: lookup(sections, name, "sell").and_then(parse_f32),
                },
            );
        } else if name.starts_with("buy_") || name.starts_with("sell_") {
            if profiles.contains_key(name) {
                continue;
            }
            let resolved = resolve_items(sections, name);
            let entries = resolved
                .into_iter()
                .filter_map(|(item, raw)| {
                    let item = item.trim().to_ascii_lowercase();
                    if item.is_empty() {
                        return None;
                    }
                    let (price, probability) = split_pair(&raw);
                    Some(TradeProfileEntry {
                        item,
                        price,
                        probability,
                    })
                })
                .collect();
            profiles.insert(
                name.clone(),
                TradeProfileDef {
                    section: name.clone(),
                    file: file.clone(),
                    entries,
                },
            );
        }
    }
    (profiles, discounts)
}
