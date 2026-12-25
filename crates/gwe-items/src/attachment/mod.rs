//! Weapon attachment data model, registries, tree logic and the legacy GW LTX
//! parser (plan 47 §2B, brief §3.4.3; stages A0–A2 core).
//!
//! | module | contents |
//! |---|---|
//! | [`types`] / [`defs`] | [`AttachmentDef`], [`SocketDef`], [`MountTypeDef`], [`WeaponSockets`], scope / laser / stat data |
//! | [`registry`] | [`AttachmentRegistry`], [`MountTypeRegistry`], [`SocketDefRegistry`], [`AutoSlotPolicyRegistry`], [`ConflictGroupRegistry`], [`HudAttachRegistry`], [`AttachmentRegistries`] |
//! | [`value`] | `Value` projections and `Patchable` adapters (API-2a patches) |
//! | [`tree`] | [`AttachmentTree`], [`AttachNode`], [`SocketPath`] |
//! | [`rules`] | [`AttachReject`] codes, [`AttachPlan`], `can_attach` |
//! | [`ops`] | `resolve_sockets`, `auto_select_slot`, `attach` / `detach` / `replace`, `spawn_defaults` |
//! | [`conflict`] | conflict zone descriptors and scans |
//! | [`stats`] | weight / price / scoped / hidden bones aggregation |
//! | [`legacy`] | [`LegacyAttachmentParser`], [`ParsedAttachments`], [`LtxFile`] |
//! | [`state`] | [`WeaponAttachmentState`], [`AttachmentStateStore`] |
//!
//! Nothing in this module changes the existing `gwe-items` API: `ItemDef`,
//! `ItemRegistry` and `WeaponStats` are untouched.

pub mod conflict;
pub mod defs;
pub mod legacy;
mod legacy_util;
mod legacy_weapon;
pub mod ops;
pub mod registry;
pub mod rules;
pub mod state;
pub mod stats;
pub mod tree;
pub mod types;
pub mod value;

pub use conflict::{
    conflict_groups_between, descriptor_for, filter_evictions, node_descriptor, scan_conflicts,
    ConflictDesc, ConflictScan,
};
pub use defs::*;
pub use legacy::{
    load_legacy_attachments, parse_legacy_addons, LegacyAttachmentParser, LtxFile, ParsedAttachments,
    ParserStats, ADDON_FILES, LEGACY_NAMED_SOCKETS, SKIP_DIRS, SKIP_FILES, WEAPON_CONFIG_DIR,
};
pub use ops::{
    attach, attach_auto, attach_to, auto_select_slot, detach, replace, resolve_sockets,
    resolve_sockets_with, spawn_defaults,
};
pub use registry::{
    builtin_auto_slot_policies, builtin_mount_types, mount_types_for_codes, AttachmentCounts,
    AttachmentRegistries, AttachmentRegistry, AutoSlotPolicyRegistry, ConflictGroupRegistry,
    HudAttachRegistry, MountTypeRegistry, OwnerRemoval, SocketDefRegistry,
};
pub use rules::{
    can_attach, can_attach_with, occupant, resolve_socket_def, AttachOptions, AttachOutcome,
    AttachPlan, AttachReject, AttachWarning, DefaultSpawnReport, DetachOutcome, SocketCandidate,
};
pub use state::{AttachmentStateStore, WeaponAttachmentState};
pub use stats::{
    attachment_cost, attachment_stats, attachment_weight, hidden_weapon_bones, is_scoped,
    main_scope_node, silencer_node, stat_modifiers, AttachmentCost, AttachmentStats,
};
pub use tree::{nested_socket_defs, AttachNode, AttachedItem, AttachmentTree, SocketPath};
pub use types::*;
pub use value::{
    apply_attachment_value, apply_mount_type_value, apply_weapon_sockets_value, attachment_value,
    mount_type_value, socket_from_value, socket_value, weapon_sockets_value,
};
