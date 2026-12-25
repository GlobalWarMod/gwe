//! HUD registries on `gwe-registry` (plan 48, wave 2C-2, API-2a style):
//! owners, deterministic order, override policy and scope cleanup.
//!
//! | registry | key | record |
//! |---|---|---|
//! | [`HudSlotRegistry`] | `player_hud_section` | [`HudProfileDef`] (hands) |
//! | [`HudHandsBindingRegistry`] | actor / outfit section | [`HudHandsBinding`] |
//! | [`HudProfileRegistry`] | weapon HUD section | [`HudProfileDef`] (weapon) |
//! | [`HudRigRegistry`] | weapon / item section | [`HudRigProfile`] |
//! | [`LaserRegistry`] | weapon / addon section | [`LaserConfig`] |
//!
//! [`HudRegistries`] bundles all five; parsed config data is registered as
//! `Owner::Builtin("gwe-items")`, so addons can override or extend it through
//! the regular `gwe-registry` API and remove everything on scope release.

use std::path::Path;

use gwe_registry::{
    ConflictRecord, Ctx, Entry, HubError, Owner, RegisterOutcome, Registry, RegistryError,
    RegistryHub, RegistryRef,
};

use crate::attachment::defs::HudAttach;
use crate::attachment::registry::AttachmentRegistries;
use crate::entry_registry::BUILTIN_PROVIDER;

use super::laser::LaserConfig;
use super::parser::ParsedHud;
use super::state::{HudActiveAddon, HudActiveItem};
use super::types::*;

macro_rules! hud_registry_newtype {
    ($(#[$meta:meta])* $name:ident, $value:ty, $default_name:literal) => {
        $(#[$meta])*
        #[derive(Clone, Debug)]
        pub struct $name {
            inner: Registry<String, $value>,
        }

        impl Default for $name {
            fn default() -> Self {
                Self::new($default_name)
            }
        }

        impl $name {
            /// Empty registry with `name`.
            pub fn new(name: &str) -> Self {
                Self {
                    inner: Registry::new(name),
                }
            }

            /// Underlying `gwe-registry` registry.
            pub fn inner(&self) -> &Registry<String, $value> {
                &self.inner
            }

            /// Mutable access to the underlying registry.
            pub fn inner_mut(&mut self) -> &mut Registry<String, $value> {
                &mut self.inner
            }

            /// Registry name.
            pub fn name(&self) -> &str {
                self.inner.name()
            }

            /// Number of records.
            pub fn len(&self) -> usize {
                self.inner.len()
            }

            /// True when no record is registered.
            pub fn is_empty(&self) -> bool {
                self.inner.is_empty()
            }

            /// True when `id` is registered (ASCII case-insensitive).
            pub fn contains(&self, id: &str) -> bool {
                self.inner.contains(&id.to_ascii_lowercase())
            }

            /// Record by id (ASCII case-insensitive).
            pub fn get(&self, id: &str) -> Option<&$value> {
                self.inner.get(&id.to_ascii_lowercase())
            }

            /// Entry (value + owner + order) by id.
            pub fn get_entry(&self, id: &str) -> Option<&Entry<String, $value>> {
                self.inner.get_entry(&id.to_ascii_lowercase())
            }

            /// Owner of a record, when registered.
            pub fn owner_of(&self, id: &str) -> Option<&Owner> {
                self.get_entry(id).map(|entry| &entry.owner)
            }

            /// Register (or override) a record; the key is lower-cased.
            pub fn register(
                &mut self,
                id: &str,
                value: $value,
                ctx: &mut Ctx,
            ) -> Result<RegisterOutcome, RegistryError> {
                self.inner.register(id.to_ascii_lowercase(), value, ctx)
            }

            /// Register with an explicit `order`.
            pub fn register_ordered(
                &mut self,
                id: &str,
                value: $value,
                order: i32,
                ctx: &mut Ctx,
            ) -> Result<RegisterOutcome, RegistryError> {
                self.inner
                    .register_ordered(id.to_ascii_lowercase(), value, order, ctx)
            }

            /// Remove a record (`Registry::remove` ownership rules).
            pub fn remove(
                &mut self,
                id: &str,
                ctx: &Ctx,
            ) -> Result<Option<Entry<String, $value>>, RegistryError> {
                self.inner.remove(&id.to_ascii_lowercase(), ctx)
            }

            /// Remove every record owned by `owner`.
            pub fn remove_owner(&mut self, owner: &Owner) -> usize {
                self.inner.remove_owner(owner)
            }

            /// Records in `gwe-registry` order.
            pub fn iter(&self) -> impl Iterator<Item = (&String, &Entry<String, $value>)> + '_ {
                self.inner.iter()
            }

            /// Recorded registration / patch conflicts.
            pub fn conflicts(&self) -> &[ConflictRecord] {
                self.inner.conflicts()
            }

            /// Monotonic version (cache key).
            pub fn version(&self) -> u64 {
                self.inner.version()
            }
        }
    };
}
hud_registry_newtype!(
    /// Hands profiles keyed by `player_hud_section` (`[actor_hud*]`).
    HudSlotRegistry,
    HudProfileDef,
    "hud_slots"
);

hud_registry_newtype!(
    /// Actor / outfit section -> hands sections of its two slots.
    HudHandsBindingRegistry,
    HudHandsBinding,
    "hud_hands_bindings"
);

hud_registry_newtype!(
    /// Weapon HUD sections keyed by the HUD section name (`wpn_*_hud`).
    HudProfileRegistry,
    HudProfileDef,
    "hud_profiles"
);

hud_registry_newtype!(
    /// Resolved HUD rig profiles keyed by the weapon / item section.
    HudRigRegistry,
    HudRigProfile,
    "hud_rigs"
);

hud_registry_newtype!(
    /// Laser (ЛЦУ) metadata keyed by weapon / addon section.
    LaserRegistry,
    LaserConfig,
    "lasers"
);

/// Counters of a [`HudRegistries`] bundle.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct HudCounts {
    /// Hands profiles (`HudSlotRegistry`).
    pub slot_profiles: usize,
    /// Actor / outfit hands bindings.
    pub hands_bindings: usize,
    /// Weapon HUD sections (`HudProfileRegistry`).
    pub hud_profiles: usize,
    /// Resolved rig profiles (`HudRigRegistry`).
    pub rigs: usize,
    /// Laser metadata records (`LaserRegistry`).
    pub lasers: usize,
    /// Anchors over all hands profiles.
    pub anchors: usize,
    /// Profiles carrying measures.
    pub measures: usize,
    /// Profiles carrying at least one `_16x9` key.
    pub wide_16x9: usize,
}

/// Result of [`HudRegistries::remove_owner`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct HudOwnerRemoval {
    /// Removed hands profiles.
    pub slot_profiles: usize,
    /// Removed hands bindings.
    pub hands_bindings: usize,
    /// Removed weapon HUD profiles.
    pub hud_profiles: usize,
    /// Removed rig profiles.
    pub rigs: usize,
    /// Removed laser records.
    pub lasers: usize,
}

impl HudOwnerRemoval {
    /// Total removed records.
    pub fn total(&self) -> usize {
        self.slot_profiles + self.hands_bindings + self.hud_profiles + self.rigs + self.lasers
    }
}

/// Bundle of the five HUD registries (dogfooding `gwe-registry`).
#[derive(Clone, Debug, Default)]
pub struct HudRegistries {
    slots: HudSlotRegistry,
    bindings: HudHandsBindingRegistry,
    profiles: HudProfileRegistry,
    rigs: HudRigRegistry,
    lasers: LaserRegistry,
}

impl HudRegistries {
    /// Registries with their names but without any record.
    pub fn empty() -> Self {
        Self {
            slots: HudSlotRegistry::default(),
            bindings: HudHandsBindingRegistry::default(),
            profiles: HudProfileRegistry::default(),
            rigs: HudRigRegistry::default(),
            lasers: LaserRegistry::default(),
        }
    }

    /// Register parsed config data as builtins (`Owner::Builtin("gwe-items")`).
    pub fn from_parsed(parsed: &ParsedHud) -> Self {
        let mut out = Self::empty();
        let mut ctx = Ctx::builtin(BUILTIN_PROVIDER);
        for (index, profile) in parsed.hands.iter().enumerate() {
            let _ = out.slots.register_ordered(
                &profile.section.clone(),
                profile.clone(),
                index as i32,
                &mut ctx,
            );
        }
        for (index, binding) in parsed.bindings.iter().enumerate() {
            let _ = out.bindings.register_ordered(
                &binding.section.clone(),
                binding.clone(),
                index as i32,
                &mut ctx,
            );
        }
        for (index, profile) in parsed.profiles.iter().enumerate() {
            let _ = out.profiles.register_ordered(
                &profile.section.clone(),
                profile.clone(),
                index as i32,
                &mut ctx,
            );
        }
        for (index, rig) in parsed.rigs.iter().enumerate() {
            let _ = out.rigs.register_ordered(
                &rig.section.clone(),
                rig.clone(),
                index as i32,
                &mut ctx,
            );
        }
        for (index, laser) in parsed.lasers.iter().enumerate() {
            let _ = out.lasers.register_ordered(
                &laser.section.clone(),
                laser.clone(),
                index as i32,
                &mut ctx,
            );
        }
        out
    }

    /// Parse the game configs under `root` (tolerant: a missing root yields
    /// empty registries) and build the registries from them.
    pub fn from_configs(root: &Path) -> Self {
        Self::from_parsed(&ParsedHud::load(root))
    }

    /// Counters of the bundle.
    pub fn counts(&self) -> HudCounts {
        let anchors = self.slots.iter().map(|(_, e)| e.value.anchor_count()).sum();
        let measures = self
            .profiles
            .iter()
            .filter(|(_, e)| e.value.measures.is_some())
            .count()
            + self
                .slots
                .iter()
                .filter(|(_, e)| e.value.measures.is_some())
                .count();
        let wide_16x9 = self
            .profiles
            .iter()
            .filter(|(_, e)| e.value.measures.as_ref().is_some_and(|m| m.has_16x9))
            .count()
            + self
                .slots
                .iter()
                .filter(|(_, e)| e.value.measures.as_ref().is_some_and(|m| m.has_16x9))
                .count();
        HudCounts {
            slot_profiles: self.slots.len(),
            hands_bindings: self.bindings.len(),
            hud_profiles: self.profiles.len(),
            rigs: self.rigs.len(),
            lasers: self.lasers.len(),
            anchors,
            measures,
            wide_16x9,
        }
    }

    /// Move the bundle into a shared [`RegistryHub`] as `gwe-items.hud`.
    pub fn into_hub(self, hub: &RegistryHub) -> Result<RegistryRef<Self>, HubError> {
        hub.insert("gwe-items.hud", self)
    }

    /// Remove every record owned by `owner` from all five registries.
    pub fn remove_owner(&mut self, owner: &Owner) -> HudOwnerRemoval {
        HudOwnerRemoval {
            slot_profiles: self.slots.remove_owner(owner),
            hands_bindings: self.bindings.remove_owner(owner),
            hud_profiles: self.profiles.remove_owner(owner),
            rigs: self.rigs.remove_owner(owner),
            lasers: self.lasers.remove_owner(owner),
        }
    }

    /// Hands profile registry (`player_hud_section` -> profile).
    pub fn slots(&self) -> &HudSlotRegistry {
        &self.slots
    }

    /// Mutable hands profile registry.
    pub fn slots_mut(&mut self) -> &mut HudSlotRegistry {
        &mut self.slots
    }

    /// Hands binding registry (actor / outfit -> hands sections).
    pub fn bindings(&self) -> &HudHandsBindingRegistry {
        &self.bindings
    }

    /// Mutable hands binding registry.
    pub fn bindings_mut(&mut self) -> &mut HudHandsBindingRegistry {
        &mut self.bindings
    }

    /// Weapon HUD profile registry (HUD section -> profile).
    pub fn profiles(&self) -> &HudProfileRegistry {
        &self.profiles
    }

    /// Mutable weapon HUD profile registry.
    pub fn profiles_mut(&mut self) -> &mut HudProfileRegistry {
        &mut self.profiles
    }

    /// Rig profile registry (weapon / item section -> rig).
    pub fn rigs(&self) -> &HudRigRegistry {
        &self.rigs
    }

    /// Mutable rig profile registry.
    pub fn rigs_mut(&mut self) -> &mut HudRigRegistry {
        &mut self.rigs
    }

    /// Laser metadata registry.
    pub fn lasers(&self) -> &LaserRegistry {
        &self.lasers
    }

    /// Mutable laser metadata registry.
    pub fn lasers_mut(&mut self) -> &mut LaserRegistry {
        &mut self.lasers
    }

    /// Hands profile by `player_hud_section`.
    pub fn hands_profile(&self, section: &str) -> Option<&HudProfileDef> {
        self.slots.get(section)
    }

    /// Hands binding of an actor / outfit section.
    pub fn binding(&self, section: &str) -> Option<&HudHandsBinding> {
        self.bindings.get(section)
    }

    /// Hands profile of `slot` for an actor / outfit section; falls back to a
    /// direct hands profile key and then to the right-hand section.
    pub fn hands_for(&self, outfit_or_actor: &str, slot: HudSlot) -> Option<&HudProfileDef> {
        if let Some(binding) = self.bindings.get(outfit_or_actor) {
            if let Some(section) = binding.section_for(slot) {
                if let Some(profile) = self.slots.get(section) {
                    return Some(profile);
                }
            }
        }
        if let Some(profile) = self.slots.get(outfit_or_actor) {
            if slot == HudSlot::Left {
                if let Some(left) = &profile.left_section {
                    if let Some(left_profile) = self.slots.get(left) {
                        return Some(left_profile);
                    }
                }
            }
            return Some(profile);
        }
        None
    }

    /// Hands section name of `slot` for an actor / outfit section.
    pub fn hands_section_for(&self, outfit_or_actor: &str, slot: HudSlot) -> Option<&str> {
        if let Some(binding) = self.bindings.get(outfit_or_actor) {
            if let Some(section) = binding.section_for(slot) {
                return Some(section);
            }
        }
        self.slots
            .get(outfit_or_actor)
            .map(|p| p.section.as_str())
    }

    /// Weapon HUD profile by HUD section.
    pub fn profile(&self, hud_section: &str) -> Option<&HudProfileDef> {
        self.profiles.get(hud_section)
    }

    /// Rig profile by weapon / item section.
    pub fn rig(&self, section: &str) -> Option<&HudRigProfile> {
        self.rigs.get(section)
    }

    /// Rig profile searched by its HUD section (first registered match in
    /// registry order).
    pub fn rig_by_hud_section(&self, hud_section: &str) -> Option<&HudRigProfile> {
        self.rigs
            .iter()
            .map(|(_, entry)| &entry.value)
            .find(|rig| {
                rig.hud_section
                    .as_deref()
                    .is_some_and(|h| h.eq_ignore_ascii_case(hud_section))
            })
    }

    /// Laser metadata by weapon / addon section.
    pub fn laser(&self, section: &str) -> Option<&LaserConfig> {
        self.lasers.get(section)
    }

    /// Rig profile with the anchors of `hands_section` merged in (if that
    /// hands profile is registered).
    pub fn rig_with_hands(&self, weapon_section: &str, hands_section: &str) -> Option<HudRigProfile> {
        let rig = self.rigs.get(weapon_section)?.clone();
        match self.slots.get(hands_section) {
            Some(hands) => Some(rig.with_hands(hands)),
            None => Some(rig),
        }
    }

    /// Resolve the active HUD item of `section` from the rig / profile
    /// registries: section, HUD section and HUD model.
    pub fn resolve_item(&self, section: &str) -> Option<HudActiveItem> {
        if let Some(rig) = self.rigs.get(section) {
            let mut item = HudActiveItem::new(&rig.section);
            item.hud_section = rig.hud_section.clone();
            item.visual = rig.visual.clone();
            return Some(item);
        }
        if let Some(profile) = self.profiles.get(section) {
            let mut item = HudActiveItem::new(&profile.section);
            item.hud_section = Some(profile.section.clone());
            item.visual = profile.visual.clone();
            return Some(item);
        }
        let fallback = format!("{section}_hud");
        let profile = self.profiles.get(&fallback)?;
        let mut item = HudActiveItem::new(section);
        item.hud_section = Some(profile.section.clone());
        item.visual = profile.visual.clone();
        Some(item)
    }

    /// Resolve the HUD representation of an addon: reuses
    /// [`AttachmentRegistries::hud_attach`] and falls back to the attachment
    /// definition / default [`HudAttach`]; laser metadata comes from the laser
    /// registry or from `AttachmentDef::laser`.
    pub fn resolve_addon(
        &self,
        attachments: &AttachmentRegistries,
        section: &str,
    ) -> Option<HudActiveAddon> {
        let def = attachments.attachment(section);
        let laser = self.lasers.get(section).cloned().or_else(|| {
            def.and_then(|d| d.laser.as_ref())
                .map(|p| LaserConfig::from_params(section, p))
        });
        let hud = match attachments.hud_attach().get(section) {
            Some(attach) => attach.clone(),
            None => match def {
                Some(def) => {
                    let mut attach = HudAttach::new(&def.section);
                    attach.visual = def.visual.clone();
                    attach.visual_right = def.visual_right.clone();
                    attach.hide_bones = def.hide_bones.clone();
                    attach.show_bones = def.show_bones.clone();
                    attach
                }
                None if laser.is_some() => HudAttach::new(section),
                None => return None,
            },
        };
        Some(HudActiveAddon {
            section: section.to_ascii_lowercase(),
            hud,
            laser,
        })
    }

    /// Config diagnostics: dangling hands bindings, rigs pointing at missing
    /// HUD sections, profiles without a visual, invalid laser metadata.
    /// Capped at 128 messages.
    pub fn validate(&self) -> Vec<String> {
        let mut out: Vec<String> = Vec::new();
        let mut push = |message: String| {
            if out.len() < 128 {
                out.push(message);
            }
        };
        for (_, entry) in self.bindings.iter() {
            let binding = &entry.value;
            for (slot, section) in [
                (HudSlot::Right, binding.right.as_ref()),
                (HudSlot::Left, binding.left.as_ref()),
            ] {
                if let Some(section) = section {
                    if !self.slots.contains(section) {
                        push(format!(
                            "[{}]: hands binding `{}` names unknown hands section `{section}`",
                            binding.section,
                            slot.as_str()
                        ));
                    }
                }
            }
            if binding.right.is_none() && binding.left.is_some() {
                push(format!(
                    "[{}]: hands binding has a left section without a right one",
                    binding.section
                ));
            }
        }
        for (_, entry) in self.slots.iter() {
            let profile = &entry.value;
            if profile.kind != HudProfileKind::Hands {
                push(format!(
                    "[{}]: hands profile has kind `{}`",
                    profile.section,
                    profile.kind.as_str()
                ));
            }
            if profile.visual.is_none() {
                push(format!("[{}]: hands profile has no visual", profile.section));
            }
            if let Some(left) = &profile.left_section {
                if !self.slots.contains(left) {
                    push(format!(
                        "[{}]: left hands section `{left}` is not registered",
                        profile.section
                    ));
                }
            }
        }
        for (_, entry) in self.profiles.iter() {
            let profile = &entry.value;
            if profile.kind != HudProfileKind::Weapon {
                push(format!(
                    "[{}]: weapon HUD profile has kind `{}`",
                    profile.section,
                    profile.kind.as_str()
                ));
            }
            if profile.visual.is_none() {
                push(format!("[{}]: weapon HUD profile has no visual", profile.section));
            }
        }
        for (_, entry) in self.rigs.iter() {
            let rig = &entry.value;
            if let Some(hud) = &rig.hud_section {
                if !self.profiles.contains(hud) && !self.slots.contains(hud) {
                    push(format!(
                        "[{}]: rig names unknown HUD section `{hud}`",
                        rig.section
                    ));
                }
            }
            if rig.visual.is_none() && rig.hud_section.is_none() {
                push(format!(
                    "[{}]: rig has neither a HUD section nor a visual",
                    rig.section
                ));
            }
        }
        for (_, entry) in self.lasers.iter() {
            let laser = &entry.value;
            if !laser.is_valid() {
                push(format!(
                    "[{}]: invalid laser metadata (range={}, pixels={}..={}, attenuation={})",
                    laser.section,
                    laser.range,
                    laser.min_pixels,
                    laser.max_pixels,
                    laser.attenuation
                ));
            }
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gwe_registry::{AddonId, ConflictPolicy, Ctx, Owner};

    fn addon_ctx(id: &str) -> Ctx {
        Ctx::addon(AddonId::parse(id).unwrap())
    }

    #[test]
    fn addon_overrides_and_scope_cleanup() {
        let mut regs = HudRegistries::empty();
        let mut builtin = Ctx::builtin(BUILTIN_PROVIDER);
        let mut hands = HudProfileDef::new("actor_hud", HudProfileKind::Hands);
        hands.visual = Some("dynamics\\weapons\\wpn_hand\\wpn_hand_01".to_owned());
        hands.anchors = vec![HudAnchor::new(0, "lead_gun"), HudAnchor::new(1, "l_hand")];
        regs.slots_mut()
            .register("actor_hud", hands.clone(), &mut builtin)
            .unwrap();

        let mut ctx = addon_ctx("my_hud_addon");
        let mut custom = HudProfileDef::new("actor_hud_custom", HudProfileKind::Hands);
        custom.visual = Some("dynamics\\weapons\\wpn_hand\\custom".to_owned());
        let outcome = regs
            .slots_mut()
            .register("actor_hud_custom", custom, &mut ctx)
            .unwrap();
        assert!(matches!(outcome, RegisterOutcome::Inserted));
        assert_eq!(
            regs.slots_mut().owner_of("actor_hud_custom"),
            Some(&Owner::addon(AddonId::parse("my_hud_addon").unwrap()))
        );

        // Override a builtin record with the same key.
        let mut override_profile = HudProfileDef::new("actor_hud", HudProfileKind::Hands);
        override_profile.visual = Some("dynamics\\weapons\\wpn_hand\\override".to_owned());
        let outcome = regs
            .slots_mut()
            .register("actor_hud", override_profile, &mut ctx)
            .unwrap();
        assert!(matches!(outcome, RegisterOutcome::ReplacedConflict));
        assert_eq!(
            regs.hands_profile("actor_hud").unwrap().visual.as_deref(),
            Some("dynamics\\weapons\\wpn_hand\\override")
        );
        assert!(!regs.slots_mut().conflicts().is_empty());

        // Deny policy rejects foreign overrides.
        let mut deny_regs = HudRegistries::empty();
        let mut builtin = Ctx::builtin(BUILTIN_PROVIDER);
        deny_regs
            .slots_mut()
            .inner_mut()
            .set_policy(ConflictPolicy::Deny);
        deny_regs
            .slots_mut()
            .register("actor_hud", hands, &mut builtin)
            .unwrap();
        let err = deny_regs
            .slots_mut()
            .register(
                "actor_hud",
                HudProfileDef::new("actor_hud", HudProfileKind::Hands),
                &mut ctx,
            )
            .unwrap_err();
        assert!(matches!(err, RegistryError::Duplicate { .. }));

        let removed = regs.remove_owner(&Owner::addon(AddonId::parse("my_hud_addon").unwrap()));
        assert_eq!(removed.slot_profiles, 2);
        assert_eq!(removed.total(), 2);
        assert!(!regs.slots_mut().contains("actor_hud_custom"));
        assert!(!regs.slots_mut().contains("actor_hud"), "override transfers ownership");
    }

    #[test]
    fn rig_resolution_and_addon_reuse() {
        let mut regs = HudRegistries::empty();
        let mut ctx = Ctx::builtin(BUILTIN_PROVIDER);
        let mut hands = HudProfileDef::new("actor_hud", HudProfileKind::Hands);
        hands.visual = Some("wpn_hand_01".to_owned());
        hands.anchors = vec![HudAnchor::new(0, "lead_gun"), HudAnchor::new(1, "l_hand")];
        regs.slots_mut().register("actor_hud", hands, &mut ctx).unwrap();
        let mut binding = HudHandsBinding::new("outfit_test");
        binding.right = Some("actor_hud".to_owned());
        regs.bindings_mut()
            .register("outfit_test", binding, &mut ctx)
            .unwrap();
        let mut profile = HudProfileDef::new("wpn_test_hud", HudProfileKind::Weapon);
        profile.visual = Some("wpn_test_hud.ogf".to_owned());
        profile.measures = Some(HudMeasures::new(true));
        regs.profiles_mut()
            .register("wpn_test_hud", profile, &mut ctx)
            .unwrap();
        let mut rig = HudRigProfile::new("wpn_test");
        rig.hud_section = Some("wpn_test_hud".to_owned());
        rig.visual = Some("wpn_test_hud.ogf".to_owned());
        rig.fov = Some(0.78);
        regs.rigs_mut().register("wpn_test", rig, &mut ctx).unwrap();
        regs.lasers_mut()
            .register("lsa_test", LaserConfig::dot("lsa_test").with_range(42.0), &mut ctx)
            .unwrap();

        let resolved = regs.hands_for("outfit_test", HudSlot::Left).unwrap();
        assert_eq!(resolved.section, "actor_hud");
        assert_eq!(resolved.anchor_for_slot(HudSlot::Left), Some("l_hand"));
        let rig = regs.rig_with_hands("wpn_test", "actor_hud").unwrap();
        assert_eq!(rig.hands_section.as_deref(), Some("actor_hud"));
        assert_eq!(rig.anchor_for_slot(HudSlot::Right), Some("lead_gun"));
        assert_eq!(regs.rig_by_hud_section("wpn_test_hud").unwrap().section, "wpn_test");

        let item = regs.resolve_item("wpn_test").unwrap();
        assert_eq!(item.section, "wpn_test");
        assert_eq!(item.hud_section.as_deref(), Some("wpn_test_hud"));
        assert_eq!(item.visual.as_deref(), Some("wpn_test_hud.ogf"));

        // Addon resolution falls back to a default HudAttach + laser record.
        let addon = regs
            .resolve_addon(&AttachmentRegistries::empty(), "lsa_test")
            .unwrap();
        assert_eq!(addon.section, "lsa_test");
        assert_eq!(addon.scale(), 1.0);
        assert_eq!(addon.laser.unwrap().range, 42.0);
        assert!(regs.resolve_addon(&AttachmentRegistries::empty(), "nope").is_none());

        let hub = gwe_registry::RegistryHub::new();
        let handle = regs.into_hub(&hub).unwrap();
        assert_eq!(handle.read().counts().rigs, 1);
    }

    #[test]
    fn validate_reports_dangling_records() {
        let mut regs = HudRegistries::empty();
        let mut ctx = Ctx::builtin(BUILTIN_PROVIDER);
        let mut binding = HudHandsBinding::new("outfit_bad");
        binding.right = Some("missing_hands".to_owned());
        regs.bindings_mut()
            .register("outfit_bad", binding, &mut ctx)
            .unwrap();
        let mut rig = HudRigProfile::new("wpn_bad");
        rig.hud_section = Some("missing_hud".to_owned());
        regs.rigs_mut().register("wpn_bad", rig, &mut ctx).unwrap();
        regs.lasers_mut()
            .register("lsa_bad", LaserConfig::new("lsa_bad").with_pixels(9.0, 2.0), &mut ctx)
            .unwrap();
        let diags = regs.validate();
        let joined = diags.join("\n");
        assert!(joined.contains("missing_hands"), "{joined}");
        assert!(joined.contains("missing_hud"), "{joined}");
        assert!(joined.contains("invalid laser metadata"), "{joined}");
    }
}