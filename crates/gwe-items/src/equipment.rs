//! Equipment: inventory slots, outfit stats (`configs/misc/outfit/*`), items
//! with a `slot` key (weapons, outfits, backpacks, ...) and the runtime
//! [`EquipmentState`] (equip / unequip / upgrades / derived stats).
//!
//! # Data source
//!
//! [`EquipmentDb`] is built from a [`gwe_configs::ConfigDb`]:
//!
//! * every section with a `slot` key gets an engine slot id — the configs use
//!   the SoC `slot` numbering, the engine maps it with `base_slot_id = slot + 1`
//!   (`xray-16/src/xrGame/inventory_item.cpp:109`, `inventory_space.h`):
//!   `0` none, `1` knife, `2` pistol, `3` rifle, `4` grenade, `5` binocular,
//!   `6` bolt, `7` outfit, `8` PDA, `9` detector, `10` torch, `11` artefact,
//!   `12` helmet, `13` backpack;
//! * every section whose resolved `class` maps to [`ItemKind::Outfit`] and
//!   which has an `inv_name` becomes an [`OutfitInfo`]: weight, cost, slot,
//!   `additional_inventory_weight2` (extra carry kg), protection values
//!   (`*_protection`, `hit_fraction_actor`), the `immunities_sect` section
//!   (`*_immunity` values), `upgrades` groups and `installed_upgrades`;
//! * every section listing `upgrades = up_gr_*` keeps its supported groups
//!   (outfits and weapons share the mechanism);
//! * the upgrade catalog ([`UpgradeCatalog`]): nodes, groups, effect stat
//!   deltas and technician availability tables.
//!
//! # Runtime model
//!
//! [`EquipmentState`] holds `slot -> item section` plus the upgrade nodes
//! installed on each item. All mutating calls take the actor [`Inventory`] and
//! are transactional: validation first, then the change is applied to a clone
//! of the inventory which is committed only when every check passed, so a
//! failed equip / upgrade never loses items or money.
//!
//! Upgrades are checked against the real group chain: an item supports the
//! groups in its `upgrades` list; installing a node unlocks the groups listed
//! in its `effects`; a node is available when it is an element of any unlocked
//! group. Script functors (`precondition_functor`, `effect_functor`,
//! `prereq_functor`) are recorded as [`UpgradeSpec::has_script_hooks`] but not
//! evaluated from Rust; technician availability tables
//! (`misc/upgrade_infos/`) are exposed as data only.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::path::Path;
use std::time::Instant;

use gwe_configs::ConfigDb;

use crate::trade::DEFAULT_MAX_WEIGHT;
use crate::upgrades::{UpgradeCatalog, UpgradeCatalogStats, UpgradeSpec};
use crate::{Inventory, ItemKind, ItemRegistry};

/// Base actor carry limit in kg (`DEFAULT_MAX_WEIGHT` of the trade layer).
pub const BASE_MAX_WEIGHT: f32 = DEFAULT_MAX_WEIGHT;
/// Engine slot id of the outfit (`OUTFIT_SLOT`, `inventory_space.h`).
pub const OUTFIT_SLOT: u8 = 7;
/// Engine slot id of the backpack (`BACKPACK_SLOT`).
pub const BACKPACK_SLOT: u8 = 13;
/// Number of engine slots (`SLOTS_COUNT`): valid slot ids are
/// `1..SLOTS_COUNT`, `0` means "no slot".
pub const SLOT_COUNT: u8 = 14;

// Keep the original artefact slot and reserve additional save-compatible IDs.
const BELT_SLOTS: [u8; 16] = [11, 14, 15, 16, 17, 18, 19, 20, 21, 22, 23, 24, 25, 26, 27, 28];

pub(crate) fn valid_equipped_slot(slot: u8) -> bool {
    (1..SLOT_COUNT).contains(&slot) || BELT_SLOTS.contains(&slot)
}

pub fn is_belt_slot(slot: u8) -> bool {
    BELT_SLOTS.contains(&slot)
}

/// Maps a config `slot` value (SoC numbering, `-1` = no slot) to the engine
/// slot id (`base_slot_id = slot + 1`, `inventory_item.cpp:111`).
///
/// Returns `None` when the mapped id is outside `1..SLOT_COUNT`. The GW
/// configs mark food / medical items with `slot = 13` (the engine quick-use
/// marker), which maps to `14` and is therefore not a real equip slot.
pub fn slot_from_config(raw: i64) -> Option<u8> {
    let slot = raw.saturating_add(1);
    if (1..i64::from(SLOT_COUNT)).contains(&slot) {
        Some(slot as u8)
    } else {
        None
    }
}

/// Human-readable engine slot name (`"outfit"`, `"backpack"`, ...).
pub fn slot_name(slot: u8) -> &'static str {
    match slot {
        0 => "none",
        1 => "knife",
        2 => "pistol",
        3 => "rifle",
        4 => "grenade",
        5 => "binocular",
        6 => "bolt",
        7 => "outfit",
        8 => "pda",
        9 => "detector",
        10 => "torch",
        11 => "artefact",
        12 => "helmet",
        13 => "backpack",
        _ if is_belt_slot(slot) => "artefact",
        _ => "other",
    }
}

/// Outfit protection values (config units as written; `hit_fraction_actor`
/// defaults to `1.0` = no damage reduction when the key is absent).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Protection {
    /// `burn_protection`.
    pub burn: f32,
    /// `shock_protection`.
    pub shock: f32,
    /// `radiation_protection`.
    pub radiation: f32,
    /// `chemical_burn_protection`.
    pub chemical_burn: f32,
    /// `telepatic_protection`.
    pub telepatic: f32,
    /// `strike_protection`.
    pub strike: f32,
    /// `explosion_protection`.
    pub explosion: f32,
    /// `wound_protection`.
    pub wound: f32,
    /// `fire_wound_protection`.
    pub fire_wound: f32,
    /// `hit_fraction_actor` (fraction of the hit damage that passes through;
    /// lower is better, `1.0` = no armour).
    pub hit_fraction_actor: f32,
}

impl Default for Protection {
    fn default() -> Self {
        Self {
            burn: 0.0,
            shock: 0.0,
            radiation: 0.0,
            chemical_burn: 0.0,
            telepatic: 0.0,
            strike: 0.0,
            explosion: 0.0,
            wound: 0.0,
            fire_wound: 0.0,
            hit_fraction_actor: 1.0,
        }
    }
}

/// Parsed outfit / armour definition.
#[derive(Clone, Debug, PartialEq)]
pub struct OutfitInfo {
    /// Section name (lower-case).
    pub section: String,
    /// `inv_name` localization id.
    pub name_id: String,
    /// `inv_weight` in kg.
    pub weight: f32,
    /// `cost` in roubles.
    pub cost: i64,
    /// Engine slot id (usually [`OUTFIT_SLOT`] = 7, backpacks 13).
    pub slot: u8,
    /// Extra carry weight in kg (`additional_inventory_weight2`, fallback
    /// `additional_inventory_weight`).
    pub max_weight_bonus: f32,
    /// Protection values.
    pub protection: Protection,
    /// `immunities_sect` section name.
    pub immunities_sect: Option<String>,
    /// Immunity values resolved from `immunities_sect` (`*_immunity` keys).
    pub immunities: BTreeMap<String, f32>,
    /// Supported upgrade groups (`upgrades = up_gr_*`).
    pub upgrade_groups: Vec<String>,
    /// Upgrades installed by default (`installed_upgrades = up_*`).
    pub installed_upgrades: Vec<String>,
    /// `upgrade_scheme` UI scheme id.
    pub upgrade_scheme: Option<String>,
    /// `artefact_count` (artefact slots).
    pub artefact_count: u32,
    /// `control_inertion_factor`.
    pub control_inertion_factor: f32,
    /// `power_loss`.
    pub power_loss: f32,
    /// `ef_equipment_type` (outfit class tier, `3`..`9`).
    pub equipment_type: Option<i32>,
    /// Whether the outfit allows a helmet (`helmet_avaliable`).
    pub helmet_available: bool,
}

/// Counters of [`EquipmentDb`].
#[derive(Clone, Debug, Default, PartialEq)]
pub struct EquipmentDbStats {
    /// Number of outfit definitions.
    pub outfits: usize,
    /// Number of sections with an engine slot.
    pub slotted_items: usize,
    /// Number of sections listing upgrade groups.
    pub upgradable_items: usize,
    /// Upgrade catalog counters.
    pub upgrades: UpgradeCatalogStats,
    /// Warnings collected while building the database.
    pub warnings: usize,
    /// Load time in milliseconds.
    pub load_ms: f64,
}

/// Equipment database: outfits, item slots and the upgrade catalog.
#[derive(Clone, Debug, Default)]
pub struct EquipmentDb {
    outfits: BTreeMap<String, OutfitInfo>,
    slots: BTreeMap<String, u8>,
    supported_groups: BTreeMap<String, Vec<String>>,
    upgrades: UpgradeCatalog,
    warnings: Vec<String>,
    stats: EquipmentDbStats,
}

impl EquipmentDb {
    /// Empty database.
    pub fn empty() -> Self {
        Self::default()
    }

    /// Loads the database from `root` via [`ConfigDb::load`]. Never panics;
    /// config errors end up in [`EquipmentDb::warnings`].
    pub fn load(root: &Path) -> Self {
        let _z = gwe_profiler::zone!("items/load_equipment");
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

    /// Builds the database from an already loaded [`ConfigDb`].
    pub fn from_config(configs: &ConfigDb) -> Self {
        let mut db = Self {
            upgrades: UpgradeCatalog::from_config(configs),
            ..Self::default()
        };
        for name in configs.section_names() {
            let section = name.to_ascii_lowercase();
            let kind = configs
                .class_of(&section)
                .map(ItemKind::from_class)
                .unwrap_or(ItemKind::Item);
            let is_outfit = kind == ItemKind::Outfit;
            // Engine slot id: only real equip slots count (`slot = 13` on
            // consumables maps to 14 and is the engine quick-use marker).
            let engine_slot = configs
                .value(&section, "slot")
                .and_then(parse_int)
                .and_then(slot_from_config);
            let engine_slot = if configs.class_of(&section).is_some_and(crate::is_artefact_class)
                && configs.value(&section, "belt").is_some_and(|v| matches!(v.trim(), "true" | "1" | "on"))
            {
                Some(11)
            } else {
                engine_slot
            };
            if !is_outfit && engine_slot.is_none() {
                continue;
            }
            let resolved = configs.resolved_items(&section);
            if resolved.is_empty() {
                continue;
            }
            let map: BTreeMap<&str, &str> = resolved.iter().map(|(k, v)| (k.as_str(), v.as_str())).collect();
            let first =
                |key: &str| -> Option<&str> { map.get(key).map(|v| clean(v)).filter(|v| !v.is_empty()) };
            if let Some(slot) = engine_slot {
                db.slots.insert(section.clone(), slot);
            }
            if let Some(groups) = map.get("upgrades") {
                let groups = parse_list(groups);
                if !groups.is_empty() {
                    db.supported_groups.insert(section.clone(), groups);
                }
            }
            if !is_outfit {
                continue;
            }
            let Some(name_id) = first("inv_name") else {
                continue;
            };
            let weight = map
                .get("inv_weight")
                .and_then(|v| parse_float(v))
                .unwrap_or(0.0)
                .max(0.0);
            let cost = map.get("cost").and_then(|v| parse_int(v)).unwrap_or(0).max(0);
            let slot = db.slots.get(&section).copied().unwrap_or(OUTFIT_SLOT);
            let max_weight_bonus = map
                .get("additional_inventory_weight2")
                .and_then(|v| parse_float(v))
                .or_else(|| {
                    map.get("additional_inventory_weight")
                        .and_then(|v| parse_float(v))
                })
                .unwrap_or(0.0)
                .max(0.0);
            let protection = Protection {
                burn: first("burn_protection").and_then(parse_float).unwrap_or(0.0),
                shock: first("shock_protection").and_then(parse_float).unwrap_or(0.0),
                radiation: first("radiation_protection").and_then(parse_float).unwrap_or(0.0),
                chemical_burn: first("chemical_burn_protection")
                    .and_then(parse_float)
                    .unwrap_or(0.0),
                telepatic: first("telepatic_protection").and_then(parse_float).unwrap_or(0.0),
                strike: first("strike_protection").and_then(parse_float).unwrap_or(0.0),
                explosion: first("explosion_protection").and_then(parse_float).unwrap_or(0.0),
                wound: first("wound_protection").and_then(parse_float).unwrap_or(0.0),
                fire_wound: first("fire_wound_protection")
                    .and_then(parse_float)
                    .unwrap_or(0.0),
                hit_fraction_actor: first("hit_fraction_actor").and_then(parse_float).unwrap_or(1.0),
            };
            let immunities_sect = first("immunities_sect").map(|s| s.to_ascii_lowercase());
            let mut immunities = BTreeMap::new();
            if let Some(immun) = immunities_sect.as_deref() {
                for (k, v) in configs.resolved_items(immun) {
                    if !k.ends_with("_immunity") {
                        continue;
                    }
                    if let Some(value) = parse_float(clean(&v)) {
                        immunities.insert(k, value);
                    }
                }
            }
            let upgrade_groups = map.get("upgrades").map(|v| parse_list(v)).unwrap_or_default();
            let installed_upgrades = map
                .get("installed_upgrades")
                .map(|v| parse_list(v))
                .unwrap_or_default();
            let info = OutfitInfo {
                section: section.clone(),
                name_id: name_id.to_owned(),
                weight,
                cost,
                slot,
                max_weight_bonus,
                protection,
                immunities_sect,
                immunities,
                upgrade_groups,
                installed_upgrades,
                upgrade_scheme: first("upgrade_scheme").map(|s| s.to_owned()),
                artefact_count: map
                    .get("artefact_count")
                    .and_then(|v| parse_int(v))
                    .unwrap_or(0)
                    .max(0) as u32,
                control_inertion_factor: first("control_inertion_factor")
                    .and_then(parse_float)
                    .unwrap_or(1.0),
                power_loss: first("power_loss").and_then(parse_float).unwrap_or(0.0),
                equipment_type: map
                    .get("ef_equipment_type")
                    .and_then(|v| parse_int(v))
                    .map(|v| v as i32),
                helmet_available: map
                    .get("helmet_avaliable")
                    .map(|v| parse_bool(v))
                    .unwrap_or(false),
            };
            db.outfits.insert(section, info);
        }
        db.stats.outfits = db.outfits.len();
        db.stats.slotted_items = db.slots.len();
        db.stats.upgradable_items = db.supported_groups.len();
        db.stats.upgrades = db.upgrades.stats().clone();
        db.stats.warnings = db.warnings.len();
        db
    }

    /// Outfit definition by section (case-insensitive).
    pub fn outfit(&self, section: &str) -> Option<&OutfitInfo> {
        self.outfits.get(&section.trim().to_ascii_lowercase())
    }

    /// All outfits, sorted by section.
    pub fn outfits(&self) -> &BTreeMap<String, OutfitInfo> {
        &self.outfits
    }

    /// Number of outfits.
    pub fn outfit_count(&self) -> usize {
        self.outfits.len()
    }

    /// Engine slot id of an item section (any item with a `slot` key, plus
    /// outfits which default to [`OUTFIT_SLOT`]).
    pub fn slot_of(&self, section: &str) -> Option<u8> {
        let key = section.trim().to_ascii_lowercase();
        if let Some(slot) = self.slots.get(&key) {
            return Some(*slot);
        }
        self.outfits.get(&key).map(|o| o.slot)
    }

    /// Upgrade groups an item supports (`upgrades = up_gr_*`).
    pub fn supported_groups(&self, section: &str) -> Vec<String> {
        let key = section.trim().to_ascii_lowercase();
        if let Some(groups) = self.supported_groups.get(&key) {
            return groups.clone();
        }
        self.outfits
            .get(&key)
            .map(|o| o.upgrade_groups.clone())
            .unwrap_or_default()
    }

    /// Upgrade catalog.
    pub fn upgrades(&self) -> &UpgradeCatalog {
        &self.upgrades
    }

    /// Warnings collected while building the database.
    pub fn warnings(&self) -> &[String] {
        &self.warnings
    }

    /// Load counters.
    pub fn stats(&self) -> &EquipmentDbStats {
        &self.stats
    }
}

/// Derived stats of one equipped set (base outfit + applied upgrades).
#[derive(Clone, Debug, PartialEq)]
pub struct EquipmentStats {
    /// Derived armour rating `1 - hit_fraction_actor` (`0.0` with no armour).
    pub armor: f32,
    /// Effective `hit_fraction_actor` (`1.0` = no reduction).
    pub hit_fraction_actor: f32,
    /// Protection values after upgrade deltas.
    pub protection: Protection,
    /// Carry limit in kg (`BASE_MAX_WEIGHT + weight_bonus`).
    pub max_weight: f32,
    /// Extra carry weight from outfit + upgrades, kg.
    pub weight_bonus: f32,
    /// Weight of the equipped items in kg (incl. `inv_weight` upgrade deltas).
    pub weight: f32,
    /// Artefact slots (`artefact_count` + upgrade deltas).
    pub artefact_count: u32,
    /// `power_loss` of the equipped outfit.
    pub power_loss: f32,
    /// `control_inertion_factor` of the equipped outfit.
    pub control_inertion_factor: f32,
    /// Number of installed upgrades over all items.
    pub upgrades_applied: usize,
    /// Raw numeric deltas of every installed upgrade, summed by key.
    pub modifiers: BTreeMap<String, f32>,
}

impl Default for EquipmentStats {
    fn default() -> Self {
        Self {
            armor: 0.0,
            hit_fraction_actor: 1.0,
            protection: Protection::default(),
            max_weight: BASE_MAX_WEIGHT,
            weight_bonus: 0.0,
            weight: 0.0,
            artefact_count: 0,
            power_loss: 0.0,
            control_inertion_factor: 1.0,
            upgrades_applied: 0,
            modifiers: BTreeMap::new(),
        }
    }
}

/// One equipped item (`slot -> section`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EquippedItem {
    /// Engine slot id.
    pub slot: u8,
    /// Item section.
    pub section: String,
}

/// Result of a successful [`EquipmentState::equip`].
#[derive(Clone, Debug, PartialEq)]
pub struct EquipOutcome {
    /// Slot the item was put into.
    pub slot: u8,
    /// Equipped section.
    pub item: String,
    /// Item that was moved back to the inventory from the same slot.
    pub replaced: Option<String>,
}

/// Result of a successful [`EquipmentState::apply_upgrade`].
#[derive(Clone, Debug, PartialEq)]
pub struct UpgradeReceipt {
    /// Item section the upgrade was installed on.
    pub item: String,
    /// Installed upgrade node section.
    pub upgrade: String,
    /// Effect section (`up_sect_*`).
    pub target: Option<String>,
    /// Cost paid from the inventory wallet.
    pub cost: i64,
    /// `value` percentage of the effect.
    pub value: f32,
    /// Wallet balance after paying for the upgrade.
    pub money: i64,
    /// Equipment stats after the upgrade.
    pub stats: EquipmentStats,
}

/// Equipment failure reason; a failed operation changes nothing.
#[derive(Clone, Debug, PartialEq)]
pub enum EquipError {
    /// Item is not held in the inventory.
    NotInInventory(String),
    /// Item has no engine slot and is not an outfit.
    NotEquippable(String),
    /// Every available artefact belt position is occupied.
    BeltFull,
    /// The slot is empty.
    SlotEmpty(u8),
    /// No equipped item matches the section.
    NotEquipped(String),
    /// The item is neither equipped nor in the inventory.
    NotOwned(String),
    /// Upgrade node section is not in the catalog.
    UnknownUpgrade(String),
    /// Upgrade node has no effect section (or the item supports no groups).
    UnsupportedUpgrade {
        /// Item section.
        item: String,
        /// Upgrade node section.
        upgrade: String,
    },
    /// The upgrade node is not in any unlocked upgrade group of the item.
    UpgradeNotAvailable {
        /// Item section.
        item: String,
        /// Upgrade node section.
        upgrade: String,
    },
    /// The upgrade is already installed.
    AlreadyApplied {
        /// Item section.
        item: String,
        /// Upgrade node section.
        upgrade: String,
    },
    /// The wallet does not cover the upgrade cost.
    NotEnoughMoney {
        /// Upgrade cost.
        need: i64,
        /// Current wallet balance.
        have: i64,
    },
}

impl fmt::Display for EquipError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotInInventory(item) => write!(f, "item '{item}' is not in the inventory"),
            Self::NotEquippable(item) => write!(f, "item '{item}' has no slot"),
            Self::BeltFull => write!(f, "artefact belt is full"),
            Self::SlotEmpty(slot) => write!(f, "slot {slot} ({}) is empty", slot_name(*slot)),
            Self::NotEquipped(item) => write!(f, "item '{item}' is not equipped"),
            Self::NotOwned(item) => write!(f, "item '{item}' is neither equipped nor in the inventory"),
            Self::UnknownUpgrade(up) => write!(f, "unknown upgrade '{up}'"),
            Self::UnsupportedUpgrade { item, upgrade } => {
                write!(f, "item '{item}' does not support upgrade '{upgrade}'")
            }
            Self::UpgradeNotAvailable { item, upgrade } => {
                write!(f, "upgrade '{upgrade}' is not unlocked on item '{item}'")
            }
            Self::AlreadyApplied { item, upgrade } => {
                write!(f, "upgrade '{upgrade}' is already installed on '{item}'")
            }
            Self::NotEnoughMoney { need, have } => {
                write!(f, "not enough money: need {need}, have {have}")
            }
        }
    }
}

impl std::error::Error for EquipError {}

/// Runtime equipment state of one actor: equipped slots + installed upgrades.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct EquipmentState {
    slots: BTreeMap<u8, String>,
    upgrades: BTreeMap<String, Vec<String>>,
}

impl EquipmentState {
    /// Legacy saves stored one upgrade list per section. Prefer a worn copy,
    /// otherwise assign that list to exactly one bag unit in sorted order.
    pub fn migrate_instances(&self, inventory: &mut Inventory, db: &EquipmentDb) {
        if inventory.serial != 0 {
            return;
        }
        for (slot, section) in self.slots.iter().map(|(s, k)| (Some(*s), k)).chain(
            self.upgrades
                .keys()
                .filter(|k| !self.is_equipped(k))
                .map(|k| (None, k)),
        ) {
            if inventory.count(section) > u32::from(slot.is_none()) {
                log::warn!("legacy upgrades for {section} assigned to a single copy");
            }
            if slot.is_some() && inventory.try_add(section, 1).is_none() {
                continue;
            }
            if let Some(id) = inventory.identify(section) {
                let item = inventory.instances.get_mut(&id).unwrap();
                item.slot = slot;
                item.upgrades = self.upgrades_of(section).to_vec();
                item.upgrade_cost = item
                    .upgrades
                    .iter()
                    .filter_map(|k| db.upgrades().node(k))
                    .fold(0i64, |sum, n| sum.saturating_add(n.cost.max(0)));
            }
            if slot.is_some() {
                inventory.remove(section, 1);
            }
        }
    }

    /// Empty equipment (nothing equipped, no upgrades).
    pub fn new() -> Self {
        Self::default()
    }

    /// Equipped items by slot id (sorted by slot).
    pub fn slots(&self) -> &BTreeMap<u8, String> {
        &self.slots
    }

    /// Equipped item section in `slot`.
    pub fn equipped(&self, slot: u8) -> Option<&str> {
        self.slots.get(&slot).map(String::as_str)
    }

    /// Slot of an equipped item section (case-insensitive).
    pub fn item_slot(&self, section: &str) -> Option<u8> {
        let key = section.trim().to_ascii_lowercase();
        self.slots.iter().find(|(_, s)| **s == key).map(|(slot, _)| *slot)
    }

    /// Whether `section` is equipped.
    pub fn is_equipped(&self, section: &str) -> bool {
        self.item_slot(section).is_some()
    }

    /// Equipped items as `(slot, section)` pairs in slot order.
    pub fn equipped_list(&self) -> Vec<EquippedItem> {
        self.slots
            .iter()
            .map(|(slot, section)| EquippedItem {
                slot: *slot,
                section: section.clone(),
            })
            .collect()
    }

    /// Upgrade nodes installed on `item` (in install order).
    pub fn upgrades_of(&self, item: &str) -> &[String] {
        self.upgrades
            .get(&item.trim().to_ascii_lowercase())
            .map(Vec::as_slice)
            .unwrap_or(&[])
    }

    /// All installed upgrades (`item -> node sections`), sorted by item.
    pub fn upgrades(&self) -> &BTreeMap<String, Vec<String>> {
        &self.upgrades
    }

    /// Whether `upgrade` is installed on `item`.
    pub fn is_upgraded(&self, item: &str, upgrade: &str) -> bool {
        let up = upgrade.trim().to_ascii_lowercase();
        self.upgrades_of(item).iter().any(|u| *u == up)
    }

    /// Equips `section` from the inventory: one item is removed from the
    /// inventory and placed into its engine slot; an item already occupying
    /// that slot is moved back into the inventory.
    ///
    /// Transactional: on any error the inventory and the equipment state are
    /// unchanged.
    pub fn equip(
        &mut self,
        inventory: &mut Inventory,
        db: &EquipmentDb,
        section: &str,
    ) -> Result<EquipOutcome, EquipError> {
        self.equip_selected(inventory, db, section, None, None)
    }

    pub fn equip_instance(
        &mut self,
        inventory: &mut Inventory,
        db: &EquipmentDb,
        id: u64,
    ) -> Result<EquipOutcome, EquipError> {
        let section = inventory
            .instances
            .get(&id)
            .filter(|v| v.slot.is_none())
            .ok_or_else(|| EquipError::NotInInventory(id.to_string()))?
            .section
            .clone();
        self.equip_selected(inventory, db, &section, Some(id), None)
    }

    /// Reconstructs an exact belt position while restoring a save. Upgrade
    /// nodes may be restored after the slots they unlock.
    pub fn restore_slot(
        &mut self,
        inventory: &mut Inventory,
        db: &EquipmentDb,
        section: &str,
        slot: u8,
    ) -> Result<EquipOutcome, EquipError> {
        self.equip_selected(inventory, db, section, None, Some(slot))
    }

    fn equip_selected(
        &mut self,
        inventory: &mut Inventory,
        db: &EquipmentDb,
        section: &str,
        requested: Option<u64>,
        saved_slot: Option<u8>,
    ) -> Result<EquipOutcome, EquipError> {
        let key = section.trim().to_ascii_lowercase();
        if inventory.count(&key) == 0 {
            return Err(EquipError::NotInInventory(section.to_owned()));
        }
        let slot = db
            .slot_of(&key)
            .ok_or_else(|| EquipError::NotEquippable(section.to_owned()))?;
        let slot = if let Some(saved) = saved_slot {
            if (saved != slot && !(slot == 11 && is_belt_slot(saved)))
                || self.slots.contains_key(&saved)
            {
                return Err(EquipError::NotEquippable(key));
            }
            saved
        } else if slot == 11 {
            let capacity = self.stats(db, None).artefact_count as usize;
            if self.slots.keys().filter(|&&slot| is_belt_slot(slot)).count() >= capacity {
                return Err(EquipError::BeltFull);
            }
            BELT_SLOTS.iter().copied().find(|slot| !self.slots.contains_key(slot))
                .ok_or(EquipError::BeltFull)?
        } else {
            slot
        };
        let replaced = self.slots.get(&slot).cloned();
        let mut next = inventory.clone();
        let existing = requested.or_else(|| next.instances().find(|v| v.in_bag(&key)).map(|v| v.id));
        let id = existing
            .or_else(|| next.identify(&key))
            .ok_or_else(|| EquipError::NotInInventory(key.clone()))?;
        let mut selected = next.instances.remove(&id).unwrap();
        if !next.remove(&key, 1) {
            return Err(EquipError::NotInInventory(section.to_owned()));
        }
        let mut next_state = self.clone();
        if let Some(old) = replaced.as_deref() {
            next.try_add(old, 1)
                .ok_or_else(|| EquipError::NotEquippable(key.clone()))?;
            if let Some(v) = next.instances.values_mut().find(|v| v.slot == Some(slot)) {
                v.slot = None;
            }
            next_state.upgrades.remove(old);
        }
        selected.slot = Some(slot);
        if let Some(outfit) = db.outfit(&key) {
            for node in &outfit.installed_upgrades {
                if db.upgrades().node(node).is_some() && !selected.upgrades.contains(node) {
                    selected.upgrades.push(node.clone());
                }
            }
        }
        next_state.upgrades.remove(&key);
        if !selected.upgrades.is_empty() {
            next_state.upgrades.insert(key.clone(), selected.upgrades.clone());
        }
        next.instances.insert(id, selected);
        next_state.slots.insert(slot, key.clone());
        if saved_slot.is_none() && slot == OUTFIT_SLOT {
            let capacity = next_state.stats(db, None).artefact_count as usize;
            next_state.trim_belt(&mut next, capacity)?;
        }
        *self = next_state;
        *inventory = next;
        Ok(EquipOutcome {
            slot,
            item: key,
            replaced,
        })
    }

    fn trim_belt(&mut self, inventory: &mut Inventory, capacity: usize) -> Result<(), EquipError> {
        let excess: Vec<_> = self.slots.keys().copied().filter(|&slot| is_belt_slot(slot))
            .skip(capacity).collect();
        for slot in excess {
            self.unequip_slot(inventory, slot)?;
        }
        Ok(())
    }

    /// Unequips the item in `slot`, moving it back to the inventory.
    pub fn unequip_slot(&mut self, inventory: &mut Inventory, slot: u8) -> Result<EquippedItem, EquipError> {
        let Some(section) = self.slots.get(&slot).cloned() else {
            return Err(EquipError::SlotEmpty(slot));
        };
        let mut next = inventory.clone();
        next.try_add(&section, 1)
            .ok_or_else(|| EquipError::NotEquippable(section.clone()))?;
        let mut next_state = self.clone();
        if let Some(v) = next.instances.values_mut().find(|v| v.slot == Some(slot)) {
            v.slot = None;
        }
        next_state.upgrades.remove(&section);
        next_state.slots.remove(&slot);
        if slot == OUTFIT_SLOT {
            next_state.trim_belt(&mut next, 0)?;
        }
        *self = next_state;
        *inventory = next;
        Ok(EquippedItem { slot, section })
    }

    /// Unequips `section` wherever it is equipped, moving it back to the
    /// inventory.
    pub fn unequip_section(
        &mut self,
        inventory: &mut Inventory,
        section: &str,
    ) -> Result<EquippedItem, EquipError> {
        let key = section.trim().to_ascii_lowercase();
        let slot = self
            .item_slot(&key)
            .ok_or_else(|| EquipError::NotEquipped(section.to_owned()))?;
        self.unequip_slot(inventory, slot)
    }

    /// Unlocked upgrade groups of `item`: its `upgrades` list plus the
    /// `effects` groups of the already installed nodes.
    pub fn unlocked_groups(&self, db: &EquipmentDb, item: &str) -> Vec<String> {
        let key = item.trim().to_ascii_lowercase();
        let mut out = db.supported_groups(&key);
        for node in self.upgrades_of(&key) {
            if let Some(spec) = db.upgrades().node(node) {
                for group in &spec.effects {
                    if !out.iter().any(|g| g == group) {
                        out.push(group.clone());
                    }
                }
            }
        }
        out
    }

    /// Upgrade nodes currently installable on `item` (in an unlocked group,
    /// not yet installed, with an effect section), sorted by section.
    pub fn available_upgrades<'a>(&self, db: &'a EquipmentDb, item: &str) -> Vec<&'a UpgradeSpec> {
        let key = item.trim().to_ascii_lowercase();
        let groups = self.unlocked_groups(db, &key);
        if groups.is_empty() {
            return Vec::new();
        }
        let applied: BTreeSet<&str> = self.upgrades_of(&key).iter().map(String::as_str).collect();
        db.upgrades()
            .nodes()
            .iter()
            .filter(|(section, spec)| {
                spec.target.is_some()
                    && !applied.contains(section.as_str())
                    && db.upgrades().node_in_groups(section, &groups)
            })
            .map(|(_, spec)| spec)
            .collect()
    }

    /// Installs upgrade node `upgrade` on `item` (`item` must be equipped or
    /// in the inventory). The upgrade cost of the effect section is paid from
    /// the inventory wallet.
    ///
    /// Checks: item ownership, upgrade node, effect section, not already
    /// installed, node in an unlocked group of the item, wallet covers the
    /// cost. On any error the inventory, wallet and equipment state are
    /// unchanged.
    pub fn apply_upgrade(
        &mut self,
        inventory: &mut Inventory,
        db: &EquipmentDb,
        item: &str,
        upgrade: &str,
    ) -> Result<UpgradeReceipt, EquipError> {
        // The script entry point passes a section. Resolve the equipped copy
        // while the caller still owns both locks. Legacy saves may lack IDs.
        if let Some(slot) = self.item_slot(item) {
            let id = inventory.instances().find(|v| v.slot == Some(slot)).map(|v| v.id);
            if let Some(id) = id {
                return self.apply_upgrade_instance(inventory, db, id, upgrade);
            }
        }
        self.upgrade_selected(inventory, db, item, upgrade, None)
    }

    /// Upgrade exactly one owned copy, even when another copy is worn.
    /// A stale ID must never fall back to the first copy of that section.
    pub fn apply_upgrade_instance(
        &mut self,
        inventory: &mut Inventory,
        db: &EquipmentDb,
        id: u64,
        upgrade: &str,
    ) -> Result<UpgradeReceipt, EquipError> {
        let copy = inventory
            .instances
            .get(&id)
            .filter(|v| v.slot.is_none() || v.slot == self.item_slot(&v.section))
            .ok_or_else(|| EquipError::NotOwned(id.to_string()))?;
        let section = copy.section.clone();
        self.upgrade_selected(inventory, db, &section, upgrade, Some(id))
    }

    fn upgrade_selected(
        &mut self,
        inventory: &mut Inventory,
        db: &EquipmentDb,
        item: &str,
        upgrade: &str,
        requested: Option<u64>,
    ) -> Result<UpgradeReceipt, EquipError> {
        let item_key = item.trim().to_ascii_lowercase();
        let up_key = upgrade.trim().to_ascii_lowercase();
        let owned = self.is_equipped(&item_key) || inventory.count(&item_key) > 0;
        if !owned {
            return Err(EquipError::NotOwned(item.to_owned()));
        }
        let spec = db
            .upgrades()
            .node(&up_key)
            .ok_or_else(|| EquipError::UnknownUpgrade(upgrade.to_owned()))?
            .clone();
        if spec.target.is_none() {
            return Err(EquipError::UnsupportedUpgrade {
                item: item_key,
                upgrade: up_key,
            });
        }
        let mut prepared = self.clone();
        let selected = requested.and_then(|id| inventory.instances.get(&id));
        let other_worn = selected.is_some_and(|v| v.slot.is_none()) && self.is_equipped(&item_key);
        if other_worn || !self.is_equipped(&item_key) {
            prepared.upgrades.remove(&item_key);
            if let Some(v) = selected.or_else(|| inventory.instances().find(|v| v.in_bag(&item_key))) {
                prepared.upgrades.insert(item_key.clone(), v.upgrades.clone());
            }
        }
        if prepared.is_upgraded(&item_key, &up_key) {
            return Err(EquipError::AlreadyApplied {
                item: item_key,
                upgrade: up_key,
            });
        }
        let groups = prepared.unlocked_groups(db, &item_key);
        if groups.is_empty() {
            return Err(EquipError::UnsupportedUpgrade {
                item: item_key,
                upgrade: up_key,
            });
        }
        if !db.upgrades().node_in_groups(&up_key, &groups) {
            return Err(EquipError::UpgradeNotAvailable {
                item: item_key,
                upgrade: up_key,
            });
        }
        if inventory.money() < spec.cost {
            return Err(EquipError::NotEnoughMoney {
                need: spec.cost,
                have: inventory.money(),
            });
        }
        // Transaction: apply on clones, commit only when every step holds.
        let mut next_inv = inventory.clone();
        if spec.cost > 0 && !next_inv.spend_money(spec.cost) {
            return Err(EquipError::NotEnoughMoney {
                need: spec.cost,
                have: inventory.money(),
            });
        }
        let mut next_state = prepared;
        next_state
            .upgrades
            .entry(item_key.clone())
            .or_default()
            .push(up_key.clone());
        let slot = self.item_slot(&item_key);
        let existing = requested.or_else(|| {
            next_inv
                .instances()
                .find(|v| v.section == item_key && v.slot == slot)
                .map(|v| v.id)
        });
        if let Some(id) = existing.or_else(|| {
            if slot.is_none() {
                next_inv.identify(&item_key)
            } else {
                None
            }
        }) {
            let v = next_inv.instances.get_mut(&id).unwrap();
            v.upgrades = next_state.upgrades_of(&item_key).to_vec();
            v.upgrade_cost = v.upgrade_cost.saturating_add(spec.cost.max(0));
        } else if slot.is_none() {
            return Err(EquipError::NotOwned(item_key));
        }
        // The section cache describes the currently worn copy. The bag
        // copy's upgrades become active only when it takes the slot.
        if !other_worn {
            *self = next_state;
        }
        let stats = self.stats(db, None);
        let money = next_inv.money();
        *inventory = next_inv;
        Ok(UpgradeReceipt {
            item: item_key,
            upgrade: up_key,
            target: spec.target,
            cost: spec.cost,
            value: spec.value,
            money,
            stats,
        })
    }

    /// Derived equipment stats (outfit protection + carry bonus + upgrade
    /// stat deltas). `registry` is used for the weight of equipped items the
    /// equipment database does not know (weapons, ammo, ...).
    pub fn stats(&self, db: &EquipmentDb, registry: Option<&ItemRegistry>) -> EquipmentStats {
        let mut out = EquipmentStats::default();
        let mut have_outfit = false;
        let mut mods: BTreeMap<String, f32> = BTreeMap::new();
        let mut weight = 0.0f32;
        for section in self.slots.values() {
            let mut item_weight = registry
                .and_then(|r| r.get(section))
                .map(|d| d.weight)
                .unwrap_or(0.0);
            if let Some(outfit) = db.outfit(section) {
                if !have_outfit {
                    out.protection = outfit.protection;
                    have_outfit = true;
                } else {
                    let p = outfit.protection;
                    out.protection.burn += p.burn;
                    out.protection.shock += p.shock;
                    out.protection.radiation += p.radiation;
                    out.protection.chemical_burn += p.chemical_burn;
                    out.protection.telepatic += p.telepatic;
                    out.protection.strike += p.strike;
                    out.protection.explosion += p.explosion;
                    out.protection.wound += p.wound;
                    out.protection.fire_wound += p.fire_wound;
                    out.protection.hit_fraction_actor =
                        out.protection.hit_fraction_actor.min(p.hit_fraction_actor);
                }
                out.weight_bonus += outfit.max_weight_bonus;
                out.artefact_count = out.artefact_count.saturating_add(outfit.artefact_count);
                out.power_loss = out.power_loss.max(outfit.power_loss);
                out.control_inertion_factor = out.control_inertion_factor.max(outfit.control_inertion_factor);
                if item_weight <= 0.0 {
                    item_weight = outfit.weight;
                }
            }
            weight += item_weight.max(0.0);
            // Only the upgrades of the items the actor actually wears count:
            // upgrades installed on stashed items are remembered per item but
            // do not change the equipped set's stats.
            for node in self.upgrades_of(section) {
                let Some(spec) = db.upgrades().node(node) else {
                    continue;
                };
                out.upgrades_applied += 1;
                for (key, delta) in &spec.numeric_deltas {
                    *mods.entry(key.clone()).or_insert(0.0) += *delta;
                }
            }
        }
        // Carry bonus: the GW key is `additional_inventory_weight2`; the plain
        // `additional_inventory_weight` is its fallback. The configs write both
        // with the same value, so only one of them is applied.
        if let Some(bonus) = mods
            .get("additional_inventory_weight2")
            .or_else(|| mods.get("additional_inventory_weight"))
        {
            out.weight_bonus += *bonus;
        }
        for (key, delta) in &mods {
            match key.as_str() {
                "burn_protection" => out.protection.burn += *delta,
                "shock_protection" => out.protection.shock += *delta,
                "radiation_protection" => out.protection.radiation += *delta,
                "chemical_burn_protection" => out.protection.chemical_burn += *delta,
                "telepatic_protection" => out.protection.telepatic += *delta,
                "strike_protection" => out.protection.strike += *delta,
                "explosion_protection" => out.protection.explosion += *delta,
                "wound_protection" => out.protection.wound += *delta,
                "fire_wound_protection" => out.protection.fire_wound += *delta,
                "hit_fraction_actor" => out.protection.hit_fraction_actor += *delta,
                "inv_weight" => weight += *delta,
                "power_loss" => out.power_loss += *delta,
                "control_inertion_factor" => out.control_inertion_factor += *delta,
                _ => {}
            }
        }
        if let Some(delta) = mods.get("artefact_count") {
            out.artefact_count = (f64::from(out.artefact_count) + f64::from(delta.round()))
                .clamp(0.0, f64::from(u32::MAX)) as u32;
        }
        out.protection.hit_fraction_actor = out.protection.hit_fraction_actor.clamp(0.0, 1.0);
        out.hit_fraction_actor = out.protection.hit_fraction_actor;
        out.armor = (1.0 - out.hit_fraction_actor).clamp(0.0, 1.0);
        out.max_weight = (BASE_MAX_WEIGHT + out.weight_bonus).max(0.0);
        out.weight = weight.max(0.0);
        out.modifiers = mods;
        out
    }
}

fn clean(raw: &str) -> &str {
    let s = raw.trim();
    let s = s.strip_prefix('"').unwrap_or(s);
    let s = s.strip_suffix('"').unwrap_or(s);
    s.trim()
}

fn first_token(raw: &str) -> &str {
    clean(raw)
        .split(',')
        .next()
        .unwrap_or("")
        .split_whitespace()
        .next()
        .unwrap_or("")
}

fn parse_float(raw: &str) -> Option<f32> {
    first_token(raw).parse::<f32>().ok().filter(|v| v.is_finite())
}

fn parse_int(raw: &str) -> Option<i64> {
    let token = first_token(raw);
    if let Ok(v) = token.parse::<i64>() {
        return Some(v);
    }
    token
        .parse::<f32>()
        .ok()
        .filter(|v| v.is_finite())
        .map(|v| v.round() as i64)
}

fn parse_bool(raw: &str) -> bool {
    matches!(
        clean(raw).to_ascii_lowercase().as_str(),
        "on" | "true" | "1" | "yes"
    )
}

fn parse_list(raw: &str) -> Vec<String> {
    clean(raw)
        .split(',')
        .map(|part| clean(part).to_ascii_lowercase())
        .filter(|part| !part.is_empty())
        .collect()
}

fn push_warning(warnings: &mut Vec<String>, message: String) {
    if warnings.len() < 64 {
        warnings.push(message);
    }
}
