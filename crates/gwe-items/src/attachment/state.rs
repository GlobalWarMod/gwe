//! Weapon-level attachment state helper (plan 47 §2B, "интеграция с
//! существующими items").
//!
//! [`WeaponAttachmentState`] binds a weapon section to its [`AttachmentTree`]
//! and forwards the tree operations; [`AttachmentStateStore`] keeps one state
//! per weapon instance keyed by an opaque item id (deterministic `BTreeMap`
//! order). Nothing here touches `ItemDef`, `ItemRegistry` or `WeaponStats` —
//! the helper is purely additive.

use std::collections::BTreeMap;

use crate::attachment::ops;
use crate::attachment::registry::AttachmentRegistries;
use crate::attachment::rules::*;
use crate::attachment::stats::{self, AttachmentCost, AttachmentStats};
use crate::attachment::tree::{AttachNode, AttachmentTree, SocketPath};
use crate::attachment::types::*;

/// Attachment state of one weapon instance: the weapon section and its tree.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct WeaponAttachmentState {
    /// Weapon section (lower-case).
    pub weapon: SectionId,
    /// Installed addons.
    pub tree: AttachmentTree,
}

impl WeaponAttachmentState {
    /// Empty state (no addons, defaults not spawned yet).
    pub fn new(weapon: &str) -> Self {
        Self {
            weapon: weapon.to_ascii_lowercase(),
            tree: AttachmentTree::new(),
        }
    }

    /// State with the config default addons already installed
    /// ([`ops::spawn_defaults`]).
    pub fn with_defaults(regs: &AttachmentRegistries, weapon: &str) -> Self {
        let mut state = Self::new(weapon);
        state.spawn_defaults(regs);
        state
    }

    /// Installed nodes.
    pub fn nodes(&self) -> &[AttachNode] {
        &self.tree.nodes
    }

    /// First installed node with `section`.
    pub fn find(&self, section: &str) -> Option<&AttachNode> {
        self.tree.find(section)
    }

    /// All sockets reachable on the weapon for `addon_section`.
    pub fn sockets(&self, regs: &AttachmentRegistries, addon_section: &str) -> Vec<SocketCandidate> {
        ops::resolve_sockets(regs, &self.weapon, &self.tree, addon_section)
    }

    /// Dry-run of an attach into an explicit socket.
    pub fn can_attach(
        &self,
        regs: &AttachmentRegistries,
        addon_section: &str,
        path: &SocketPath,
    ) -> Result<AttachPlan, AttachReject> {
        crate::attachment::rules::can_attach(regs, &self.weapon, &self.tree, addon_section, path)
    }

    /// Attach into an explicit socket.
    pub fn attach(
        &mut self,
        regs: &AttachmentRegistries,
        addon_section: &str,
        path: &SocketPath,
        ort: Ort,
    ) -> Result<AttachOutcome, AttachReject> {
        ops::attach_to(regs, &self.weapon, &mut self.tree, addon_section, path, ort)
    }

    /// Attach into the socket chosen by the auto-slot policies.
    pub fn attach_auto(
        &mut self,
        regs: &AttachmentRegistries,
        addon_section: &str,
        ort: Ort,
    ) -> Result<AttachOutcome, AttachReject> {
        ops::attach_auto(regs, &self.weapon, &mut self.tree, addon_section, ort)
    }

    /// Detach a node with its children (children first).
    pub fn detach(
        &mut self,
        regs: &AttachmentRegistries,
        id: AttachId,
    ) -> Result<DetachOutcome, AttachReject> {
        ops::detach(regs, &self.weapon, &mut self.tree, id)
    }

    /// Replace the addon at `id` in the same socket.
    pub fn replace(
        &mut self,
        regs: &AttachmentRegistries,
        id: AttachId,
        addon_section: &str,
        ort: Ort,
    ) -> Result<AttachOutcome, AttachReject> {
        ops::replace(regs, &self.weapon, &mut self.tree, id, addon_section, ort)
    }

    /// Install the default addons (once per tree).
    pub fn spawn_defaults(&mut self, regs: &AttachmentRegistries) -> DefaultSpawnReport {
        ops::spawn_defaults(regs, &self.weapon, &mut self.tree)
    }

    /// Sum of `inv_weight` of the installed addons.
    pub fn weight(&self, regs: &AttachmentRegistries) -> f32 {
        stats::attachment_weight(regs, &self.tree)
    }

    /// Price contribution of the installed addons.
    pub fn cost(&self, regs: &AttachmentRegistries) -> AttachmentCost {
        stats::attachment_cost(regs, &self.weapon, &self.tree)
    }

    /// True when the weapon counts as scoped.
    pub fn is_scoped(&self, regs: &AttachmentRegistries) -> bool {
        stats::is_scoped(regs, &self.weapon, &self.tree)
    }

    /// Full attachment summary (weight, price, mods, scoped, hidden bones).
    pub fn stats(&self, regs: &AttachmentRegistries) -> AttachmentStats {
        stats::attachment_stats(regs, &self.weapon, &self.tree)
    }
}

/// Attachment states keyed by an opaque weapon instance id (item id, slot
/// key, entity id — the caller decides). `BTreeMap` keeps iteration
/// deterministic.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct AttachmentStateStore {
    entries: BTreeMap<String, WeaponAttachmentState>,
}

impl AttachmentStateStore {
    /// Empty store.
    pub fn new() -> Self {
        Self::default()
    }

    /// Store with default addons of `weapon` pre-installed for `item_id`.
    pub fn with_defaults(regs: &AttachmentRegistries, item_id: &str, weapon: &str) -> Self {
        let mut store = Self::new();
        store.insert(item_id, WeaponAttachmentState::with_defaults(regs, weapon));
        store
    }

    /// Insert (or replace) the state of `item_id`.
    pub fn insert(&mut self, item_id: &str, state: WeaponAttachmentState) {
        self.entries.insert(item_id.to_owned(), state);
    }

    /// Create the state of `item_id` for `weapon` when missing and return it.
    pub fn ensure(&mut self, item_id: &str, weapon: &str) -> &mut WeaponAttachmentState {
        self.entries
            .entry(item_id.to_owned())
            .or_insert_with(|| WeaponAttachmentState::new(weapon))
    }

    /// State of `item_id`.
    pub fn get(&self, item_id: &str) -> Option<&WeaponAttachmentState> {
        self.entries.get(item_id)
    }

    /// Mutable state of `item_id`.
    pub fn get_mut(&mut self, item_id: &str) -> Option<&mut WeaponAttachmentState> {
        self.entries.get_mut(item_id)
    }

    /// Remove the state of `item_id`.
    pub fn remove(&mut self, item_id: &str) -> Option<WeaponAttachmentState> {
        self.entries.remove(item_id)
    }

    /// Number of tracked items.
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// True when no item is tracked.
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// States in item id order.
    pub fn iter(&self) -> impl Iterator<Item = (&String, &WeaponAttachmentState)> + '_ {
        self.entries.iter()
    }
}
