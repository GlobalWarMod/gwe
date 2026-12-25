//! Conflict zones of addons and sockets (brief §3.4.3, wiki `conflict_zones.md`).
//!
//! A descriptor has three fields (`occupy_groups`, `conflict_groups`,
//! `conflict_mode`) resolved field-by-field down this chain of override
//! sources: the container addon section (nested addons), the weapon section,
//! the weapon `parent_section`, then the addon section itself
//! (`attachment_*`). Inside one section `<socket>_*` beats `<addon>_*`.
//! Two addons conflict when `a.conflict ∩ b.occupy` or `a.occupy ∩ b.conflict`
//! is non-empty; `ConflictMode::Deny` on either side denies the attach.

use crate::attachment::defs::*;
use crate::attachment::registry::AttachmentRegistries;
use crate::attachment::tree::{AttachNode, AttachmentTree, SocketPath};
use crate::attachment::types::*;

/// Resolved conflict descriptor of one addon placement.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ConflictDesc {
    /// Groups the addon occupies.
    pub occupy: Vec<GroupId>,
    /// Groups the addon must not coexist with.
    pub conflict: Vec<GroupId>,
    /// Conflict mode.
    pub mode: ConflictMode,
}

impl ConflictDesc {
    /// True when neither `occupy` nor `conflict` groups are set.
    pub fn is_empty(&self) -> bool {
        self.occupy.is_empty() && self.conflict.is_empty()
    }
}

/// One override source: slot-level (`<slot>_*`) and addon-level
/// (`<addon>_*`) overrides of one section.
struct FieldSource<'a> {
    slot: Option<&'a SlotConflict>,
    addon: Option<&'a AddonConflictOverride>,
}

fn pick_occupy(sources: &[FieldSource<'_>]) -> Option<Vec<GroupId>> {
    for source in sources {
        if let Some(v) = source.slot.and_then(|c| c.occupy_groups.as_ref()) {
            return Some(v.clone());
        }
        if let Some(v) = source.addon.and_then(|o| o.occupy_groups.as_ref()) {
            return Some(v.clone());
        }
    }
    None
}

fn pick_conflict(sources: &[FieldSource<'_>]) -> Option<Vec<GroupId>> {
    for source in sources {
        if let Some(v) = source.slot.and_then(|c| c.conflict_groups.as_ref()) {
            return Some(v.clone());
        }
        if let Some(v) = source.addon.and_then(|o| o.conflict_groups.as_ref()) {
            return Some(v.clone());
        }
    }
    None
}

fn pick_mode(sources: &[FieldSource<'_>]) -> Option<ConflictMode> {
    for source in sources {
        if let Some(v) = source.slot.and_then(|c| c.conflict_mode) {
            return Some(v);
        }
        if let Some(v) = source.addon.and_then(|o| o.conflict_mode) {
            return Some(v);
        }
    }
    None
}

/// Resolve the conflict descriptor of `addon` placed at `path` on `weapon`.
pub fn descriptor_for(
    regs: &AttachmentRegistries,
    weapon: &str,
    tree: &AttachmentTree,
    addon: &AttachmentDef,
    path: &SocketPath,
) -> ConflictDesc {
    let mut sources: Vec<FieldSource<'_>> = Vec::new();
    if let Some(parent_id) = path.parent {
        if let Some(parent_node) = tree.node(parent_id) {
            if let Some(parent_def) = regs.attachment(&parent_node.section) {
                sources.push(FieldSource {
                    slot: parent_def.nested_socket(&path.socket).map(|s| &s.conflict),
                    addon: parent_def.addon_override(&addon.section),
                });
            }
        }
    }
    if let Some(ws) = regs.weapon(weapon) {
        let slot = if path.parent.is_none() {
            ws.socket(&path.socket).map(|s| &s.conflict)
        } else {
            ws.slot_override(&path.socket)
        };
        sources.push(FieldSource {
            slot,
            addon: ws.addon_override(&addon.section),
        });
        if let Some(parent) = &ws.parent_section {
            if !parent.eq_ignore_ascii_case(weapon) {
                if let Some(pws) = regs.weapon(parent) {
                    sources.push(FieldSource {
                        slot: pws.slot_override(&path.socket),
                        addon: pws.addon_override(&addon.section),
                    });
                }
            }
        }
    }
    ConflictDesc {
        occupy: pick_occupy(&sources).unwrap_or_else(|| addon.occupy_groups.clone()),
        conflict: pick_conflict(&sources).unwrap_or_else(|| addon.conflict_groups.clone()),
        mode: pick_mode(&sources).unwrap_or(addon.conflict_mode),
    }
}

/// Conflict descriptor of an installed node (its section and socket path).
pub fn node_descriptor(
    regs: &AttachmentRegistries,
    weapon: &str,
    tree: &AttachmentTree,
    node_id: AttachId,
) -> ConflictDesc {
    let Some(node) = tree.node(node_id) else {
        return ConflictDesc::default();
    };
    let Some(def) = regs.attachment(&node.section) else {
        return ConflictDesc::default();
    };
    let path = SocketPath {
        parent: node.parent,
        socket: node.socket.clone(),
    };
    descriptor_for(regs, weapon, tree, def, &path)
}

/// Groups that make `a` and `b` conflict (sorted, deduplicated).
pub fn conflict_groups_between(a: &ConflictDesc, b: &ConflictDesc) -> Vec<GroupId> {
    let mut out: Vec<GroupId> = Vec::new();
    for group in &a.conflict {
        if b.occupy.iter().any(|g| g == group) && !out.contains(group) {
            out.push(group.clone());
        }
    }
    for group in &a.occupy {
        if b.conflict.iter().any(|g| g == group) && !out.contains(group) {
            out.push(group.clone());
        }
    }
    out.sort();
    out.dedup();
    out
}

/// Result of a conflict scan against the installed nodes.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ConflictScan {
    /// Conflicting node ids (id order).
    pub conflicts: Vec<AttachId>,
    /// Groups that caused the conflicts (sorted).
    pub groups: Vec<GroupId>,
    /// True when the new addon or a conflicting node has mode `deny`.
    pub deny: bool,
}

/// Scan the installed nodes of `tree` (id order) for conflicts with `new`,
/// skipping `exclude` (ancestors of the target socket and the replaced
/// subtree). Nodes with empty descriptors are skipped.
pub fn scan_conflicts(
    regs: &AttachmentRegistries,
    weapon: &str,
    tree: &AttachmentTree,
    new: &ConflictDesc,
    exclude: &[AttachId],
) -> ConflictScan {
    let mut scan = ConflictScan::default();
    if new.is_empty() {
        return scan;
    }
    let mut nodes: Vec<&AttachNode> = tree.nodes.iter().collect();
    nodes.sort_by_key(|n| n.id);
    for node in nodes {
        if exclude.contains(&node.id) {
            continue;
        }
        let desc = node_descriptor(regs, weapon, tree, node.id);
        if desc.is_empty() {
            continue;
        }
        let groups = conflict_groups_between(new, &desc);
        if groups.is_empty() {
            continue;
        }
        scan.conflicts.push(node.id);
        if new.mode == ConflictMode::Deny || desc.mode == ConflictMode::Deny {
            scan.deny = true;
        }
        for group in groups {
            if !scan.groups.contains(&group) {
                scan.groups.push(group);
            }
        }
    }
    scan.groups.sort();
    scan
}

/// Remove from `conflicts` every node that has an ancestor already in the
/// list (detaching the ancestor removes it too). Order of the rest is kept.
pub fn filter_evictions(tree: &AttachmentTree, conflicts: &[AttachId]) -> Vec<AttachId> {
    conflicts
        .iter()
        .copied()
        .filter(|id| {
            !conflicts
                .iter()
                .any(|other| other != id && tree.is_descendant(*id, *other))
        })
        .collect()
}
