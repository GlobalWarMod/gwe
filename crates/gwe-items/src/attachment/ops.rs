//! Tree operations (plan 47 §2B, A1–A2): `resolve_sockets`, auto-slot
//! selection, `attach` / `detach` / `replace` and default addon spawning.

use crate::attachment::defs::*;
use crate::attachment::registry::AttachmentRegistries;
use crate::attachment::rules::*;
use crate::attachment::tree::{nested_socket_defs, AttachmentTree, AttachedItem, SocketPath};
use crate::attachment::types::*;

/// All sockets reachable on `weapon` with the current tree, in deterministic
/// order: weapon root sockets in config order, then nested sockets of the
/// installed containers in tree order (node, then its children). Each
/// candidate carries the `can_attach` verdict and the rejection reason.
pub fn resolve_sockets(
    regs: &AttachmentRegistries,
    weapon: &str,
    tree: &AttachmentTree,
    addon_section: &str,
) -> Vec<SocketCandidate> {
    resolve_sockets_with(regs, weapon, tree, addon_section, AttachOptions::player())
}

/// [`resolve_sockets`] with explicit [`AttachOptions`].
pub fn resolve_sockets_with(
    regs: &AttachmentRegistries,
    weapon: &str,
    tree: &AttachmentTree,
    addon_section: &str,
    options: AttachOptions,
) -> Vec<SocketCandidate> {
    let mut out = Vec::new();
    let Some(ws) = regs.weapon(weapon) else {
        return out;
    };
    for socket in &ws.sockets {
        let path = SocketPath::root(&socket.id);
        out.push(candidate_for(regs, weapon, tree, addon_section, &path, 0, options));
    }
    for root in tree.roots() {
        collect_nested(regs, weapon, tree, root, 0, addon_section, options, &mut out);
    }
    out
}

#[allow(clippy::too_many_arguments)]
fn collect_nested(
    regs: &AttachmentRegistries,
    weapon: &str,
    tree: &AttachmentTree,
    node_id: AttachId,
    depth: u32,
    addon_section: &str,
    options: AttachOptions,
    out: &mut Vec<SocketCandidate>,
) {
    let Some(node) = tree.node(node_id) else {
        return;
    };
    if let Some(def) = regs.attachment(&node.section) {
        for socket in nested_socket_defs(def) {
            let path = SocketPath::nested(node_id, &socket.id);
            out.push(candidate_for(regs, weapon, tree, addon_section, &path, depth + 1, options));
        }
    }
    for child in node.children.clone() {
        collect_nested(regs, weapon, tree, child, depth + 1, addon_section, options, out);
    }
}

/// Pick the candidate path for one policy step (deterministic).
fn pick_step(step: &PolicyStep, candidates: &[SocketCandidate], tree: &AttachmentTree) -> Option<SocketPath> {
    let free = |c: &&SocketCandidate| c.occupied.is_none() && c.can_attach;
    let occupied = |c: &&SocketCandidate| c.occupied.is_some() && c.can_attach;
    let prefix_ok = |c: &SocketCandidate, prefix: &str| {
        c.path
            .parent
            .and_then(|p| tree.node(p))
            .is_some_and(|n| n.section.starts_with(prefix))
    };
    match step {
        PolicyStep::RootSocket(id) => candidates
            .iter()
            .filter(free)
            .find(|c| c.path.is_root() && c.path.socket.eq_ignore_ascii_case(id))
            .map(|c| c.path.clone()),
        PolicyStep::NestedSocketInPrefix { socket, section_prefix } => candidates
            .iter()
            .filter(free)
            .find(|c| {
                !c.path.is_root()
                    && c.path.socket.eq_ignore_ascii_case(socket)
                    && prefix_ok(c, section_prefix)
            })
            .map(|c| c.path.clone()),
        PolicyStep::NestedSocket(socket) => candidates
            .iter()
            .filter(free)
            .find(|c| !c.path.is_root() && c.path.socket.eq_ignore_ascii_case(socket))
            .map(|c| c.path.clone()),
        PolicyStep::OccupiedRootSocket(id) => candidates
            .iter()
            .filter(occupied)
            .find(|c| c.path.is_root() && c.path.socket.eq_ignore_ascii_case(id))
            .map(|c| c.path.clone()),
        PolicyStep::OccupiedNestedInPrefix { socket, section_prefix } => candidates
            .iter()
            .filter(occupied)
            .find(|c| {
                !c.path.is_root()
                    && c.path.socket.eq_ignore_ascii_case(socket)
                    && prefix_ok(c, section_prefix)
            })
            .map(|c| c.path.clone()),
        PolicyStep::LastFreeRoot => candidates
            .iter()
            .filter(free)
            .filter(|c| c.path.is_root())
            .max_by(|a, b| a.path.socket.cmp(&b.path.socket))
            .map(|c| c.path.clone()),
        PolicyStep::LastFreeNested => candidates
            .iter()
            .filter(free)
            .filter(|c| !c.path.is_root())
            .max_by(|a, b| {
                a.path
                    .socket
                    .cmp(&b.path.socket)
                    .then(a.path.parent.cmp(&b.path.parent))
            })
            .map(|c| c.path.clone()),
    }
}

/// Choose a socket for `addon_section` by the `AutoSlotPolicyRegistry`
/// policies (the data form of the legacy `DeterminateParentSlotForAddon`) and
/// return the attach plan. The first matching policy is used; its steps are
/// tried in order and the first step that yields an attachable candidate
/// wins. [`AttachReject::NoFreeSocket`] when nothing matches.
pub fn auto_select_slot(
    regs: &AttachmentRegistries,
    weapon: &str,
    tree: &AttachmentTree,
    addon_section: &str,
    options: AttachOptions,
) -> Result<AttachPlan, AttachReject> {
    let Some(addon) = regs.attachment(addon_section) else {
        return Err(AttachReject::UnknownSection {
            section: addon_section.to_ascii_lowercase(),
        });
    };
    if regs.weapon(weapon).is_none() {
        return Err(AttachReject::UnknownSection {
            section: weapon.to_ascii_lowercase(),
        });
    }
    let candidates = resolve_sockets_with(regs, weapon, tree, addon_section, options);
    let Some(policy) = regs.policies().select(addon) else {
        return Err(AttachReject::NoFreeSocket {
            section: addon.section.clone(),
        });
    };
    for step in &policy.steps {
        if let Some(path) = pick_step(step, &candidates, tree) {
            return can_attach_with(regs, weapon, tree, addon_section, &path, options);
        }
    }
    Err(AttachReject::NoFreeSocket {
        section: addon.section.clone(),
    })
}

/// Execute a plan produced by `can_attach` / `auto_select_slot`: detach the
/// replaced node (with its children), detach the evicted conflicting
/// subtrees, then insert the new node.
///
/// The plan is validated again before touching the tree: it must belong to
/// this weapon and to the current tree generation
/// ([`AttachPlan::revision`]), the socket/addon restrictions are re-checked
/// and the socket occupancy must still match the plan (`plan.replace`). A
/// stale plan — e.g. the same `auto_select_slot` result applied twice — is
/// rejected with [`AttachReject::StalePlan`] / [`AttachReject::Occupied`] and
/// nothing changes.
pub fn attach(
    regs: &AttachmentRegistries,
    weapon: &str,
    tree: &mut AttachmentTree,
    plan: &AttachPlan,
) -> Result<AttachOutcome, AttachReject> {
    if regs.weapon(weapon).is_none() {
        return Err(AttachReject::UnknownSection {
            section: weapon.to_ascii_lowercase(),
        });
    }
    let weapon_key = weapon.trim().to_ascii_lowercase();
    if plan.weapon != weapon_key {
        return Err(AttachReject::WeaponMismatch {
            weapon: weapon_key,
            plan_weapon: plan.weapon.clone(),
        });
    }
    let Some(addon) = regs.attachment(&plan.section) else {
        return Err(AttachReject::UnknownSection {
            section: plan.section.clone(),
        });
    };
    let tree_revision = tree.revision();
    if plan.revision != tree_revision {
        return Err(AttachReject::StalePlan {
            plan_revision: plan.revision,
            tree_revision,
        });
    }
    check_ort(regs, &plan.section, plan.ort)?;
    let Some(socket) = resolve_socket_def(regs, weapon, tree, &plan.path) else {
        return Err(AttachReject::UnknownSocket {
            path: plan.path.clone(),
        });
    };
    // Re-check the restrictions against the current registries: addon and
    // weapon definitions can be overridden between planning and applying.
    if !regs.accepts(&socket.mount, &addon.mount) {
        return Err(AttachReject::MountMismatch {
            path: plan.path.clone(),
            socket_mount: socket.mount,
            addon_mount: addon.mount.clone(),
        });
    }
    if !socket.allows(&addon.section) {
        return Err(AttachReject::NotInWhitelist {
            path: plan.path.clone(),
            section: addon.section.clone(),
        });
    }
    if let Some(parent) = plan.path.parent {
        if tree.node(parent).is_none() {
            return Err(AttachReject::UnknownSocket {
                path: plan.path.clone(),
            });
        }
    }
    // Expected occupancy: the plan recorded the node it replaces (or none).
    match (occupant(tree, &plan.path).map(|n| n.id), plan.replace) {
        (Some(by), Some(expected)) if by == expected => {}
        (Some(by), _) => {
            return Err(AttachReject::Occupied {
                path: plan.path.clone(),
                by,
            })
        }
        (None, Some(expected)) => return Err(AttachReject::UnknownNode { id: expected }),
        (None, None) => {}
    }
    let mut detached: Vec<AttachedItem> = Vec::new();
    let replaced = plan.replace.filter(|id| tree.node(*id).is_some());
    if let Some(id) = replaced {
        detached.extend(tree.remove_subtree(id));
    }
    let mut evicted: Vec<AttachId> = Vec::new();
    for id in &plan.evict {
        if plan.replace == Some(*id) || tree.node(*id).is_none() {
            continue;
        }
        evicted.push(*id);
        detached.extend(tree.remove_subtree(*id));
    }
    let node = tree.push_node(&plan.section, plan.path.parent, &plan.path.socket, plan.ort, false);
    Ok(AttachOutcome {
        node,
        section: plan.section.clone(),
        path: plan.path.clone(),
        ort: plan.ort,
        replaced,
        evicted,
        detached,
        warnings: plan.warnings.clone(),
    })
}

/// Convenience: `can_attach` + `attach` for an explicit socket and orientation.
pub fn attach_to(
    regs: &AttachmentRegistries,
    weapon: &str,
    tree: &mut AttachmentTree,
    addon_section: &str,
    path: &SocketPath,
    ort: Ort,
) -> Result<AttachOutcome, AttachReject> {
    let mut plan = can_attach(regs, weapon, tree, addon_section, path)?;
    plan.ort = ort;
    attach(regs, weapon, tree, &plan)
}

/// Convenience: `auto_select_slot` + `attach`.
pub fn attach_auto(
    regs: &AttachmentRegistries,
    weapon: &str,
    tree: &mut AttachmentTree,
    addon_section: &str,
    ort: Ort,
) -> Result<AttachOutcome, AttachReject> {
    let mut plan = auto_select_slot(regs, weapon, tree, addon_section, AttachOptions::player())?;
    plan.ort = ort;
    attach(regs, weapon, tree, &plan)
}

/// Detach a node with its whole subtree. Children are detached first and
/// returned in post-order. A root node sitting in a required socket
/// (`dont_detachable_slots`) cannot be detached — use [`replace`] instead.
pub fn detach(
    regs: &AttachmentRegistries,
    weapon: &str,
    tree: &mut AttachmentTree,
    id: AttachId,
) -> Result<DetachOutcome, AttachReject> {
    let Some(node) = tree.node(id) else {
        return Err(AttachReject::UnknownNode { id });
    };
    if node.parent.is_none() && root_socket_required(regs, weapon, &node.socket) {
        return Err(AttachReject::RequiredSocket {
            path: SocketPath::root(&node.socket),
        });
    }
    let detached = tree.remove_subtree(id);
    Ok(DetachOutcome {
        weapon: weapon.to_ascii_lowercase(),
        detached,
    })
}

/// Replace the addon at node `id` with `addon_section` in the same socket
/// (replacement is allowed even in a required socket: the socket never ends
/// up empty). If the new addon would be rejected, the old one stays in place
/// and its children stay installed.
pub fn replace(
    regs: &AttachmentRegistries,
    weapon: &str,
    tree: &mut AttachmentTree,
    id: AttachId,
    addon_section: &str,
    ort: Ort,
) -> Result<AttachOutcome, AttachReject> {
    let Some(node) = tree.node(id) else {
        return Err(AttachReject::UnknownNode { id });
    };
    let path = SocketPath {
        parent: node.parent,
        socket: node.socket.clone(),
    };
    check_ort(regs, addon_section, ort)?;
    let mut plan = can_attach(regs, weapon, tree, addon_section, &path)?;
    if plan.replace != Some(id) {
        return Err(AttachReject::Occupied {
            path,
            by: plan.replace.unwrap_or(0),
        });
    }
    plan.ort = ort;
    attach(regs, weapon, tree, &plan)
}

/// Install the default addons of the weapon (`SpawnDefaultAddons` data), once
/// per tree (`defaults_spawned`). Defaults bypass `can_attach` like in the
/// engine: a mount mismatch is reported as a warning and installed anyway,
/// conflict zones are not checked; root defaults still require a free socket
/// and a whitelist pass. Nested defaults are resolved by their full key path
/// repeatedly until no new node appears.
pub fn spawn_defaults(
    regs: &AttachmentRegistries,
    weapon: &str,
    tree: &mut AttachmentTree,
) -> DefaultSpawnReport {
    let mut report = DefaultSpawnReport {
        weapon: weapon.to_ascii_lowercase(),
        ..Default::default()
    };
    let Some(ws) = regs.weapon(weapon) else {
        push_warning(
            &mut report.warnings,
            AttachWarning::DefaultSectionMissing {
                key: weapon.to_ascii_lowercase(),
                section: weapon.to_ascii_lowercase(),
            },
        );
        return report;
    };
    if tree.defaults_spawned {
        report.already_spawned = true;
        return report;
    }
    // Root defaults.
    for default in &ws.defaults {
        if !default.is_root() {
            continue;
        }
        let key = default.key();
        let socket_id = &default.path[0];
        let Some(socket) = ws.socket(socket_id) else {
            push_warning(
                &mut report.warnings,
                AttachWarning::DefaultSocketMissing {
                    key,
                    socket: socket_id.clone(),
                },
            );
            continue;
        };
        let Some(def) = regs.attachment(&default.section) else {
            push_warning(
                &mut report.warnings,
                AttachWarning::DefaultSectionMissing {
                    key,
                    section: default.section.clone(),
                },
            );
            continue;
        };
        let path = SocketPath::root(socket_id);
        if occupant(tree, &path).is_some() {
            push_warning(&mut report.warnings, AttachWarning::DefaultSlotOccupied { key, path });
            continue;
        }
        if !socket.allows(&default.section) {
            push_warning(
                &mut report.warnings,
                AttachWarning::DefaultNotInWhitelist {
                    key,
                    section: default.section.clone(),
                },
            );
            continue;
        }
        if !regs.accepts(&socket.mount, &def.mount) {
            push_warning(
                &mut report.warnings,
                AttachWarning::MountMismatch {
                    path: path.clone(),
                    socket_mount: socket.mount.clone(),
                    addon_mount: def.mount.clone(),
                },
            );
        }
        let id = tree.push_node(&default.section, None, socket_id, default.ort, true);
        report.spawned.push(id);
    }
    // Nested defaults: repeat until the tree stops growing.
    let nested: Vec<&DefaultAddon> = ws.defaults.iter().filter(|d| !d.is_root()).collect();
    let max_rounds = nested.len() + 2;
    for _ in 0..max_rounds {
        let mut changed = false;
        for default in &nested {
            let Some(parent) = nested_parent(tree, default) else {
                continue;
            };
            let key = default.key();
            let socket_id = default.path.last().cloned().unwrap_or_default();
            let path = SocketPath::nested(parent, &socket_id);
            if let Some(existing) = occupant(tree, &path) {
                if existing.section.eq_ignore_ascii_case(&default.section) {
                    // Already installed by this very default (later round).
                    continue;
                }
                push_warning(
                    &mut report.warnings,
                    AttachWarning::DefaultSlotOccupied {
                        key,
                        path: path.clone(),
                    },
                );
                continue;
            }
            let parent_section = tree
                .node(parent)
                .map(|n| n.section.clone())
                .unwrap_or_default();
            let Some(parent_def) = regs.attachment(&parent_section) else {
                continue;
            };
            let Some(socket) = parent_def.resolve_nested_socket(&socket_id) else {
                push_warning(
                    &mut report.warnings,
                    AttachWarning::DefaultSocketMissing {
                        key,
                        socket: socket_id.clone(),
                    },
                );
                continue;
            };
            let Some(def) = regs.attachment(&default.section) else {
                push_warning(
                    &mut report.warnings,
                    AttachWarning::DefaultSectionMissing {
                        key,
                        section: default.section.clone(),
                    },
                );
                continue;
            };
            if !regs.accepts(&socket.mount, &def.mount) {
                push_warning(
                    &mut report.warnings,
                    AttachWarning::MountMismatch {
                        path: path.clone(),
                        socket_mount: socket.mount.clone(),
                        addon_mount: def.mount.clone(),
                    },
                );
            }
            let id = tree.push_node(&default.section, Some(parent), &socket_id, default.ort, true);
            report.spawned.push(id);
            changed = true;
        }
        if !changed {
            break;
        }
    }
    // Unresolved nested paths (container not installed / not declared).
    for default in &nested {
        if nested_parent(tree, default).is_none() {
            let part = default
                .path
                .get(1)
                .cloned()
                .unwrap_or_else(|| default.root_socket().to_owned());
            push_warning(
                &mut report.warnings,
                AttachWarning::DefaultPathMissing {
                    key: default.key(),
                    part,
                },
            );
        }
    }
    tree.defaults_spawned = true;
    report
}

/// Node of the last container of a nested default path, when the whole chain
/// `root socket → addon → socket → addon ...` is installed.
fn nested_parent(tree: &AttachmentTree, default: &DefaultAddon) -> Option<AttachId> {
    let path = &default.path;
    if path.len() < 3 || path.len() % 2 == 0 {
        return None;
    }
    let root_socket = &path[0];
    let mut current = tree.nodes.iter().find(|n| {
        n.parent.is_none()
            && n.socket.eq_ignore_ascii_case(root_socket)
            && n.section.eq_ignore_ascii_case(&path[1])
    })?;
    let mut index = 2usize;
    while index + 1 < path.len() {
        let socket = &path[index];
        let section = &path[index + 1];
        let next = tree.nodes.iter().find(|n| {
            n.parent == Some(current.id)
                && n.socket.eq_ignore_ascii_case(socket)
                && n.section.eq_ignore_ascii_case(section)
        })?;
        current = next;
        index += 2;
    }
    Some(current.id)
}
