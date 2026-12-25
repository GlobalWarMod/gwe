//! Runtime HUD rig state (plan 48, wave 2C-2): which item and addons are in
//! the right and left hand slots. Pure data with `set` / `clear` / `snapshot`
//! methods — no reload, combat, animation or network logic (H2 hook only).

use crate::attachment::defs::HudAttach;
use crate::attachment::types::{AssetPath, SectionId};

use super::laser::LaserConfig;
use super::types::HudSlot;

/// Addon drawn on the active item of a slot; reuses the attachment
/// [`HudAttach`] record (visual, bone, scale, hidden/shown bones).
#[derive(Clone, Debug, PartialEq)]
pub struct HudActiveAddon {
    /// Addon config section.
    pub section: SectionId,
    /// HUD representation of the addon ([`HudAttach`] from `attachment`).
    pub hud: HudAttach,
    /// Laser metadata, when the addon is an LЦУ.
    pub laser: Option<LaserConfig>,
}

impl HudActiveAddon {
    /// Addon with a default [`HudAttach`] (scale `1.0`, no visual).
    pub fn new(section: &str) -> Self {
        Self {
            section: section.to_ascii_lowercase(),
            hud: HudAttach::new(section),
            laser: None,
        }
    }

    /// Addon from an existing [`HudAttach`] record.
    pub fn from_attach(attach: HudAttach) -> Self {
        Self {
            section: attach.section.clone(),
            hud: attach,
            laser: None,
        }
    }

    /// Attach laser metadata.
    pub fn with_laser(mut self, laser: LaserConfig) -> Self {
        self.laser = Some(laser);
        self
    }

    /// Replace the HUD attach record.
    pub fn with_hud(mut self, hud: HudAttach) -> Self {
        self.hud = hud;
        self
    }

    /// HUD visual of the addon, when known.
    pub fn visual(&self) -> Option<&AssetPath> {
        self.hud.visual.as_ref()
    }

    /// HUD scale of the addon (`<addon>_scale`, default `1.0`).
    pub fn scale(&self) -> f32 {
        self.hud.scale
    }

    /// True when the addon carries laser metadata.
    pub fn is_laser(&self) -> bool {
        self.laser.is_some()
    }
}

/// Item (weapon, device, ...) held in one hand slot with its addons.
#[derive(Clone, Debug, PartialEq)]
pub struct HudActiveItem {
    /// Item config section.
    pub section: SectionId,
    /// Resolved HUD section (`hud` key of the item).
    pub hud_section: Option<SectionId>,
    /// HUD model of the item (`item_visual` / `visual`).
    pub visual: Option<AssetPath>,
    /// Addons drawn on the item (order preserved).
    pub addons: Vec<HudActiveAddon>,
}

impl HudActiveItem {
    /// Item with only its section set.
    pub fn new(section: &str) -> Self {
        Self {
            section: section.to_ascii_lowercase(),
            hud_section: None,
            visual: None,
            addons: Vec::new(),
        }
    }

    /// Set the HUD section.
    pub fn with_hud_section(mut self, hud_section: &str) -> Self {
        self.hud_section = Some(hud_section.to_ascii_lowercase());
        self
    }

    /// Set the HUD model.
    pub fn with_visual(mut self, visual: &str) -> Self {
        self.visual = Some(visual.to_owned());
        self
    }

    /// Set the addon list.
    pub fn with_addons(mut self, addons: Vec<HudActiveAddon>) -> Self {
        self.addons = addons;
        self
    }

    /// Add or replace an addon with the same section.
    pub fn push_addon(&mut self, addon: HudActiveAddon) {
        match self
            .addons
            .iter_mut()
            .find(|a| a.section.eq_ignore_ascii_case(&addon.section))
        {
            Some(slot) => *slot = addon,
            None => self.addons.push(addon),
        }
    }

    /// Addon by section (ASCII case-insensitive).
    pub fn addon(&self, section: &str) -> Option<&HudActiveAddon> {
        self.addons
            .iter()
            .find(|a| a.section.eq_ignore_ascii_case(section))
    }

    /// Remove an addon by section.
    pub fn remove_addon(&mut self, section: &str) -> Option<HudActiveAddon> {
        let position = self
            .addons
            .iter()
            .position(|a| a.section.eq_ignore_ascii_case(section))?;
        Some(self.addons.remove(position))
    }

    /// Number of addons.
    pub fn addon_count(&self) -> usize {
        self.addons.len()
    }

    /// First addon carrying laser metadata.
    pub fn laser(&self) -> Option<&LaserConfig> {
        self.addons.iter().find_map(|a| a.laser.as_ref())
    }

    /// True when any addon is an LЦУ.
    pub fn has_laser(&self) -> bool {
        self.addons.iter().any(|a| a.laser.is_some())
    }
}

/// State of one hand slot.
#[derive(Clone, Debug, PartialEq)]
pub struct HudSlotState {
    slot: HudSlot,
    item: Option<HudActiveItem>,
}

impl HudSlotState {
    /// Empty state of `slot`.
    pub fn new(slot: HudSlot) -> Self {
        Self { slot, item: None }
    }

    /// Slot this state belongs to.
    pub fn slot(&self) -> HudSlot {
        self.slot
    }

    /// Put an item into the slot; returns the previous one.
    pub fn set(&mut self, item: HudActiveItem) -> Option<HudActiveItem> {
        self.item.replace(item)
    }

    /// Empty the slot; returns the removed item.
    pub fn clear(&mut self) -> Option<HudActiveItem> {
        self.item.take()
    }

    /// Current item, if any.
    pub fn snapshot(&self) -> Option<&HudActiveItem> {
        self.item.as_ref()
    }

    /// True when the slot is empty.
    pub fn is_empty(&self) -> bool {
        self.item.is_none()
    }

    /// Section of the active item, if any.
    pub fn item_section(&self) -> Option<&str> {
        self.item.as_ref().map(|i| i.section.as_str())
    }

    /// Addon of the active item by section.
    pub fn addon(&self, section: &str) -> Option<&HudActiveAddon> {
        self.item.as_ref().and_then(|i| i.addon(section))
    }
}

impl Default for HudSlotState {
    fn default() -> Self {
        Self::new(HudSlot::Right)
    }
}

/// Snapshot of both hand slots (clone, deterministic).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct HudRigSnapshot {
    /// Item in the right slot.
    pub right: Option<HudActiveItem>,
    /// Item in the left slot.
    pub left: Option<HudActiveItem>,
}

impl HudRigSnapshot {
    /// Item of a slot.
    pub fn slot(&self, slot: HudSlot) -> Option<&HudActiveItem> {
        match slot {
            HudSlot::Right => self.right.as_ref(),
            HudSlot::Left => self.left.as_ref(),
        }
    }

    /// True when both slots are empty.
    pub fn is_empty(&self) -> bool {
        self.right.is_none() && self.left.is_none()
    }

    /// Number of occupied slots (`0..=2`).
    pub fn active_slots(&self) -> usize {
        usize::from(self.right.is_some()) + usize::from(self.left.is_some())
    }
}

/// Runtime state of both hand slots: right (`g_player_hud[0]`) and left
/// (`g_player_hud[1]`). Supports two independent items (H2: two pistols /
/// pistol + shotgun) without any reload or combat logic.
#[derive(Clone, Debug, PartialEq)]
pub struct HudRigState {
    right: HudSlotState,
    left: HudSlotState,
}

impl Default for HudRigState {
    fn default() -> Self {
        Self::new()
    }
}

impl HudRigState {
    /// Both slots empty.
    pub fn new() -> Self {
        Self {
            right: HudSlotState::new(HudSlot::Right),
            left: HudSlotState::new(HudSlot::Left),
        }
    }

    /// State of a slot.
    pub fn slot(&self, slot: HudSlot) -> &HudSlotState {
        match slot {
            HudSlot::Right => &self.right,
            HudSlot::Left => &self.left,
        }
    }

    /// Mutable state of a slot.
    pub fn slot_mut(&mut self, slot: HudSlot) -> &mut HudSlotState {
        match slot {
            HudSlot::Right => &mut self.right,
            HudSlot::Left => &mut self.left,
        }
    }

    /// Right slot state.
    pub fn right(&self) -> &HudSlotState {
        &self.right
    }

    /// Left slot state.
    pub fn left(&self) -> &HudSlotState {
        &self.left
    }

    /// Put an item into `slot`; returns the previous item.
    pub fn set(&mut self, slot: HudSlot, item: HudActiveItem) -> Option<HudActiveItem> {
        self.slot_mut(slot).set(item)
    }

    /// Empty `slot`; returns the removed item.
    pub fn clear(&mut self, slot: HudSlot) -> Option<HudActiveItem> {
        self.slot_mut(slot).clear()
    }

    /// Empty both slots.
    pub fn clear_all(&mut self) {
        self.right.clear();
        self.left.clear();
    }

    /// True when both slots are empty.
    pub fn is_empty(&self) -> bool {
        self.right.is_empty() && self.left.is_empty()
    }

    /// Number of occupied slots (`0..=2`).
    pub fn active_slots(&self) -> usize {
        usize::from(!self.right.is_empty()) + usize::from(!self.left.is_empty())
    }

    /// Clone snapshot of both slots.
    pub fn snapshot(&self) -> HudRigSnapshot {
        HudRigSnapshot {
            right: self.right.snapshot().cloned(),
            left: self.left.snapshot().cloned(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn item(section: &str) -> HudActiveItem {
        HudActiveItem::new(section)
            .with_hud_section(&format!("{section}_hud"))
            .with_visual(&format!("dynamics\\weapons\\{section}_hud.ogf"))
    }

    #[test]
    fn two_slots_hold_independent_items() {
        let mut rig = HudRigState::new();
        assert!(rig.is_empty());
        assert_eq!(rig.active_slots(), 0);
        assert!(rig.set(HudSlot::Right, item("wpn_pm")).is_none());
        assert!(rig.set(HudSlot::Left, item("wpn_obrez")).is_none());
        assert_eq!(rig.active_slots(), 2);
        assert_eq!(rig.right().item_section(), Some("wpn_pm"));
        assert_eq!(rig.left().item_section(), Some("wpn_obrez"));
        let snap = rig.snapshot();
        assert_eq!(snap.active_slots(), 2);
        assert_eq!(snap.slot(HudSlot::Right).unwrap().section, "wpn_pm");
        assert_eq!(snap.slot(HudSlot::Left).unwrap().section, "wpn_obrez");

        let previous = rig.set(HudSlot::Right, item("wpn_ak74u"));
        assert_eq!(previous.unwrap().section, "wpn_pm");
        let removed = rig.clear(HudSlot::Left);
        assert_eq!(removed.unwrap().section, "wpn_obrez");
        assert!(rig.left().is_empty());
        assert_eq!(rig.active_slots(), 1);
        rig.clear_all();
        assert!(rig.is_empty());
        assert!(rig.snapshot().is_empty());
    }

    #[test]
    fn addons_reuse_hud_attach_and_carry_laser() {
        let mut attach = HudAttach::new("lsa_x");
        attach.scale = 1.25;
        attach.visual = Some("dynamics\\addons\\lsa_x_hud.ogf".to_owned());
        let addon = HudActiveAddon::from_attach(attach)
            .with_laser(LaserConfig::dot("lsa_x").with_range(50.0));
        assert_eq!(addon.section, "lsa_x");
        assert_eq!(addon.scale(), 1.25);
        assert_eq!(addon.visual().map(String::as_str), Some("dynamics\\addons\\lsa_x_hud.ogf"));
        assert!(addon.is_laser());
        assert_eq!(addon.laser.as_ref().unwrap().range, 50.0);

        let mut weapon = item("wpn_ak74");
        assert!(!weapon.has_laser());
        weapon.push_addon(addon.clone());
        weapon.push_addon(HudActiveAddon::new("scope_x"));
        assert_eq!(weapon.addon_count(), 2);
        assert!(weapon.has_laser());
        assert_eq!(weapon.laser().unwrap().section, "lsa_x");
        assert!(weapon.addon("scope_x").is_some());
        // Same section replaces, not duplicates.
        weapon.push_addon(HudActiveAddon::new("scope_x").with_laser(LaserConfig::dot("scope_x")));
        assert_eq!(weapon.addon_count(), 2);
        assert!(weapon.addon("scope_x").unwrap().is_laser());
        let removed = weapon.remove_addon("lsa_x");
        assert_eq!(removed.unwrap().section, "lsa_x");
        assert_eq!(weapon.addon_count(), 1);
        assert!(weapon.has_laser(), "scope_x still carries a laser");
        weapon.remove_addon("scope_x");
        assert!(!weapon.has_laser());
    }
}
