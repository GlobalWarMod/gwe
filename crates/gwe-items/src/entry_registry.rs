//! Item and weapon registries (plan 45 §4.3, API-2a).
//!
//! [`ItemRegistry`] stays the LTX loader and read-only lookup; this module
//! mirrors its definitions into owner-tagged [`gwe_registry::Registry`] tables
//! so addons can register or override items and weapons with explicit owners,
//! order and conflict policy:
//!
//! * [`ItemRegistries::from_items`] registers every item definition as
//!   `Owner::Builtin("gwe-items")` in load order and every weapon
//!   ([`WeaponStats`]) in its own registry.
//! * [`item_value`] / [`weapon_value`] project records to patchable
//!   [`gwe_registry::Value`] maps for `PatchLayer` data patches.
//!
//! Wiring `gwe.items.register` / `gwe.registry.items.*` (and `WeaponDef` /
//! `AmmoDef` registries of §4.3) is API-2b.

use gwe_registry::{
    Ctx, HubError, Owner, Registry, RegistryError, RegistryHub, RegistryRef, RegisterOutcome,
    Value,
};

use crate::{ItemDef, ItemKind, ItemRegistry, WeaponStats};

/// Builtin provider id of the parsed item/weapon data.
pub const BUILTIN_PROVIDER: &str = "gwe-items";

/// Owner-tagged item and weapon registries (plan 45 §4.3).
#[derive(Clone, Debug)]
pub struct ItemRegistries {
    items: Registry<String, ItemDef>,
    weapons: Registry<String, WeaponStats>,
}

impl Default for ItemRegistries {
    fn default() -> Self {
        Self::empty()
    }
}

impl ItemRegistries {
    /// Empty registries.
    pub fn empty() -> Self {
        Self {
            items: Registry::new("items"),
            weapons: Registry::new("weapons"),
        }
    }

    /// Register every definition of `source` as builtin entries (keys are
    /// lower-cased section names, order is the load order; weapons go to the
    /// weapon registry as well).
    pub fn from_items(source: &ItemRegistry) -> Self {
        let mut out = Self::empty();
        let mut ctx = Ctx::builtin(BUILTIN_PROVIDER);
        for (index, def) in source.defs().iter().enumerate() {
            let key = def.section.to_ascii_lowercase();
            let _ = out
                .items
                .register_ordered(key.clone(), def.clone(), index as i32, &mut ctx);
            if def.kind == ItemKind::Weapon {
                if let Some(weapon) = &def.weapon {
                    let _ = out
                        .weapons
                        .register_ordered(key, weapon.clone(), index as i32, &mut ctx);
                }
            }
        }
        out
    }

    /// Register (or override) one item definition. The key is the lower-cased
    /// section name.
    pub fn register_item(
        &mut self,
        def: ItemDef,
        ctx: &mut Ctx,
    ) -> Result<RegisterOutcome, RegistryError> {
        let key = def.section.to_ascii_lowercase();
        self.items.register(key, def, ctx)
    }

    /// Register (or override) one weapon record.
    pub fn register_weapon(
        &mut self,
        section: &str,
        stats: WeaponStats,
        ctx: &mut Ctx,
    ) -> Result<RegisterOutcome, RegistryError> {
        self.weapons
            .register(section.to_ascii_lowercase(), stats, ctx)
    }

    /// Item by section (ASCII case-insensitive).
    pub fn lookup(&self, section: &str) -> Option<&ItemDef> {
        self.items.get(&section.to_ascii_lowercase())
    }

    /// Weapon stats by section (ASCII case-insensitive).
    pub fn weapon(&self, section: &str) -> Option<&WeaponStats> {
        self.weapons.get(&section.to_ascii_lowercase())
    }

    /// Number of registered items.
    pub fn len(&self) -> usize {
        self.items.len()
    }

    /// True when no item is registered.
    pub fn is_empty(&self) -> bool {
        self.items.is_empty()
    }

    /// Number of registered weapons.
    pub fn weapon_count(&self) -> usize {
        self.weapons.len()
    }

    /// Underlying item registry.
    pub fn items(&self) -> &Registry<String, ItemDef> {
        &self.items
    }

    /// Mutable access to the item registry.
    pub fn items_mut(&mut self) -> &mut Registry<String, ItemDef> {
        &mut self.items
    }

    /// Underlying weapon registry.
    pub fn weapons(&self) -> &Registry<String, WeaponStats> {
        &self.weapons
    }

    /// Mutable access to the weapon registry.
    pub fn weapons_mut(&mut self) -> &mut Registry<String, WeaponStats> {
        &mut self.weapons
    }

    /// Owner of an item entry, if registered.
    pub fn owner_of(&self, section: &str) -> Option<&Owner> {
        self.items
            .get_entry(&section.to_ascii_lowercase())
            .map(|entry| &entry.owner)
    }

    /// Remove every item and weapon owned by `owner`. Returns
    /// `(items, weapons)`.
    pub fn remove_owner(&mut self, owner: &Owner) -> (usize, usize) {
        (self.items.remove_owner(owner), self.weapons.remove_owner(owner))
    }

    /// Move the registries into a shared [`RegistryHub`] as `gwe-items`.
    pub fn into_hub(self, hub: &RegistryHub) -> Result<RegistryRef<Self>, HubError> {
        hub.insert("gwe-items.registries", self)
    }
}

/// Project an item definition to a patchable [`Value`] map (`section`,
/// `name_id`, `weight`, `cost`, `kind`, `class`).
pub fn item_value(def: &ItemDef) -> Value {
    Value::map([
        ("section", Value::Str(def.section.clone())),
        ("name_id", Value::Str(def.name_id.clone())),
        ("weight", Value::Float(f64::from(def.weight))),
        ("cost", Value::Int(def.cost)),
        ("kind", Value::Str(def.kind.as_str().to_string())),
        ("class", Value::Str(def.class.clone())),
    ])
}

/// Project weapon stats to a patchable [`Value`] map (`hit_power`, `rpm`,
/// `mag_size`, `fire_modes`, `ammo_class`).
pub fn weapon_value(stats: &WeaponStats) -> Value {
    Value::map([
        (
            "hit_power",
            stats
                .hit_power
                .map(|v| Value::Float(f64::from(v)))
                .unwrap_or(Value::Null),
        ),
        (
            "rpm",
            stats
                .rpm
                .map(|v| Value::Float(f64::from(v)))
                .unwrap_or(Value::Null),
        ),
        (
            "mag_size",
            stats
                .mag_size
                .map(|v| Value::Int(i64::from(v)))
                .unwrap_or(Value::Null),
        ),
        (
            "fire_modes",
            Value::List(stats.fire_modes.iter().map(|m| Value::Int(i64::from(*m))).collect()),
        ),
        (
            "ammo_class",
            Value::List(stats.ammo_class.iter().cloned().map(Value::Str).collect()),
        ),
    ])
}
