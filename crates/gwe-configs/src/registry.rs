//! Typed configuration registries (plan 45 §4.2, API-2a).
//!
//! [`ConfigDb`] stays a read-only typed database; this module mirrors its
//! typed views into owner-tagged [`gwe_registry::Registry`] tables so addons
//! can register, override and patch definitions with explicit owners and
//! deterministic order:
//!
//! * creatures ([`CreatureDef`]), zones ([`ZoneDef`]), traders
//!   ([`TradeDef`]), trade profiles ([`TradeProfileDef`]), discounts
//!   ([`DiscountDef`]), upgrade nodes/groups/effects/infos
//!   ([`UpgradeDef`], [`UpgradeGroupDef`], [`UpgradeEffectDef`],
//!   [`UpgradeInfoDef`]).
//! * [`ConfigRegistries::from_config`] registers every entry of a loaded
//!   [`ConfigDb`] as `Owner::Builtin("gwe-configs")` in database order
//!   (dogfooding: the same `register_ordered` path addons use).
//! * [`creature_value`] projects a creature record to a patchable
//!   [`gwe_registry::Value`] map for `PatchLayer` data patches.
//!
//! Wiring `gwe.registry.configs.*` and `[[patch]] target="creatures:..."` onto
//! these registries is API-2b.

use gwe_registry::{
    Ctx, HubError, Owner, Registry, RegistryError, RegistryHub, RegistryRef, RegisterOutcome,
    Value,
};

use crate::{
    ConfigDb, CreatureDef, DiscountDef, TradeDef, TradeProfileDef, UpgradeDef, UpgradeEffectDef,
    UpgradeGroupDef, UpgradeInfoDef, ZoneDef,
};

/// Builtin provider id of the parsed configuration data.
pub const BUILTIN_PROVIDER: &str = "gwe-configs";

/// Entry counts of a [`ConfigRegistries`] snapshot.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ConfigRegistryCounts {
    /// Creatures.
    pub creatures: usize,
    /// Zones.
    pub zones: usize,
    /// Traders (`trade_*.ltx` sections).
    pub trades: usize,
    /// Trade profiles (`buy_condition`/`sell_condition` sections).
    pub trade_profiles: usize,
    /// Discount sections.
    pub discounts: usize,
    /// Upgrade nodes.
    pub upgrades: usize,
    /// Upgrade groups.
    pub upgrade_groups: usize,
    /// Upgrade effects.
    pub upgrade_effects: usize,
    /// Technician upgrade infos.
    pub upgrade_infos: usize,
}

/// Owner-tagged registries of the typed configuration definitions (plan 45 §4.2).
#[derive(Clone, Debug)]
pub struct ConfigRegistries {
    creatures: Registry<String, CreatureDef>,
    zones: Registry<String, ZoneDef>,
    trades: Registry<String, TradeDef>,
    trade_profiles: Registry<String, TradeProfileDef>,
    discounts: Registry<String, DiscountDef>,
    upgrades: Registry<String, UpgradeDef>,
    upgrade_groups: Registry<String, UpgradeGroupDef>,
    upgrade_effects: Registry<String, UpgradeEffectDef>,
    upgrade_infos: Registry<String, UpgradeInfoDef>,
}

impl Default for ConfigRegistries {
    fn default() -> Self {
        Self::empty()
    }
}

impl ConfigRegistries {
    /// Empty registries.
    pub fn empty() -> Self {
        Self {
            creatures: Registry::new("configs.creatures"),
            zones: Registry::new("configs.zones"),
            trades: Registry::new("configs.trades"),
            trade_profiles: Registry::new("configs.trade_profiles"),
            discounts: Registry::new("configs.discounts"),
            upgrades: Registry::new("configs.upgrades"),
            upgrade_groups: Registry::new("configs.upgrade_groups"),
            upgrade_effects: Registry::new("configs.upgrade_effects"),
            upgrade_infos: Registry::new("configs.upgrade_infos"),
        }
    }

    /// Register every typed definition of `db` as builtin entries (keys are
    /// lower-cased section names, order is the database order).
    pub fn from_config(db: &ConfigDb) -> Self {
        let mut out = Self::empty();
        let mut ctx = Ctx::builtin(BUILTIN_PROVIDER);
        for (index, (key, def)) in db.creatures().iter().enumerate() {
            let _ = out.creatures.register_ordered(
                key.to_ascii_lowercase(),
                def.clone(),
                index as i32,
                &mut ctx,
            );
        }
        for (index, (key, def)) in db.zones().iter().enumerate() {
            let _ = out.zones.register_ordered(
                key.to_ascii_lowercase(),
                def.clone(),
                index as i32,
                &mut ctx,
            );
        }
        for (index, (key, def)) in db.trades().iter().enumerate() {
            let _ = out.trades.register_ordered(
                key.to_ascii_lowercase(),
                def.clone(),
                index as i32,
                &mut ctx,
            );
        }
        for (index, (key, def)) in db.trade_profiles().iter().enumerate() {
            let _ = out.trade_profiles.register_ordered(
                key.to_ascii_lowercase(),
                def.clone(),
                index as i32,
                &mut ctx,
            );
        }
        for (index, (key, def)) in db.discounts().iter().enumerate() {
            let _ = out.discounts.register_ordered(
                key.to_ascii_lowercase(),
                def.clone(),
                index as i32,
                &mut ctx,
            );
        }
        for (index, (key, def)) in db.upgrades().iter().enumerate() {
            let _ = out.upgrades.register_ordered(
                key.to_ascii_lowercase(),
                def.clone(),
                index as i32,
                &mut ctx,
            );
        }
        for (index, (key, def)) in db.upgrade_groups().iter().enumerate() {
            let _ = out.upgrade_groups.register_ordered(
                key.to_ascii_lowercase(),
                def.clone(),
                index as i32,
                &mut ctx,
            );
        }
        for (index, (key, def)) in db.upgrade_effects().iter().enumerate() {
            let _ = out.upgrade_effects.register_ordered(
                key.to_ascii_lowercase(),
                def.clone(),
                index as i32,
                &mut ctx,
            );
        }
        for (index, (key, def)) in db.upgrade_infos().iter().enumerate() {
            let _ = out.upgrade_infos.register_ordered(
                key.to_ascii_lowercase(),
                def.clone(),
                index as i32,
                &mut ctx,
            );
        }
        out
    }

    /// Register (or override) a creature definition.
    pub fn register_creature(
        &mut self,
        def: CreatureDef,
        ctx: &mut Ctx,
    ) -> Result<RegisterOutcome, RegistryError> {
        let key = def.section.to_ascii_lowercase();
        self.creatures.register(key, def, ctx)
    }

    /// Register (or override) a zone definition.
    pub fn register_zone(
        &mut self,
        def: ZoneDef,
        ctx: &mut Ctx,
    ) -> Result<RegisterOutcome, RegistryError> {
        let key = def.section.to_ascii_lowercase();
        self.zones.register(key, def, ctx)
    }

    /// Register (or override) a trade definition.
    pub fn register_trade(
        &mut self,
        def: TradeDef,
        ctx: &mut Ctx,
    ) -> Result<RegisterOutcome, RegistryError> {
        let key = def.section.to_ascii_lowercase();
        self.trades.register(key, def, ctx)
    }

    /// Register (or override) an upgrade node.
    pub fn register_upgrade(
        &mut self,
        def: UpgradeDef,
        ctx: &mut Ctx,
    ) -> Result<RegisterOutcome, RegistryError> {
        let key = def.section.to_ascii_lowercase();
        self.upgrades.register(key, def, ctx)
    }

    /// Creature by section (ASCII case-insensitive).
    pub fn creature(&self, section: &str) -> Option<&CreatureDef> {
        self.creatures.get(&section.to_ascii_lowercase())
    }

    /// Zone by section (ASCII case-insensitive).
    pub fn zone(&self, section: &str) -> Option<&ZoneDef> {
        self.zones.get(&section.to_ascii_lowercase())
    }

    /// Trade by section (ASCII case-insensitive).
    pub fn trade(&self, section: &str) -> Option<&TradeDef> {
        self.trades.get(&section.to_ascii_lowercase())
    }

    /// Trade profile by section (ASCII case-insensitive).
    pub fn trade_profile(&self, section: &str) -> Option<&TradeProfileDef> {
        self.trade_profiles.get(&section.to_ascii_lowercase())
    }

    /// Discount by section (ASCII case-insensitive).
    pub fn discount(&self, section: &str) -> Option<&DiscountDef> {
        self.discounts.get(&section.to_ascii_lowercase())
    }

    /// Upgrade node by section (ASCII case-insensitive).
    pub fn upgrade(&self, section: &str) -> Option<&UpgradeDef> {
        self.upgrades.get(&section.to_ascii_lowercase())
    }

    /// Upgrade group by section (ASCII case-insensitive).
    pub fn upgrade_group(&self, section: &str) -> Option<&UpgradeGroupDef> {
        self.upgrade_groups.get(&section.to_ascii_lowercase())
    }

    /// Upgrade effect by section (ASCII case-insensitive).
    pub fn upgrade_effect(&self, section: &str) -> Option<&UpgradeEffectDef> {
        self.upgrade_effects.get(&section.to_ascii_lowercase())
    }

    /// Upgrade info by section (ASCII case-insensitive).
    pub fn upgrade_info(&self, section: &str) -> Option<&UpgradeInfoDef> {
        self.upgrade_infos.get(&section.to_ascii_lowercase())
    }

    /// Mutable access to the creature registry.
    pub fn creatures_mut(&mut self) -> &mut Registry<String, CreatureDef> {
        &mut self.creatures
    }

    /// Creature registry.
    pub fn creatures(&self) -> &Registry<String, CreatureDef> {
        &self.creatures
    }

    /// Zone registry.
    pub fn zones(&self) -> &Registry<String, ZoneDef> {
        &self.zones
    }

    /// Trade registry.
    pub fn trades(&self) -> &Registry<String, TradeDef> {
        &self.trades
    }

    /// Trade profile registry.
    pub fn trade_profiles(&self) -> &Registry<String, TradeProfileDef> {
        &self.trade_profiles
    }

    /// Discount registry.
    pub fn discounts(&self) -> &Registry<String, DiscountDef> {
        &self.discounts
    }

    /// Upgrade node registry.
    pub fn upgrades(&self) -> &Registry<String, UpgradeDef> {
        &self.upgrades
    }

    /// Upgrade group registry.
    pub fn upgrade_groups(&self) -> &Registry<String, UpgradeGroupDef> {
        &self.upgrade_groups
    }

    /// Upgrade effect registry.
    pub fn upgrade_effects(&self) -> &Registry<String, UpgradeEffectDef> {
        &self.upgrade_effects
    }

    /// Upgrade info registry.
    pub fn upgrade_infos(&self) -> &Registry<String, UpgradeInfoDef> {
        &self.upgrade_infos
    }

    /// Entry counts per registry.
    pub fn counts(&self) -> ConfigRegistryCounts {
        ConfigRegistryCounts {
            creatures: self.creatures.len(),
            zones: self.zones.len(),
            trades: self.trades.len(),
            trade_profiles: self.trade_profiles.len(),
            discounts: self.discounts.len(),
            upgrades: self.upgrades.len(),
            upgrade_groups: self.upgrade_groups.len(),
            upgrade_effects: self.upgrade_effects.len(),
            upgrade_infos: self.upgrade_infos.len(),
        }
    }

    /// Remove every entry owned by `owner` from all registries; returns the
    /// per-registry counts in [`ConfigRegistryCounts`] order.
    pub fn remove_owner(&mut self, owner: &Owner) -> ConfigRegistryCounts {
        ConfigRegistryCounts {
            creatures: self.creatures.remove_owner(owner),
            zones: self.zones.remove_owner(owner),
            trades: self.trades.remove_owner(owner),
            trade_profiles: self.trade_profiles.remove_owner(owner),
            discounts: self.discounts.remove_owner(owner),
            upgrades: self.upgrades.remove_owner(owner),
            upgrade_groups: self.upgrade_groups.remove_owner(owner),
            upgrade_effects: self.upgrade_effects.remove_owner(owner),
            upgrade_infos: self.upgrade_infos.remove_owner(owner),
        }
    }

    /// Move the registries into a shared [`RegistryHub`] as `gwe-configs`.
    pub fn into_hub(self, hub: &RegistryHub) -> Result<RegistryRef<Self>, HubError> {
        hub.insert("gwe-configs.registries", self)
    }
}

/// Project a creature definition to a patchable [`Value`] map (`section`,
/// `class`, `visual`, `script`, `spec`, `community`).
pub fn creature_value(def: &CreatureDef) -> Value {
    Value::map([
        ("section", Value::Str(def.section.clone())),
        ("class", Value::Str(def.class.clone())),
        (
            "visual",
            def.visual
                .as_ref()
                .map(|v| Value::Str(v.clone()))
                .unwrap_or(Value::Null),
        ),
        (
            "script",
            def.script
                .as_ref()
                .map(|v| Value::Str(v.clone()))
                .unwrap_or(Value::Null),
        ),
        (
            "spec",
            def.spec
                .as_ref()
                .map(|v| Value::Str(v.clone()))
                .unwrap_or(Value::Null),
        ),
        (
            "community",
            def.community
                .as_ref()
                .map(|v| Value::Str(v.clone()))
                .unwrap_or(Value::Null),
        ),
    ])
}
