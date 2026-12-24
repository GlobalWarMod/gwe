//! `gwe-items` — X-Ray / GlobalWar item definitions, inventory and
//! `level.spawn` item list (wave 15B).
//!
//! # Model
//!
//! * [`ItemRegistry::load`] parses the game's item configs
//!   (`configs/system.ltx`, `configs/weapons/*.ltx`, `configs/misc/items/*.ltx`,
//!   `configs/misc/outfit/*.ltx`; `#include` directives are expanded and
//!   section inheritance `[section]:base` is resolved across files) into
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
//!
//! All data types are plain-old-data (no GPU / engine references) so the
//! crate is reusable by `gwe-app`, `gwe-lua-api` and headless tests.

#![forbid(unsafe_code)]
#![warn(missing_docs)]

mod inventory;
mod registry;
mod spawn_items;

pub use inventory::{Inventory, InvEntry};
pub use registry::{
    ItemDef, ItemKind, ItemRegistry, OutfitStats, RegistryStats, WeaponStats,
};
pub use spawn_items::{items_from_spawn, WorldItem};
