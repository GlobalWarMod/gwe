//! Aggregation over an [`AttachmentTree`] (brief §3.4.3, A2–A3 data part):
//! weight, price (main scope / silencer / `wpn_addon_scope` fallback),
//! "weapon is scoped", hidden weapon bones and stat modifier lists. Additive
//! to the existing `gwe-items` item/weapon helpers — `WeaponStats` and
//! `ItemRegistry` are untouched.

use crate::attachment::registry::AttachmentRegistries;
use crate::attachment::tree::{AttachNode, AttachmentTree};
use crate::attachment::types::*;

/// Price contribution of the installed addons.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct AttachmentCost {
    /// Price of the main scope addon (when the weapon has a non-empty
    /// `scopes` section).
    pub main_scope: i64,
    /// Price of the silencer addon.
    pub silencer: i64,
    /// Price of the `scopes` section (`wpn_addon_scope`) when the weapon
    /// counts as scoped but has no main scope addon.
    pub fallback_scope: i64,
    /// `main_scope + silencer + fallback_scope`.
    pub total: i64,
}

/// Full attachment summary of a weapon instance (data for `WeaponState`).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct AttachmentStats {
    /// Sum of `inv_weight` of all installed addons.
    pub weight: f32,
    /// Price contribution.
    pub cost: AttachmentCost,
    /// Stat modifiers of all installed addons (id order).
    pub mods: Vec<StatModifier>,
    /// True when the weapon counts as scoped.
    pub scoped: bool,
    /// Main scope node.
    pub main_scope: Option<AttachId>,
    /// Silencer node.
    pub silencer: Option<AttachId>,
    /// Weapon model bones hidden by the attachment state.
    pub hidden_bones: Vec<BoneName>,
    /// Number of installed addons.
    pub node_count: usize,
}

/// Sum of `inv_weight` over all installed addons (each node once, so a
/// silencer is counted once).
pub fn attachment_weight(regs: &AttachmentRegistries, tree: &AttachmentTree) -> f32 {
    tree.nodes
        .iter()
        .filter_map(|node| regs.attachment(&node.section))
        .map(|def| def.weight.max(0.0))
        .sum()
}

fn socket_zero_roll(regs: &AttachmentRegistries, weapon: &str, tree: &AttachmentTree, node: &AttachNode) -> bool {
    match node.parent {
        None => regs
            .weapon(weapon)
            .and_then(|ws| ws.socket(&node.socket))
            .is_some_and(|socket| socket.hud.rot[2].abs() < 1e-4),
        Some(parent) => tree
            .node(parent)
            .and_then(|p| regs.attachment(&p.section))
            .and_then(|def| def.resolve_nested_socket(&node.socket))
            .is_some_and(|socket| socket.hud.rot[2].abs() < 1e-4),
    }
}

/// True when the weapon counts as scoped by the engine rule:
/// * any installed addon has the `scope_texture` key, or
/// * a root socket with zero roll holds an addon whose kind is neither
///   `silencer` nor `attachment`, or
/// * such a socket holds an `attachment` with a child that is neither
///   `attachment` nor `silencer`.
pub fn is_scoped(regs: &AttachmentRegistries, weapon: &str, tree: &AttachmentTree) -> bool {
    for node in &tree.nodes {
        let Some(def) = regs.attachment(&node.section) else {
            continue;
        };
        if def
            .scope
            .as_ref()
            .is_some_and(|scope| scope.has_scope_texture)
        {
            return true;
        }
        if node.parent.is_none()
            && socket_zero_roll(regs, weapon, tree, node)
            && def.kind.is_scope_like()
        {
            return true;
        }
        if node.parent.is_none() && socket_zero_roll(regs, weapon, tree, node) {
            for child in tree.child_nodes(node.id) {
                if let Some(child_def) = regs.attachment(&child.section) {
                    if child_def.kind.is_scope_like() {
                        return true;
                    }
                }
            }
        }
    }
    false
}

/// Main scope node: first installed addon (id order) with a `scope_texture`,
/// else the first addon of a scope kind (`base_scope` / `colim_scope`), else
/// the first scope-like addon that sits in a root socket with zero roll.
pub fn main_scope_node(
    regs: &AttachmentRegistries,
    weapon: &str,
    tree: &AttachmentTree,
) -> Option<AttachId> {
    let mut nodes: Vec<&AttachNode> = tree.nodes.iter().collect();
    nodes.sort_by_key(|n| n.id);
    for node in &nodes {
        if let Some(def) = regs.attachment(&node.section) {
            if def
                .scope
                .as_ref()
                .is_some_and(|scope| scope.has_scope_texture)
            {
                return Some(node.id);
            }
        }
    }
    for node in &nodes {
        if let Some(def) = regs.attachment(&node.section) {
            if matches!(def.kind, AddonKind::BaseScope | AddonKind::ColimScope) {
                return Some(node.id);
            }
        }
    }
    for node in &nodes {
        if let Some(def) = regs.attachment(&node.section) {
            if def.kind.is_scope_like()
                && node.parent.is_none()
                && socket_zero_roll(regs, weapon, tree, node)
            {
                return Some(node.id);
            }
        }
    }
    None
}

/// Silencer node: first installed addon (id order) with kind `silencer`.
pub fn silencer_node(regs: &AttachmentRegistries, tree: &AttachmentTree) -> Option<AttachId> {
    let mut nodes: Vec<&AttachNode> = tree.nodes.iter().collect();
    nodes.sort_by_key(|n| n.id);
    nodes
        .into_iter()
        .find(|n| {
            regs.attachment(&n.section)
                .is_some_and(|def| def.kind == AddonKind::Silencer)
        })
        .map(|n| n.id)
}

/// Weapon model bones hidden by the attachment state: `wpn_scope` while the
/// weapon counts as scoped (the only bone the engine hides, as data).
pub fn hidden_weapon_bones(
    regs: &AttachmentRegistries,
    weapon: &str,
    tree: &AttachmentTree,
) -> Vec<BoneName> {
    if is_scoped(regs, weapon, tree) {
        vec![WEAPON_SCOPE_BONE.to_owned()]
    } else {
        Vec::new()
    }
}

/// Price contribution of the tree: only the main scope and the silencer are
/// added. The scope price is added only when the weapon section has a
/// non-empty `scopes`; when the weapon counts as scoped without a main scope
/// addon the `scopes` section price is used instead.
pub fn attachment_cost(
    regs: &AttachmentRegistries,
    weapon: &str,
    tree: &AttachmentTree,
) -> AttachmentCost {
    let scoped = is_scoped(regs, weapon, tree);
    let main = main_scope_node(regs, weapon, tree);
    let silencer = silencer_node(regs, tree);
    let ws = regs.weapon(weapon);
    let scopes_section = ws
        .and_then(|ws| ws.legacy_weapon.scopes.clone())
        .filter(|s| !s.is_empty() && !s.eq_ignore_ascii_case("none"));
    let scopes_set = scopes_section.is_some();
    let main_price = if scopes_set {
        main.and_then(|id| regs.attachment(&tree.node(id)?.section))
            .map(|def| def.cost.max(0))
            .unwrap_or(0)
    } else {
        0
    };
    let fallback = if scoped && main.is_none() && scopes_set {
        scopes_section
            .and_then(|section| regs.attachment(&section))
            .map(|def| def.cost.max(0))
            .unwrap_or(0)
    } else {
        0
    };
    let silencer_price = silencer
        .and_then(|id| regs.attachment(&tree.node(id)?.section))
        .map(|def| def.cost.max(0))
        .unwrap_or(0);
    AttachmentCost {
        main_scope: main_price,
        silencer: silencer_price,
        fallback_scope: fallback,
        total: main_price + silencer_price + fallback,
    }
}

/// Stat modifiers of all installed addons in id order.
pub fn stat_modifiers(regs: &AttachmentRegistries, tree: &AttachmentTree) -> Vec<StatModifier> {
    let mut nodes: Vec<&AttachNode> = tree.nodes.iter().collect();
    nodes.sort_by_key(|n| n.id);
    let mut out = Vec::new();
    for node in nodes {
        if let Some(def) = regs.attachment(&node.section) {
            out.extend(def.mods.iter().cloned());
        }
    }
    out
}

/// Complete attachment summary of a weapon instance.
pub fn attachment_stats(
    regs: &AttachmentRegistries,
    weapon: &str,
    tree: &AttachmentTree,
) -> AttachmentStats {
    AttachmentStats {
        weight: attachment_weight(regs, tree),
        cost: attachment_cost(regs, weapon, tree),
        mods: stat_modifiers(regs, tree),
        scoped: is_scoped(regs, weapon, tree),
        main_scope: main_scope_node(regs, weapon, tree),
        silencer: silencer_node(regs, tree),
        hidden_bones: hidden_weapon_bones(regs, weapon, tree),
        node_count: tree.len(),
    }
}
