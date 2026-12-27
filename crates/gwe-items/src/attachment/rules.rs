//! Attach rules (plan 47 §2B): options, rejection codes, warnings, plan and
//! outcome records, socket definition lookup and `can_attach`.

use std::fmt;

use crate::attachment::conflict;
use crate::attachment::registry::AttachmentRegistries;
use crate::attachment::tree::{AttachNode, AttachedItem, AttachmentTree, SocketPath};
use crate::attachment::types::*;

/// Options of [`can_attach_with`] / [`auto_select_slot`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AttachOptions {
    /// Allow replacing the addon that occupies the target socket.
    pub allow_replace: bool,
    /// Allow evicting conflicting addons (`ConflictMode::Detach`).
    pub allow_evict: bool,
}

impl AttachOptions {
    /// Explicit options.
    pub const fn new(allow_replace: bool, allow_evict: bool) -> Self {
        Self {
            allow_replace,
            allow_evict,
        }
    }

    /// Player attach: replacement and conflict eviction allowed (default).
    pub const fn player() -> Self {
        Self::new(true, true)
    }

    /// Attach without evicting conflicting addons (replacement still
    /// allowed).
    pub const fn no_evict() -> Self {
        Self::new(true, false)
    }

    /// NPC "dry" check (`CanAttachWithoutEviction`): the socket must be free
    /// and no conflict of any mode is allowed.
    pub const fn npc() -> Self {
        Self::new(false, false)
    }
}

impl Default for AttachOptions {
    fn default() -> Self {
        Self::player()
    }
}

/// Why an attach / detach was rejected. [`AttachReject::code`] gives the
/// stable machine-readable code (plan 47 §2B).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AttachReject {
    /// The addon or the weapon section is not registered.
    UnknownSection {
        /// Section that is missing.
        section: SectionId,
    },
    /// The target socket does not exist.
    UnknownSocket {
        /// Missing socket path.
        path: SocketPath,
    },
    /// The socket mount does not accept the addon mount.
    MountMismatch {
        /// Target socket path.
        path: SocketPath,
        /// Mount the socket provides.
        socket_mount: MountTypeId,
        /// Mount the addon needs.
        addon_mount: MountTypeId,
    },
    /// The socket whitelist does not list the addon section.
    NotInWhitelist {
        /// Target socket path.
        path: SocketPath,
        /// Addon section.
        section: SectionId,
    },
    /// `Ort::Right` was requested for an addon without `has_ort`.
    OrtNotSupported {
        /// Addon section.
        section: SectionId,
    },
    /// The socket is occupied and replacement is not allowed.
    Occupied {
        /// Target socket path.
        path: SocketPath,
        /// Node that occupies the socket.
        by: AttachId,
    },
    /// A conflicting addon (or the new addon itself) has conflict mode `deny`.
    ConflictDeny {
        /// Conflicting nodes.
        conflicts: Vec<AttachId>,
        /// Groups that caused the conflict.
        groups: Vec<GroupId>,
    },
    /// A conflicting addon sits in a required socket and cannot be detached.
    ConflictNotDetachable {
        /// Conflicting nodes.
        conflicts: Vec<AttachId>,
        /// Required sockets of those nodes.
        slots: Vec<SocketId>,
    },
    /// Conflicts exist but eviction is disabled (`AttachOptions::allow_evict`).
    ConflictNotAllowed {
        /// Conflicting nodes.
        conflicts: Vec<AttachId>,
    },
    /// A required (`dont_detachable_slots`) root socket would be left empty.
    RequiredSocket {
        /// Socket path.
        path: SocketPath,
    },
    /// No socket of the weapon accepts the addon (auto-slot selection).
    NoFreeSocket {
        /// Addon section.
        section: SectionId,
    },
    /// The plan was built for an older tree generation (a node was added or
    /// removed since): re-plan instead of applying a stale install.
    StalePlan {
        /// Tree revision when the plan was built.
        plan_revision: u64,
        /// Current tree revision.
        tree_revision: u64,
    },
    /// The plan was built for another weapon section.
    WeaponMismatch {
        /// Weapon the plan is applied to.
        weapon: SectionId,
        /// Weapon the plan was built for.
        plan_weapon: SectionId,
    },
    /// The node id does not exist in the tree.
    UnknownNode {
        /// Missing node id.
        id: AttachId,
    },
}

impl AttachReject {
    /// Stable machine-readable code (`mount_mismatch`, `not_in_whitelist`,
    /// `required_socket`, `conflict_deny`, `conflict_not_detachable`,
    /// `conflict_not_allowed`, `no_free_socket`, `occupied`,
    /// `unknown_section`, `unknown_socket`, `ort_not_supported`,
    /// `unknown_node`, `stale_plan`, `weapon_mismatch`).
    pub fn code(&self) -> &'static str {
        match self {
            AttachReject::UnknownSection { .. } => "unknown_section",
            AttachReject::UnknownSocket { .. } => "unknown_socket",
            AttachReject::MountMismatch { .. } => "mount_mismatch",
            AttachReject::NotInWhitelist { .. } => "not_in_whitelist",
            AttachReject::OrtNotSupported { .. } => "ort_not_supported",
            AttachReject::Occupied { .. } => "occupied",
            AttachReject::ConflictDeny { .. } => "conflict_deny",
            AttachReject::ConflictNotDetachable { .. } => "conflict_not_detachable",
            AttachReject::ConflictNotAllowed { .. } => "conflict_not_allowed",
            AttachReject::RequiredSocket { .. } => "required_socket",
            AttachReject::NoFreeSocket { .. } => "no_free_socket",
            AttachReject::StalePlan { .. } => "stale_plan",
            AttachReject::WeaponMismatch { .. } => "weapon_mismatch",
            AttachReject::UnknownNode { .. } => "unknown_node",
        }
    }
}

impl fmt::Display for AttachReject {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            AttachReject::UnknownSection { section } => {
                write!(f, "unknown section `{section}`")
            }
            AttachReject::UnknownSocket { path } => write!(f, "unknown socket `{path}`"),
            AttachReject::MountMismatch {
                path,
                socket_mount,
                addon_mount,
            } => write!(
                f,
                "socket `{path}` has mount `{socket_mount}`, addon needs `{addon_mount}`"
            ),
            AttachReject::NotInWhitelist { path, section } => {
                write!(f, "`{section}` is not in the whitelist of socket `{path}`")
            }
            AttachReject::OrtNotSupported { section } => {
                write!(f, "`{section}` has no right orientation (has_ort)")
            }
            AttachReject::Occupied { path, by } => {
                write!(f, "socket `{path}` is occupied by node #{by}")
            }
            AttachReject::ConflictDeny { conflicts, groups } => write!(
                f,
                "conflict mode is deny (nodes {conflicts:?}, groups {groups:?})"
            ),
            AttachReject::ConflictNotDetachable { conflicts, slots } => write!(
                f,
                "conflicting addons {conflicts:?} sit in required sockets {slots:?}"
            ),
            AttachReject::ConflictNotAllowed { conflicts } => {
                write!(f, "conflicting addons {conflicts:?} cannot be evicted")
            }
            AttachReject::RequiredSocket { path } => {
                write!(f, "socket `{path}` is required and cannot be left empty")
            }
            AttachReject::NoFreeSocket { section } => {
                write!(f, "no socket accepts `{section}`")
            }
            AttachReject::StalePlan {
                plan_revision,
                tree_revision,
            } => write!(
                f,
                "stale attach plan (tree revision {tree_revision}, plan built at {plan_revision})"
            ),
            AttachReject::WeaponMismatch {
                weapon,
                plan_weapon,
            } => write!(
                f,
                "attach plan for weapon `{plan_weapon}` cannot be applied to `{weapon}`"
            ),
            AttachReject::UnknownNode { id } => write!(f, "unknown node #{id}"),
        }
    }
}

/// Non-fatal diagnostics of a default-addon spawn.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AttachWarning {
    /// Default addon mount does not match the socket mount (the engine logs
    /// `WarnDefaultAddonSlotTypeMismatch` and installs it anyway).
    MountMismatch {
        /// Target socket path.
        path: SocketPath,
        /// Mount of the socket.
        socket_mount: MountTypeId,
        /// Mount of the addon.
        addon_mount: MountTypeId,
    },
    /// The default names a section that does not exist.
    DefaultSectionMissing {
        /// Default key.
        key: String,
        /// Missing section.
        section: SectionId,
    },
    /// The default names a socket that does not exist.
    DefaultSocketMissing {
        /// Default key.
        key: String,
        /// Missing socket.
        socket: SocketId,
    },
    /// A nested default path does not resolve (container addon not installed
    /// or not declared).
    DefaultPathMissing {
        /// Default key.
        key: String,
        /// First path component that could not be resolved.
        part: String,
    },
    /// The default socket is already occupied.
    DefaultSlotOccupied {
        /// Default key.
        key: String,
        /// Socket path.
        path: SocketPath,
    },
    /// The default addon is not in the socket whitelist.
    DefaultNotInWhitelist {
        /// Default key.
        key: String,
        /// Addon section.
        section: SectionId,
    },
}

impl AttachWarning {
    /// Machine-readable code.
    pub fn code(&self) -> &'static str {
        match self {
            AttachWarning::MountMismatch { .. } => "mount_mismatch",
            AttachWarning::DefaultSectionMissing { .. } => "default_section_missing",
            AttachWarning::DefaultSocketMissing { .. } => "default_socket_missing",
            AttachWarning::DefaultPathMissing { .. } => "default_path_missing",
            AttachWarning::DefaultSlotOccupied { .. } => "default_slot_occupied",
            AttachWarning::DefaultNotInWhitelist { .. } => "default_not_in_whitelist",
        }
    }
}

/// Candidate socket returned by [`resolve_sockets`].
#[derive(Clone, Debug, PartialEq)]
pub struct SocketCandidate {
    /// Socket path.
    pub path: SocketPath,
    /// Mount of the socket.
    pub mount: MountTypeId,
    /// Nesting depth (`0` = weapon root socket).
    pub depth: u32,
    /// Node that occupies the socket, if any.
    pub occupied: Option<AttachId>,
    /// True when the addon can be attached (or replace the occupant) here.
    pub can_attach: bool,
    /// Rejection reason when `can_attach` is false.
    pub reject: Option<AttachReject>,
    /// Node that would be replaced.
    pub replace: Option<AttachId>,
    /// Nodes that would be evicted by conflict resolution.
    pub evict: Vec<AttachId>,
}

/// Result of [`can_attach`]: what `attach` would do.
#[derive(Clone, Debug, PartialEq)]
pub struct AttachPlan {
    /// Weapon section.
    pub weapon: SectionId,
    /// Addon section.
    pub section: SectionId,
    /// Target socket.
    pub path: SocketPath,
    /// Orientation.
    pub ort: Ort,
    /// Mount of the socket.
    pub mount: MountTypeId,
    /// Tree revision when the plan was built ([`AttachmentTree::revision`]);
    /// `attach` refuses the plan when the tree changed in between.
    pub revision: u64,
    /// Node that will be replaced (detached with its children) first.
    pub replace: Option<AttachId>,
    /// Nodes evicted by conflict resolution (children detached with them).
    pub evict: Vec<AttachId>,
    /// Non-fatal warnings.
    pub warnings: Vec<AttachWarning>,
}

/// Result of [`attach`] / [`replace`].
#[derive(Clone, Debug, PartialEq)]
pub struct AttachOutcome {
    /// New node id.
    pub node: AttachId,
    /// Addon section.
    pub section: SectionId,
    /// Socket the addon was installed into.
    pub path: SocketPath,
    /// Orientation.
    pub ort: Ort,
    /// Replaced node, if any.
    pub replaced: Option<AttachId>,
    /// Evicted subtree roots.
    pub evicted: Vec<AttachId>,
    /// Everything that was removed, children first.
    pub detached: Vec<AttachedItem>,
    /// Non-fatal warnings.
    pub warnings: Vec<AttachWarning>,
}

/// Result of [`detach`].
#[derive(Clone, Debug, PartialEq)]
pub struct DetachOutcome {
    /// Weapon section.
    pub weapon: SectionId,
    /// Removed nodes, children first.
    pub detached: Vec<AttachedItem>,
}

/// Result of [`spawn_defaults`].
#[derive(Clone, Debug, Default, PartialEq)]
pub struct DefaultSpawnReport {
    /// Weapon section.
    pub weapon: SectionId,
    /// True when `defaults_spawned` was already set (nothing was done).
    pub already_spawned: bool,
    /// Newly installed nodes.
    pub spawned: Vec<AttachId>,
    /// Non-fatal diagnostics.
    pub warnings: Vec<AttachWarning>,
}

/// Resolve a socket definition: a root socket of the weapon or a nested
/// socket of the container addon at `path.parent`.
pub fn resolve_socket_def(
    regs: &AttachmentRegistries,
    weapon: &str,
    tree: &AttachmentTree,
    path: &SocketPath,
) -> Option<SocketDef> {
    match path.parent {
        None => regs.weapon(weapon)?.socket(&path.socket).cloned(),
        Some(parent) => {
            let node = tree.node(parent)?;
            let def = regs.attachment(&node.section)?;
            def.resolve_nested_socket(&path.socket)
        }
    }
}

/// Node that occupies `path`, if any.
pub fn occupant<'a>(tree: &'a AttachmentTree, path: &SocketPath) -> Option<&'a AttachNode> {
    tree.nodes.iter().find(|n| {
        n.parent == path.parent && n.socket.eq_ignore_ascii_case(&path.socket)
    })
}

pub(super) fn push_warning(warnings: &mut Vec<AttachWarning>, warning: AttachWarning) {
    if !warnings.contains(&warning) && warnings.len() < 64 {
        warnings.push(warning);
    }
}

/// Check whether `addon_section` can be attached into `path` of `weapon` with
/// default (player) options. Returns the plan `attach` would execute.
pub fn can_attach(
    regs: &AttachmentRegistries,
    weapon: &str,
    tree: &AttachmentTree,
    addon_section: &str,
    path: &SocketPath,
) -> Result<AttachPlan, AttachReject> {
    can_attach_with(regs, weapon, tree, addon_section, path, AttachOptions::player())
}

/// [`can_attach`] with explicit [`AttachOptions`].
pub fn can_attach_with(
    regs: &AttachmentRegistries,
    weapon: &str,
    tree: &AttachmentTree,
    addon_section: &str,
    path: &SocketPath,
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
    let Some(socket) = resolve_socket_def(regs, weapon, tree, path) else {
        return Err(AttachReject::UnknownSocket { path: path.clone() });
    };
    if !regs.accepts(&socket.mount, &addon.mount) {
        return Err(AttachReject::MountMismatch {
            path: path.clone(),
            socket_mount: socket.mount.clone(),
            addon_mount: addon.mount.clone(),
        });
    }
    if !socket.allows(&addon.section) {
        return Err(AttachReject::NotInWhitelist {
            path: path.clone(),
            section: addon.section.clone(),
        });
    }
    // Orientation is checked with the caller's `ort`; `can_attach` has no
    // `ort` parameter, so right orientation is validated by `attach_to` /
    // `replace` through `check_ort`.
    let replace = occupant(tree, path).map(|n| n.id);
    if let Some(by) = replace {
        if !options.allow_replace {
            return Err(AttachReject::Occupied {
                path: path.clone(),
                by,
            });
        }
    }
    // Nodes excluded from the conflict scan: the ancestors of the target
    // socket's container and the replaced node with its subtree.
    let mut exclude: Vec<AttachId> = match path.parent {
        Some(parent) => {
            let mut list = tree.ancestors(parent);
            list.push(parent);
            list
        }
        None => Vec::new(),
    };
    if let Some(by) = replace {
        exclude.push(by);
        exclude.extend(tree.descendants(by));
    }
    let new_desc = conflict::descriptor_for(regs, weapon, tree, addon, path);
    let scan = conflict::scan_conflicts(regs, weapon, tree, &new_desc, &exclude);
    if !scan.conflicts.is_empty() {
        if scan.deny {
            return Err(AttachReject::ConflictDeny {
                conflicts: scan.conflicts,
                groups: scan.groups,
            });
        }
        if !options.allow_evict {
            return Err(AttachReject::ConflictNotAllowed {
                conflicts: scan.conflicts,
            });
        }
        let evict = conflict::filter_evictions(tree, &scan.conflicts);
        let mut required_slots: Vec<SocketId> = Vec::new();
        for id in &evict {
            if let Some(node) = tree.node(*id) {
                if node.parent.is_none() && root_socket_required(regs, weapon, &node.socket) {
                    required_slots.push(node.socket.clone());
                }
            }
        }
        if !required_slots.is_empty() {
            return Err(AttachReject::ConflictNotDetachable {
                conflicts: evict,
                slots: required_slots,
            });
        }
        return Ok(AttachPlan {
            weapon: weapon.to_ascii_lowercase(),
            section: addon.section.clone(),
            path: path.clone(),
            ort: Ort::Left,
            mount: socket.mount,
            replace,
            revision: tree.revision(),
            evict,
            warnings: Vec::new(),
        });
    }
    Ok(AttachPlan {
        weapon: weapon.to_ascii_lowercase(),
        section: addon.section.clone(),
        path: path.clone(),
        ort: Ort::Left,
        mount: socket.mount,
        replace,
        evict: Vec::new(),
        warnings: Vec::new(),
        revision: tree.revision(),
    })
}

pub(super) fn root_socket_required(regs: &AttachmentRegistries, weapon: &str, socket: &str) -> bool {
    regs.weapon(weapon)
        .and_then(|ws| ws.socket(socket))
        .is_some_and(|s| s.required)
}

pub(super) fn check_ort(regs: &AttachmentRegistries, section: &str, ort: Ort) -> Result<(), AttachReject> {
    if ort.is_right() {
        let allowed = regs
            .attachment(section)
            .is_some_and(|def| def.has_ort);
        if !allowed {
            return Err(AttachReject::OrtNotSupported {
                section: section.to_ascii_lowercase(),
            });
        }
    }
    Ok(())
}

pub(super) fn candidate_for(
    regs: &AttachmentRegistries,
    weapon: &str,
    tree: &AttachmentTree,
    addon_section: &str,
    path: &SocketPath,
    depth: u32,
    options: AttachOptions,
) -> SocketCandidate {
    let mount = resolve_socket_def(regs, weapon, tree, path)
        .map(|s| s.mount)
        .unwrap_or_default();
    let occupied = occupant(tree, path).map(|n| n.id);
    match can_attach_with(regs, weapon, tree, addon_section, path, options) {
        Ok(plan) => SocketCandidate {
            path: path.clone(),
            mount,
            depth,
            occupied,
            can_attach: true,
            reject: None,
            replace: plan.replace,
            evict: plan.evict,
        },
        Err(reject) => SocketCandidate {
            path: path.clone(),
            mount,
            depth,
            occupied,
            can_attach: false,
            reject: Some(reject),
            replace: None,
            evict: Vec::new(),
        },
    }
}

