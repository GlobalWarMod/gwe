//! `gwe-items` — X-Ray / GlobalWar item definitions, inventory and
//! `level.spawn` item list (wave 15B).
//!
//! # Model
//!
//! * [`ItemRegistry::load`] builds a view of [`gwe_configs::ConfigDb`]
//!   including the system graph and supplementary item roots. The same
//!   immutable generation supplies Lua and equipment with all resolved
//!   [`ItemDef`]s. Broken sections / unparsable numbers are collected in
//!   [`ItemRegistry::warnings`], never a panic; a missing root yields an empty
//!   registry.
//! * [`Inventory`] is the player's (or any container's) item list plus the
//!   money wallet: [`Inventory::add`], [`Inventory::remove`],
//!   [`Inventory::count`], [`Inventory::total_weight`], [`Inventory::money`],
//!   `add_money` / `spend_money` / `set_money`.
//! * [`items_from_spawn`] turns the spawn objects of a `level.spawn` file
//!   (sections that resolve to an [`ItemDef`]) into [`WorldItem`]s that the
//!   application can draw, pick up and hide.
//! * [`TradeDb`] / [`TradeMarket`] — trader definitions from
//!   `configs/misc/trade/**` (assortment, price whitelists, discounts) and
//!   transactional `buy` / `sell` against an [`Inventory`].
//! * [`EquipmentDb`] / [`EquipmentState`] — outfit stats, engine slots,
//!   equip / unequip, upgrade installation and derived [`EquipmentStats`].
//! * [`hud`] — HUD profiles / hand slots / `hud_item_measures` / anchors and
//!   laser (ЛЦУ) metadata with a tolerant parser of the real GW configs.
//! * [`UpgradeCatalog`] — upgrade nodes, groups, effect stat deltas and
//!   technician availability tables (`configs/misc/upgrade_infos/**`).
//!
//! All data types are plain-old-data (no GPU / engine references) so the
//! crate is reusable by `gwe-app`, `gwe-lua-api` and headless tests.

#![forbid(unsafe_code)]
#![warn(missing_docs)]

mod equipment;
mod inventory;
mod registry;
mod spawn_items;
mod trade;
mod upgrades;

pub mod attachment;
pub mod hud;
pub mod entry_registry;
pub use entry_registry::{item_value, weapon_value, ItemRegistries};

pub use equipment::{
    slot_from_config, slot_name, EquipError, EquipOutcome, EquippedItem, EquipmentDb,
    EquipmentDbStats, EquipmentState, EquipmentStats, OutfitInfo, Protection, UpgradeReceipt,
    is_belt_slot, BACKPACK_SLOT, BASE_MAX_WEIGHT, OUTFIT_SLOT, SLOT_COUNT,
};
pub use inventory::{Inventory, InvEntry, ItemInstance};
pub use registry::{
    ConsumableEffects,
    ItemDef, ItemKind, ItemRegistry, OutfitStats, RegistryStats, WeaponStats,
};
pub use spawn_items::{
    items_from_spawn, items_from_spawn_checked, SpawnItemIssue, SpawnItemIssueKind, SpawnItems,
    WorldItem, NO_PARENT,
};
pub use trade::{
    TradeDb, TradeDbStats, TradeError, TradeGood, TradeMarket, TradeReceipt, TradeSide, TraderDef,
    DEFAULT_MAX_WEIGHT, MAX_PRICE, MAX_STOCK_ENTRIES, MAX_TRADERS, MAX_TRADE_KEY_BYTES,
    MAX_TRADER_LIST_ENTRIES, validate_trade_key, validate_trader_def,
};
pub use upgrades::{UpgradeCatalog, UpgradeCatalogStats, UpgradeSpec};

/// X-Ray class codes for native and scripted artefacts.
pub fn is_artefact_class(class: &str) -> bool {
    matches!(class.trim().to_ascii_uppercase().as_str(), "ARTEFACT" | "SCRPTART")
}
