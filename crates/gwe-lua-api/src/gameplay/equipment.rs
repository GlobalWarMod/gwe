//! Equipment + upgrade bindings (wave 19A): `gwe.actor.equip/unequip/equipped` and
//! upgrade installation over [`gwe_items::EquipmentState`].
//!
//! # Lua surface
//!
//! | Lua | Meaning |
//! |---|---|
//! | `gwe.actor.equip(item)` | moves one `item` from the inventory into its engine slot: `{ ok, slot, slot_name, item, replaced }` or `nil, err` |
//! | `gwe.actor.unequip(slot_or_item)` | moves the equipped item back to the inventory (slot id or item section): `{ ok, slot, slot_name, section }` or `nil, err` |
//! | `gwe.actor.equipped()` | 1-based array `{ { slot, slot_name, item }, ... }` in slot order |
//! | `gwe.actor.equipment_stats()` | derived stats of the equipped set (`armor`, `protection`, `weight`, `max_weight`, ...) |
//! | `gwe.actor.apply_upgrade(item, upgrade)` | installs an upgrade node (paid from the wallet): receipt table or `nil, err` |
//! | `gwe.actor.upgrades(item)` | 1-based array of the upgrade node sections installed on `item` |
//! | `gwe.actor.available_upgrades(item)` | 1-based array `{ section, cost, value, target, property, name }` of the nodes installable right now |
//!
//! `gwe.actor.state()` additionally reports `armor`, `hit_fraction_actor`,
//! `protection`, `weight`, `max_weight`, `equipped` and `upgrades_applied`
//! (see [`EQUIPMENT_PRELUDE`]; the prelude extends the existing `state()`
//! without changing any of its original fields).
//!
//! # Error model
//!
//! Argument type errors raise `error(...)` from the Lua prelude; equipment
//! domain failures (item not held, no slot, slot empty, upgrade locked,
//! already installed, not enough money) return `nil, err`. Every mutating call
//! is transactional: a failure leaves the inventory, the wallet and the
//! equipment state untouched.
//!
//! # Data source
//!
//! Outfits, slots and the upgrade catalog come from the opened root's configs
//! (`configs/misc/outfit/**`, `misc/outfit_upgrades/**`,
//! `misc/upgrade_infos/**`): [`SharedEquipment::load_configs`] is called by
//! [`crate::LuaApi::open`] when the host did not hand a database in.

use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Instant;

use gwe_items::{
    slot_name, EquipError, EquipOutcome, EquippedItem, EquipmentDb, EquipmentState,
    EquipmentStats, Inventory, Protection, UpgradeReceipt, UpgradeSpec,
};
use gwe_script::{NativeFn, ScriptError, ScriptHost, ScriptResult, ScriptValue};

use crate::configs::LazyConfigs;
use crate::error::LuaApiError;
use crate::gameplay::inventory::SharedInventory;
use crate::gameplay::items::SharedItems;

struct EquipmentInner {
    db: EquipmentDb,
    state: EquipmentState,
    /// Pending lazy configuration source: parsed on the first use.
    pending: Option<LazyConfigs>,
}

impl Default for EquipmentInner {
    fn default() -> Self {
        Self {
            db: EquipmentDb::default(),
            state: EquipmentState::default(),
            pending: None,
        }
    }
}

impl EquipmentInner {
    /// Parses the pending configs (once) and fills the equipment database.
    fn ensure_loaded(&mut self) {
        let Some(configs) = self.pending.take() else {
            return;
        };
        let t0 = Instant::now();
        let configs = configs.get();
        self.db = EquipmentDb::from_config(&configs);
        log::debug!(
            target: "gwe_lua",
            "equipment: loaded {} outfit(s), {} upgrade(s) (lazy, {:.1} ms)",
            self.db.outfit_count(),
            self.db.upgrades().len(),
            t0.elapsed().as_secs_f64() * 1000.0
        );
    }
}

/// Shared equipment state of one actor: the equipment database (outfits,
/// slots, upgrade catalog) plus the live [`EquipmentState`] (equipped slots and
/// installed upgrades).
///
/// The inventory the items come from is the shared inventory of the Lua API
/// (`SharedInventory`), passed to every mutating call; lock order is always
/// equipment → inventory.
#[derive(Clone, Default)]
pub struct SharedEquipment {
    inner: Arc<Mutex<EquipmentInner>>,
    /// Change counter bumped on every successful equip / unequip / upgrade:
    /// the HUD compares it once per frame for the equipped labels and the
    /// carry limit.
    revision: Arc<AtomicU64>,
}

impl std::fmt::Debug for SharedEquipment {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let inner = self.lock();
        f.debug_struct("SharedEquipment")
            .field("loaded", &inner.pending.is_none())
            .field("outfits", &inner.db.outfit_count())
            .field("equipped", &inner.state.slots().len())
            .field("upgraded_items", &inner.state.upgrades().len())
            .finish()
    }
}

impl SharedEquipment {
    /// Empty equipment database (no outfits, no upgrades), nothing equipped.
    pub fn empty() -> Self {
        Self::default()
    }

    /// Change counter bumped on every successful equip / unequip / upgrade.
    pub fn revision(&self) -> u64 {
        self.revision.load(Ordering::Relaxed)
    }

    fn bump(&self) {
        self.revision.fetch_add(1, Ordering::Relaxed);
    }

    /// Equipment bound to a lazily parsed shared config database: outfits,
    /// slots and upgrades are read from `configs` on the first equipment call
    /// (`gwe.actor.equip`, `equipped`, `equipment_stats`, `apply_upgrade`).
    pub fn lazy(configs: LazyConfigs) -> Self {
        Self {
            inner: Arc::new(Mutex::new(EquipmentInner {
                pending: Some(configs),
                ..EquipmentInner::default()
            })),
            revision: Arc::new(AtomicU64::new(0)),
        }
    }

    /// Wraps an already loaded equipment database.
    pub fn new(db: EquipmentDb) -> Self {
        Self {
            inner: Arc::new(Mutex::new(EquipmentInner {
                db,
                state: EquipmentState::new(),
                pending: None,
            })),
            revision: Arc::new(AtomicU64::new(0)),
        }
    }

    /// Loads outfits / slots / upgrades from the configs of `root`
    /// (`<game>/gamedata/configs`, `gamedata/` or `configs/`); a root without
    /// configs yields an empty database (never panics).
    pub fn load_configs(root: &Path) -> Self {
        let db = EquipmentDb::load(root);
        log::debug!(
            target: "gwe_lua",
            "equipment: loaded {} outfit(s), {} upgrade(s) from {}",
            db.outfit_count(),
            db.upgrades().len(),
            root.display()
        );
        Self::new(db)
    }

    fn lock(&self) -> MutexGuard<'_, EquipmentInner> {
        self.inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Locks the shared state and parses the pending configs on the first use.
    fn lock_loaded(&self) -> MutexGuard<'_, EquipmentInner> {
        let mut inner = self.lock();
        inner.ensure_loaded();
        inner
    }

    /// Whether the database knows neither outfits nor upgrades.
    pub fn is_empty(&self) -> bool {
        let inner = self.lock_loaded();
        inner.db.outfit_count() == 0 && inner.db.upgrades().is_empty()
    }

    pub fn migrate_instances(&self, inventory:&SharedInventory) {
        let inner=self.lock_loaded();
        inventory.with_lock(|inv| inner.state.migrate_instances(inv,&inner.db));
    }

    /// Equips `section` from the shared inventory (transactional).
    pub fn equip(
        &self,
        inventory: &SharedInventory,
        section: &str,
    ) -> Result<EquipOutcome, EquipError> {
        let outcome = {
            let mut inner = self.lock_loaded();
            let inner = &mut *inner;
            let db = &inner.db;
            inventory.with_lock(|inv| inner.state.equip(inv, db, section))?
        };
        self.bump();
        Ok(outcome)
    }

    /// Equip the exact bag item selected in the retained inventory view.
    pub fn equip_instance(&self, inventory: &SharedInventory, id: u64) -> Result<EquipOutcome, EquipError> {
        let outcome = {
            let mut inner = self.lock_loaded();
            let inner = &mut *inner;
            inventory.with_lock(|inv| inner.state.equip_instance(inv, &inner.db, id))?
        };
        self.bump();
        Ok(outcome)
    }

    /// Unequips the item in `slot` back into the shared inventory.
    pub fn unequip_slot(
        &self,
        inventory: &SharedInventory,
        slot: u8,
    ) -> Result<EquippedItem, EquipError> {
        let removed = {
            let mut inner = self.lock_loaded();
            let inner = &mut *inner;
            let mut state = inner.state.clone();
            let removed = inventory.with_lock(|inv| state.unequip_slot(inv, slot))?;
            inner.state = state;
            removed
        };
        self.bump();
        Ok(removed)
    }

    /// Unequips `section` wherever it is equipped.
    pub fn unequip_section(
        &self,
        inventory: &SharedInventory,
        section: &str,
    ) -> Result<EquippedItem, EquipError> {
        let removed = {
            let mut inner = self.lock_loaded();
            let inner = &mut *inner;
            let mut state = inner.state.clone();
            let removed = inventory.with_lock(|inv| state.unequip_section(inv, section))?;
            inner.state = state;
            removed
        };
        self.bump();
        Ok(removed)
    }

    /// Equipped items in slot order.
    pub fn equipped(&self) -> Vec<EquippedItem> {
        self.lock().state.equipped_list()
    }

    /// Upgrade nodes installed on `item`.
    pub fn upgrades_of(&self, item: &str) -> Vec<String> {
        self.lock().state.upgrades_of(item).to_vec()
    }

    /// Upgrade nodes installable on `item` right now (clone of the catalog
    /// entries).
    pub fn available_upgrades(&self, item: &str) -> Vec<UpgradeSpec> {
        let inner = self.lock_loaded();
        inner
            .state
            .available_upgrades(&inner.db, item)
            .into_iter()
            .cloned()
            .collect()
    }

    /// Derived stats of the equipped set; `items` supplies the weight of
    /// equipped items the equipment database does not know.
    pub fn stats(&self, items: &SharedItems) -> EquipmentStats {
        let inner = self.lock_loaded();
        inner.state.stats(&inner.db, Some(items.registry()))
    }

    /// Installs `upgrade` on `item` (the item must be equipped or held) and
    /// pays its cost from the shared inventory wallet (transactional).
    pub fn apply_upgrade(
        &self,
        inventory: &SharedInventory,
        item: &str,
        upgrade: &str,
    ) -> Result<UpgradeReceipt, EquipError> {
        let receipt = {
            let mut inner = self.lock_loaded();
            let inner = &mut *inner;
            let mut state = inner.state.clone();
            let receipt = inventory.with_lock(|inv| state.apply_upgrade(inv, &inner.db, item, upgrade))?;
            inner.state = state;
            receipt
        };
        self.bump();
        Ok(receipt)
    }

    /// Resets the runtime equipment state to the initial state (nothing
    /// equipped, no installed upgrades, plan 101A/S1): used when a save has no
    /// `Equipment` section, so the previous world's equipment does not leak
    /// into the loaded one. The equipment database is kept.
    pub fn reset_state(&self) {
        let mut inner = self.lock();
        inner.state = EquipmentState::new();
        drop(inner);
        self.bump();
    }

    /// Writes the runtime equipment state (equipped slots + installed upgrade
    /// nodes) to a save section payload (plan 44A). The equipment database
    /// (outfits / upgrade catalog) is derived from level configs and is not
    /// stored.
    pub fn encode_state(&self, w: &mut gwe_save::Writer) {
        let inner = self.lock();
        let slots = inner.state.slots();
        w.u32(slots.len().min(u32::MAX as usize) as u32);
        for (slot, section) in slots {
            w.u8(*slot);
            w.str(section);
        }
        let upgrades = inner.state.upgrades();
        w.u32(upgrades.len().min(u32::MAX as usize) as u32);
        for (item, nodes) in upgrades {
            w.str(item);
            w.u32(nodes.len().min(u32::MAX as usize) as u32);
            for node in nodes {
                w.str(node);
            }
        }
    }

    /// Restores the runtime equipment state from a save section payload
    /// written by [`Self::encode_state`]. The state is rebuilt into a
    /// temporary [`EquipmentState`] against the loaded equipment database and
    /// only committed when every slot / upgrade validates: an error leaves the
    /// current equipment untouched. The shared inventory is not modified (the
    /// rebuild uses a scratch inventory).
    pub fn decode_state(&self, r: &mut gwe_save::Reader<'_>) -> Result<(), String> {
        let slot_count = r.u32().map_err(|e| format!("equipment: slots: {e}"))? as usize;
        if slot_count > MAX_SAVE_SLOTS {
            return Err(format!(
                "equipment: {slot_count} equipped slots exceed the limit of {MAX_SAVE_SLOTS}"
            ));
        }
        let mut slots: Vec<(u8, String)> = Vec::with_capacity(slot_count.min(32));
        for index in 0..slot_count {
            let slot = r.u8().map_err(|e| format!("equipment: slot {index}: {e}"))?;
            let section = read_equip_str(r, &format!("equipment: slot {slot} item"))?;
            slots.push((slot, section));
        }
        let item_count = r.u32().map_err(|e| format!("equipment: upgrades: {e}"))? as usize;
        if item_count > MAX_SAVE_UPGRADE_ITEMS {
            return Err(format!(
                "equipment: {item_count} upgraded items exceed the limit of {MAX_SAVE_UPGRADE_ITEMS}"
            ));
        }
        let mut upgrades: Vec<(String, Vec<String>)> = Vec::with_capacity(item_count.min(1024));
        for index in 0..item_count {
            let item = read_equip_str(r, &format!("equipment: upgraded item {index}"))?;
            let node_count = r.u32().map_err(|e| format!("equipment: {item}: nodes: {e}"))? as usize;
            if node_count > MAX_SAVE_UPGRADE_NODES {
                return Err(format!(
                    "equipment: item '{item}' has {node_count} upgrades (limit {MAX_SAVE_UPGRADE_NODES})"
                ));
            }
            let mut nodes = Vec::with_capacity(node_count.min(64));
            for node_index in 0..node_count {
                nodes.push(read_equip_str(
                    r,
                    &format!("equipment: {item}: upgrade {node_index}"),
                )?);
            }
            upgrades.push((item, nodes));
        }
        let mut inner = self.lock_loaded();
        let db = &inner.db;
        let mut state = EquipmentState::new();
        let mut scratch = Inventory::new();
        scratch.set_money(i64::MAX);
        for (slot, section) in &slots {
            scratch.add(section, 1);
            let outcome = state.restore_slot(&mut scratch, db, section, *slot).map_err(|e| {
                format!("equipment: cannot equip '{section}' into slot {slot}: {e}")
            })?;
            if outcome.slot != *slot {
                return Err(format!(
                    "equipment: item '{section}' belongs to slot {}, save says slot {slot}",
                    outcome.slot
                ));
            }
        }
        for (item, nodes) in &upgrades {
            scratch.add(item, 1);
            for node in nodes {
                if db.outfit(item).is_some_and(|o|o.installed_upgrades.contains(node)) && state.is_upgraded(item,node){continue;}
                state
                    .apply_upgrade(&mut scratch, db, item, node)
                    .map_err(|e| {
                        format!("equipment: cannot restore upgrade '{node}' on '{item}': {e}")
                    })?;
            }
        }
        inner.state = state;
        drop(inner);
        self.bump();
        Ok(())
    }
}

/// Maximum equipped slots in a save payload.
const MAX_SAVE_SLOTS: usize = 64;
/// Maximum upgraded items in a save payload.
const MAX_SAVE_UPGRADE_ITEMS: usize = 65_536;
/// Maximum upgrade nodes per item in a save payload.
const MAX_SAVE_UPGRADE_NODES: usize = 1_024;
/// Maximum byte length of an equipment item / node section string.
const MAX_EQUIP_STRING_BYTES: usize = 256;

fn read_equip_str(r: &mut gwe_save::Reader<'_>, what: &str) -> Result<String, String> {
    let text = r
        .str_limited(MAX_EQUIP_STRING_BYTES, "equipment string")
        .map_err(|e| format!("{what}: {e}"))?;
    if text.is_empty() {
        return Err(format!("{what}: empty section name"));
    }
    Ok(text.to_owned())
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

fn opt_str(value: Option<&str>) -> ScriptValue {
    match value {
        Some(text) => ScriptValue::Str(text.to_owned()),
        None => ScriptValue::Nil,
    }
}

fn protection_table(p: &Protection) -> ScriptValue {
    table(vec![
        ("burn", ScriptValue::Number(f64::from(p.burn))),
        ("shock", ScriptValue::Number(f64::from(p.shock))),
        ("radiation", ScriptValue::Number(f64::from(p.radiation))),
        ("chemical_burn", ScriptValue::Number(f64::from(p.chemical_burn))),
        ("telepatic", ScriptValue::Number(f64::from(p.telepatic))),
        ("strike", ScriptValue::Number(f64::from(p.strike))),
        ("explosion", ScriptValue::Number(f64::from(p.explosion))),
        ("wound", ScriptValue::Number(f64::from(p.wound))),
        ("fire_wound", ScriptValue::Number(f64::from(p.fire_wound))),
        (
            "hit_fraction_actor",
            ScriptValue::Number(f64::from(p.hit_fraction_actor)),
        ),
    ])
}

fn equipped_array(equipped: &[EquippedItem]) -> ScriptValue {
    array(
        equipped
            .iter()
            .map(|item| {
                table(vec![
                    ("slot", ScriptValue::Int(i64::from(item.slot))),
                    ("slot_name", ScriptValue::Str(slot_name(item.slot).to_owned())),
                    ("item", ScriptValue::Str(item.section.clone())),
                ])
            })
            .collect(),
    )
}

fn stats_table(stats: &EquipmentStats, equipped: &[EquippedItem]) -> ScriptValue {
    table(vec![
        ("ok", ScriptValue::Bool(true)),
        ("armor", ScriptValue::Number(f64::from(stats.armor))),
        (
            "hit_fraction_actor",
            ScriptValue::Number(f64::from(stats.hit_fraction_actor)),
        ),
        ("protection", protection_table(&stats.protection)),
        ("weight", ScriptValue::Number(f64::from(stats.weight))),
        ("max_weight", ScriptValue::Number(f64::from(stats.max_weight))),
        ("weight_bonus", ScriptValue::Number(f64::from(stats.weight_bonus))),
        (
            "artefact_count",
            ScriptValue::Int(i64::from(stats.artefact_count)),
        ),
        ("power_loss", ScriptValue::Number(f64::from(stats.power_loss))),
        (
            "control_inertion_factor",
            ScriptValue::Number(f64::from(stats.control_inertion_factor)),
        ),
        (
            "upgrades_applied",
            ScriptValue::Int(stats.upgrades_applied as i64),
        ),
        (
            "modifiers",
            ScriptValue::Table(
                stats
                    .modifiers
                    .iter()
                    .map(|(key, value)| {
                        (
                            ScriptValue::Str(key.clone()),
                            ScriptValue::Number(f64::from(*value)),
                        )
                    })
                    .collect(),
            ),
        ),
        ("equipped", equipped_array(equipped)),
    ])
}

fn str_arg<'a>(args: &'a [ScriptValue], index: usize, what: &str) -> ScriptResult<&'a str> {
    args.get(index)
        .and_then(ScriptValue::as_str)
        .ok_or_else(|| ScriptError::native(format!("gwe.actor: expected a string for `{what}`")))
}

fn equip(
    shared: &SharedEquipment,
    inventory: &SharedInventory,
    args: &[ScriptValue],
) -> ScriptResult<ScriptValue> {
    let item = str_arg(args, 0, "item")?;
    Ok(match shared.equip(inventory, item) {
        Ok(outcome) => table(vec![
            ("ok", ScriptValue::Bool(true)),
            ("slot", ScriptValue::Int(i64::from(outcome.slot))),
            (
                "slot_name",
                ScriptValue::Str(slot_name(outcome.slot).to_owned()),
            ),
            ("item", ScriptValue::Str(outcome.item)),
            ("replaced", opt_str(outcome.replaced.as_deref())),
        ]),
        Err(err) => fail_table(err.to_string()),
    })
}

/// `gwe.actor._unequip(slot_or_item)`: an integer argument is a slot id, a
/// string argument is the item section.
fn unequip(
    shared: &SharedEquipment,
    inventory: &SharedInventory,
    args: &[ScriptValue],
) -> ScriptResult<ScriptValue> {
    let result = match args.first() {
        Some(ScriptValue::Int(slot)) if (0..=i64::from(u8::MAX)).contains(slot) => {
            shared.unequip_slot(inventory, *slot as u8)
        }
        Some(ScriptValue::Number(slot))
            if slot.is_finite() && slot.fract() == 0.0 && *slot >= 0.0 && *slot <= 255.0 =>
        {
            shared.unequip_slot(inventory, *slot as u8)
        }
        Some(ScriptValue::Str(item)) => shared.unequip_section(inventory, item),
        _ => {
            return Err(ScriptError::native(
                "gwe.actor: expected a slot id or an item section",
            ))
        }
    };
    Ok(match result {
        Ok(removed) => table(vec![
            ("ok", ScriptValue::Bool(true)),
            ("slot", ScriptValue::Int(i64::from(removed.slot))),
            (
                "slot_name",
                ScriptValue::Str(slot_name(removed.slot).to_owned()),
            ),
            ("section", ScriptValue::Str(removed.section)),
        ]),
        Err(err) => fail_table(err.to_string()),
    })
}

fn equipped(shared: &SharedEquipment, _args: &[ScriptValue]) -> ScriptResult<ScriptValue> {
    Ok(equipped_array(&shared.equipped()))
}

fn equipment_stats(
    shared: &SharedEquipment,
    items: &SharedItems,
    _args: &[ScriptValue],
) -> ScriptResult<ScriptValue> {
    Ok(stats_table(&shared.stats(items), &shared.equipped()))
}

fn apply_upgrade(
    shared: &SharedEquipment,
    inventory: &SharedInventory,
    args: &[ScriptValue],
) -> ScriptResult<ScriptValue> {
    let item = str_arg(args, 0, "item")?;
    let upgrade = str_arg(args, 1, "upgrade")?;
    Ok(match shared.apply_upgrade(inventory, item, upgrade) {
        Ok(receipt) => table(vec![
            ("ok", ScriptValue::Bool(true)),
            ("item", ScriptValue::Str(receipt.item)),
            ("upgrade", ScriptValue::Str(receipt.upgrade)),
            ("target", opt_str(receipt.target.as_deref())),
            ("cost", ScriptValue::Int(receipt.cost)),
            ("value", ScriptValue::Number(f64::from(receipt.value))),
            ("money", ScriptValue::Int(receipt.money)),
            (
                "upgrades_applied",
                ScriptValue::Int(receipt.stats.upgrades_applied as i64),
            ),
        ]),
        Err(err) => fail_table(err.to_string()),
    })
}

fn upgrades(shared: &SharedEquipment, args: &[ScriptValue]) -> ScriptResult<ScriptValue> {
    let item = str_arg(args, 0, "item")?;
    Ok(array(
        shared
            .upgrades_of(item)
            .into_iter()
            .map(ScriptValue::Str)
            .collect(),
    ))
}

fn available_upgrades(shared: &SharedEquipment, args: &[ScriptValue]) -> ScriptResult<ScriptValue> {
    let item = str_arg(args, 0, "item")?;
    Ok(array(
        shared
            .available_upgrades(item)
            .iter()
            .map(|spec| {
                table(vec![
                    ("section", ScriptValue::Str(spec.section.clone())),
                    ("target", opt_str(spec.target.as_deref())),
                    ("cost", ScriptValue::Int(spec.cost)),
                    ("value", ScriptValue::Number(f64::from(spec.value))),
                    ("property", opt_str(spec.property.as_deref())),
                    ("name", opt_str(spec.name_id.as_deref())),
                    ("description", opt_str(spec.description_id.as_deref())),
                    ("icon", opt_str(spec.icon.as_deref())),
                    ("known", ScriptValue::Bool(spec.known)),
                    (
                        "has_script_hooks",
                        ScriptValue::Bool(spec.has_script_hooks),
                    ),
                ])
            })
            .collect(),
    ))
}

/// Registers the equipment natives of `gwe.actor.*` on the VM.
pub(crate) fn register(
    host: &Arc<dyn ScriptHost>,
    equipment: &SharedEquipment,
    inventory: &SharedInventory,
    items: &SharedItems,
) -> Result<(), LuaApiError> {
    macro_rules! reg {
        ($name:literal, $func:ident) => {{
            let equipment = equipment.clone();
            host.register_fn($name, native(move |args| $func(&equipment, args)))?;
        }};
    }
    reg!("gwe.actor._equipped", equipped);
    reg!("gwe.actor._upgrades", upgrades);
    reg!("gwe.actor._available_upgrades", available_upgrades);
    {
        let equipment = equipment.clone();
        let inventory = inventory.clone();
        host.register_fn(
            "gwe.actor._equip",
            native(move |args| equip(&equipment, &inventory, args)),
        )?;
    }
    {
        let equipment = equipment.clone();
        let inventory = inventory.clone();
        host.register_fn(
            "gwe.actor._unequip",
            native(move |args| unequip(&equipment, &inventory, args)),
        )?;
    }
    {
        let equipment = equipment.clone();
        let inventory = inventory.clone();
        host.register_fn(
            "gwe.actor._apply_upgrade",
            native(move |args| apply_upgrade(&equipment, &inventory, args)),
        )?;
    }
    {
        let equipment = equipment.clone();
        let items = items.clone();
        host.register_fn(
            "gwe.actor._equipment_stats",
            native(move |args| equipment_stats(&equipment, &items, args)),
        )?;
    }
    Ok(())
}

/// Lua prelude of the equipment bindings (evaluated once when the VM opens,
/// after [`crate::gameplay::actor::ACTOR_PRELUDE`]).
pub(crate) const EQUIPMENT_PRELUDE: &str = r#"
gwe = gwe or {}
gwe.actor = gwe.actor or {}

local actor = gwe.actor

local function equip_str(value, what, fname, level)
    if type(value) ~= "string" or not value:match("%S") then
        error(fname .. ": " .. what .. " must be a non-empty string", level or 3)
    end
    return value
end

-- Extends the existing `gwe.actor.state()`: the original fields are kept and
-- the equipped set's armour / weight / protection are added.
local actor_state = actor.state
function actor.state()
    local s = actor_state()
    local equip = actor._equipment_stats()
    if type(equip) == "table" and equip.ok then
        s.armor = equip.armor
        s.hit_fraction_actor = equip.hit_fraction_actor
        s.protection = equip.protection
        s.weight = equip.weight
        s.max_weight = equip.max_weight
        s.weight_bonus = equip.weight_bonus
        s.artefact_count = equip.artefact_count
        s.upgrades_applied = equip.upgrades_applied
        s.equipped = equip.equipped
    end
    return s
end

function actor.equip(item)
    equip_str(item, "item", "gwe.actor.equip", 2)
    local res = actor._equip(item)
    if type(res) == "table" and res.ok then
        return res
    end
    return nil, (type(res) == "table" and res.err) or "gwe.actor.equip failed"
end

function actor.unequip(slot_or_item)
    local kind = type(slot_or_item)
    if kind == "string" then
        equip_str(slot_or_item, "slot or item", "gwe.actor.unequip", 2)
    elseif kind ~= "number" then
        error("gwe.actor.unequip: expected a slot id or an item section", 2)
    end
    local res = actor._unequip(slot_or_item)
    if type(res) == "table" and res.ok then
        return res
    end
    return nil, (type(res) == "table" and res.err) or "gwe.actor.unequip failed"
end

function actor.equipped()
    return actor._equipped()
end

function actor.equipment_stats()
    return actor._equipment_stats()
end

function actor.apply_upgrade(item, upgrade)
    equip_str(item, "item", "gwe.actor.apply_upgrade", 2)
    equip_str(upgrade, "upgrade", "gwe.actor.apply_upgrade", 2)
    local res = actor._apply_upgrade(item, upgrade)
    if type(res) == "table" and res.ok then
        if gwe.events and gwe.events._dispatch then
            gwe.events._dispatch("money_changed", { money = res.money })
        end
        return res
    end
    return nil, (type(res) == "table" and res.err) or "gwe.actor.apply_upgrade failed"
end

function actor.upgrades(item)
    equip_str(item, "item", "gwe.actor.upgrades", 2)
    return actor._upgrades(item)
end

function actor.available_upgrades(item)
    equip_str(item, "item", "gwe.actor.available_upgrades", 2)
    return actor._available_upgrades(item)
end
"#;

#[cfg(test)]
mod tests {
    use super::*;
    use gwe_items::Inventory;

    #[test]
    fn empty_equipment_refuses_equip_and_reports_default_stats() {
        let shared = SharedEquipment::empty();
        assert!(shared.is_empty());
        assert!(format!("{shared:?}").contains("SharedEquipment"));
        let inventory = SharedInventory::new(Inventory::new());
        let err = shared.equip(&inventory, "stalker_outfit").unwrap_err();
        assert!(matches!(err, EquipError::NotInInventory(_)), "{err}");
        inventory.add("stalker_outfit", 1);
        let err = shared.equip(&inventory, "stalker_outfit").unwrap_err();
        assert!(matches!(err, EquipError::NotEquippable(_)), "{err}");
        assert!(shared.equipped().is_empty());
        assert!(shared.available_upgrades("stalker_outfit").is_empty());
        assert!(shared.upgrades_of("stalker_outfit").is_empty());
        let stats = shared.stats(&SharedItems::empty());
        assert_eq!(stats.armor, 0.0);
        assert_eq!(stats.upgrades_applied, 0);
        // Not owned at all → `NotOwned`; once held, the empty database has
        // no such upgrade node.
        let err = shared
            .apply_upgrade(&inventory, "bread", "up_firsta_stalker_outfit")
            .unwrap_err();
        assert!(matches!(err, EquipError::NotOwned(_)), "{err}");
        let err = shared
            .apply_upgrade(&inventory, "stalker_outfit", "up_firsta_stalker_outfit")
            .unwrap_err();
        assert!(matches!(err, EquipError::UnknownUpgrade(_)), "{err}");
    }
}