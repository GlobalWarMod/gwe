//! Attachment registries (plan 47 §2B, brief §3.4.3, plan 45 §4.3).
//!
//! Every record lives in a [`gwe_registry::Registry`] / [`gwe_registry::ListRegistry`]
//! with owners, deterministic order, conflict policy and data patches (API-2a):
//!
//! | registry | key | record |
//! |---|---|---|
//! | [`AttachmentRegistry`] | addon section | [`AttachmentDef`] |
//! | [`MountTypeRegistry`] | mount id | [`MountTypeDef`] |
//! | [`SocketDefRegistry`] | weapon section | [`WeaponSockets`] |
//! | [`AutoSlotPolicyRegistry`] | (list) | [`AutoSlotPolicy`] |
//! | [`ConflictGroupRegistry`] | group id | [`ConflictGroupDef`] |
//! | [`HudAttachRegistry`] | addon section | [`HudAttach`] |
//!
//! [`AttachmentRegistries`] bundles all six: built-in data is registered as
//! `Owner::Builtin("gwe-items")`, so addons can override or extend it through
//! the regular `gwe-registry` API and remove everything on scope release.

use std::path::Path;

use gwe_registry::{
    Ctx, Entry, HubError, ListId, ListRegistry, Owner, PatchOp, PatchOutcome, RegisterOutcome,
    Registry, RegistryError, RegistryHub, RegistryRef, ConflictRecord, Value,
};

use crate::attachment::defs::*;
use crate::attachment::legacy::ParsedAttachments;
use crate::attachment::types::*;
use crate::entry_registry::BUILTIN_PROVIDER;

macro_rules! registry_newtype {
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

macro_rules! patchable {
    ($name:ident) => {
        impl $name {
            /// Apply a data patch to a registered record (transactional, see
            /// [`gwe_registry::Registry::patch`]).
            pub fn patch(
                &mut self,
                id: &str,
                op: PatchOp,
                ctx: &mut Ctx,
            ) -> Result<PatchOutcome, RegistryError> {
                self.inner.patch(&id.to_ascii_lowercase(), op, ctx)
            }
        }
    };
}

registry_newtype!(
    /// Addon definitions keyed by section (`Registry<String, AttachmentDef>`).
    AttachmentRegistry,
    AttachmentDef,
    "attachments"
);
patchable!(AttachmentRegistry);

registry_newtype!(
    /// Mount types keyed by mount id (`Registry<String, MountTypeDef>`).
    MountTypeRegistry,
    MountTypeDef,
    "mounts"
);
patchable!(MountTypeRegistry);

registry_newtype!(
    /// Per-weapon socket tables keyed by weapon section.
    SocketDefRegistry,
    WeaponSockets,
    "weapon_sockets"
);
patchable!(SocketDefRegistry);

registry_newtype!(
    /// Conflict group records (diagnostics / UI).
    ConflictGroupRegistry,
    ConflictGroupDef,
    "conflict_groups"
);

registry_newtype!(
    /// How an addon is drawn in the hands (link to the HUD profile).
    HudAttachRegistry,
    HudAttach,
    "hud_attach"
);

/// Ordered list of auto-slot policies (`ListRegistry<AutoSlotPolicy>`).
#[derive(Clone, Debug, Default)]
pub struct AutoSlotPolicyRegistry {
    inner: ListRegistry<AutoSlotPolicy>,
}

impl AutoSlotPolicyRegistry {
    /// Empty policy list with `name`.
    pub fn new(name: &str) -> Self {
        Self {
            inner: ListRegistry::new(name),
        }
    }

    /// Underlying list registry.
    pub fn inner(&self) -> &ListRegistry<AutoSlotPolicy> {
        &self.inner
    }

    /// Mutable access to the underlying list registry.
    pub fn inner_mut(&mut self) -> &mut ListRegistry<AutoSlotPolicy> {
        &mut self.inner
    }

    /// Number of policies.
    pub fn len(&self) -> usize {
        self.inner.len()
    }

    /// True when no policy is registered.
    pub fn is_empty(&self) -> bool {
        self.inner.is_empty()
    }

    /// Append a policy with an explicit `order`.
    pub fn push(&mut self, policy: AutoSlotPolicy, order: i32, ctx: &mut Ctx) -> ListId {
        self.inner.push(policy, order, ctx)
    }

    /// Append a policy with `order = 0`.
    pub fn push_default(&mut self, policy: AutoSlotPolicy, ctx: &mut Ctx) -> ListId {
        self.inner.push_default(policy, ctx)
    }

    /// Remove a policy by handle.
    pub fn remove(&mut self, id: ListId, ctx: &Ctx) -> Result<Option<gwe_registry::ListEntry<AutoSlotPolicy>>, RegistryError> {
        self.inner.remove(id, ctx)
    }

    /// Remove every policy owned by `owner`.
    pub fn remove_owner(&mut self, owner: &Owner) -> usize {
        self.inner.remove_owner(owner)
    }

    /// Policies in ascending order.
    pub fn values(&self) -> impl Iterator<Item = &AutoSlotPolicy> + '_ {
        self.inner.values()
    }

    /// Policies in ascending order as a vector.
    pub fn policies(&self) -> Vec<&AutoSlotPolicy> {
        self.inner.values().collect()
    }

    /// First policy (in order) whose `matches` applies to `addon`.
    pub fn select(&self, addon: &AttachmentDef) -> Option<&AutoSlotPolicy> {
        self.inner.values().find(|p| p.matches.matches(addon))
    }
}

/// Built-in mount types: the numeric `slot_type` ids of the engine plus the
/// three legacy old-scheme mounts. `picatinny` accepts `weaver` accessories;
/// everything else accepts only itself.
pub fn builtin_mount_types() -> Vec<MountTypeDef> {
    vec![
        MountTypeDef::new(MOUNT_PICATINNY, "Picatinny rail").with_accepts([MOUNT_WEAVER]),
        MountTypeDef::new(MOUNT_WEAVER, "Weaver rail"),
        MountTypeDef::new(MOUNT_DOVETAIL, "Dovetail rail"),
        MountTypeDef::new(MOUNT_G3, "G3 claw mount"),
        MountTypeDef::new(MOUNT_UNUSED, "Unused slot type (65534)"),
        MountTypeDef::new(MOUNT_NONE, "No mount (65535)"),
        MountTypeDef::new(MOUNT_LEGACY_SCOPE, "Legacy scope socket"),
        MountTypeDef::new(MOUNT_LEGACY_SILENCER, "Legacy silencer socket"),
        MountTypeDef::new(MOUNT_LEGACY_LAUNCHER, "Legacy grenade launcher socket"),
    ]
}

/// Mount definitions for legacy numeric codes that have no built-in mount
/// (`legacy_<code>`); built-in codes are skipped.
pub fn mount_types_for_codes(codes: &[u16]) -> Vec<MountTypeDef> {
    let mut out: Vec<MountTypeDef> = Vec::new();
    for code in codes {
        let id = legacy_mount_id(*code);
        if out.iter().any(|m| m.id == id) || legacy_mount_code(&id).is_some() && !id.starts_with("legacy_") {
            continue;
        }
        if builtin_mount_types().iter().any(|m| m.id == id) {
            continue;
        }
        out.push(MountTypeDef::new(&id, &format!("Legacy slot_type {code}")));
    }
    out
}

/// Built-in auto-slot policies: the data form of the engine's
/// `DeterminateParentSlotForAddon` if-chain (wiki `attachment_system.md`).
/// Registered in this order, so the first matching policy wins.
pub fn builtin_auto_slot_policies() -> Vec<AutoSlotPolicy> {
    let nested = |socket: &str, prefix: &str| PolicyStep::NestedSocketInPrefix {
        socket: socket.to_owned(),
        section_prefix: prefix.to_owned(),
    };
    let occupied_nested = |socket: &str, prefix: &str| PolicyStep::OccupiedNestedInPrefix {
        socket: socket.to_owned(),
        section_prefix: prefix.to_owned(),
    };
    vec![
        AutoSlotPolicy {
            id: "scope".to_owned(),
            matches: PolicyMatch::HasScopeTexture,
            steps: vec![
                PolicyStep::RootSocket("slot_1".to_owned()),
                nested("slot_1", "plnk_"),
                nested("slot_1", "atch_"),
                PolicyStep::OccupiedRootSocket("slot_1".to_owned()),
                occupied_nested("slot_1", "plnk_"),
                occupied_nested("slot_1", "atch_"),
            ],
        },
        AutoSlotPolicy {
            id: "lsa".to_owned(),
            matches: PolicyMatch::Kind(AddonKind::Lsa),
            steps: vec![
                PolicyStep::RootSocket("slot_3".to_owned()),
                PolicyStep::RootSocket("slot_2".to_owned()),
                PolicyStep::RootSocket("slot_1".to_owned()),
                nested("slot_1", "plnk_"),
                nested("slot_2", "plnk_"),
                PolicyStep::LastFreeRoot,
                PolicyStep::LastFreeNested,
            ],
        },
        AutoSlotPolicy {
            id: "plnk".to_owned(),
            matches: PolicyMatch::SectionPrefix("plnk_".to_owned()),
            steps: vec![
                PolicyStep::RootSocket("slot_2".to_owned()),
                PolicyStep::RootSocket("slot_3".to_owned()),
                PolicyStep::RootSocket("slot_4".to_owned()),
                PolicyStep::RootSocket("slot_5".to_owned()),
                PolicyStep::LastFreeRoot,
                PolicyStep::LastFreeNested,
            ],
        },
        AutoSlotPolicy {
            id: "default".to_owned(),
            matches: PolicyMatch::Any,
            steps: vec![
                PolicyStep::RootSocket("slot_1".to_owned()),
                nested("slot_1", "plnk_"),
                nested("slot_2", "plnk_"),
                PolicyStep::RootSocket("slot_2".to_owned()),
                PolicyStep::RootSocket("slot_3".to_owned()),
                PolicyStep::RootSocket("slot_4".to_owned()),
                PolicyStep::RootSocket("slot_5".to_owned()),
                PolicyStep::LastFreeRoot,
                PolicyStep::LastFreeNested,
            ],
        },
    ]
}

/// Counters of an [`AttachmentRegistries`] bundle.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct AttachmentCounts {
    /// Registered addon definitions.
    pub attachments: usize,
    /// Registered mount types.
    pub mounts: usize,
    /// Weapon socket tables.
    pub weapon_sections: usize,
    /// Root sockets over all weapon tables.
    pub sockets: usize,
    /// Default addons over all weapon tables.
    pub defaults: usize,
    /// Auto-slot policies.
    pub policies: usize,
    /// Conflict groups.
    pub conflict_groups: usize,
    /// HUD attach records.
    pub hud_attach: usize,
}

/// Result of [`AttachmentRegistries::remove_owner`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct OwnerRemoval {
    /// Removed attachments.
    pub attachments: usize,
    /// Removed mounts.
    pub mounts: usize,
    /// Removed weapon socket tables.
    pub weapon_sections: usize,
    /// Removed policies.
    pub policies: usize,
    /// Removed conflict groups.
    pub conflict_groups: usize,
    /// Removed HUD attach records.
    pub hud_attach: usize,
}

impl OwnerRemoval {
    /// Total removed records.
    pub fn total(&self) -> usize {
        self.attachments
            + self.mounts
            + self.weapon_sections
            + self.policies
            + self.conflict_groups
            + self.hud_attach
    }
}

/// Bundle of the six attachment registries (dogfooding `gwe-registry`).
#[derive(Clone, Debug, Default)]
pub struct AttachmentRegistries {
    attachments: AttachmentRegistry,
    mounts: MountTypeRegistry,
    sockets: SocketDefRegistry,
    policies: AutoSlotPolicyRegistry,
    conflict_groups: ConflictGroupRegistry,
    hud_attach: HudAttachRegistry,
}

impl AttachmentRegistries {
    /// Registries with their names but without any record.
    pub fn empty() -> Self {
        Self {
            attachments: AttachmentRegistry::default(),
            mounts: MountTypeRegistry::default(),
            sockets: SocketDefRegistry::default(),
            policies: AutoSlotPolicyRegistry::new("auto_slot_policies"),
            conflict_groups: ConflictGroupRegistry::default(),
            hud_attach: HudAttachRegistry::default(),
        }
    }

    /// [`AttachmentRegistries::empty`] plus the built-in mount types and
    /// auto-slot policies, registered as `Owner::Builtin("gwe-items")`.
    pub fn with_builtins() -> Self {
        let mut out = Self::empty();
        let mut ctx = Ctx::builtin(BUILTIN_PROVIDER);
        for (index, mount) in builtin_mount_types().into_iter().enumerate() {
            let _ = out
                .mounts
                .register_ordered(&mount.id.clone(), mount, index as i32, &mut ctx);
        }
        for (index, policy) in builtin_auto_slot_policies().into_iter().enumerate() {
            out.policies.push(policy, index as i32, &mut ctx);
        }
        out
    }

    /// Register parsed config data as builtins on top of
    /// [`AttachmentRegistries::with_builtins`].
    pub fn from_parsed(parsed: &ParsedAttachments) -> Self {
        let mut out = Self::with_builtins();
        let mut ctx = Ctx::builtin(BUILTIN_PROVIDER);
        for (index, mount) in parsed.mount_types.iter().enumerate() {
            if out.mounts.contains(&mount.id) {
                continue;
            }
            let _ = out
                .mounts
                .register_ordered(&mount.id.clone(), mount.clone(), index as i32, &mut ctx);
        }
        for (index, def) in parsed.attachments.iter().enumerate() {
            let _ = out
                .attachments
                .register_ordered(&def.section.clone(), def.clone(), index as i32, &mut ctx);
            let hud = HudAttach {
                section: def.section.clone(),
                visual: def.visual.clone(),
                visual_right: def.visual_right.clone(),
                hide_bones: def.hide_bones.clone(),
                show_bones: def.show_bones.clone(),
                ..HudAttach::default()
            };
            let _ = out
                .hud_attach
                .register_ordered(&def.section.clone(), hud, index as i32, &mut ctx);
        }
        for (index, weapon) in parsed.weapons.iter().enumerate() {
            let _ = out.sockets.register_ordered(
                &weapon.section.clone(),
                weapon.clone(),
                index as i32,
                &mut ctx,
            );
        }
        for (index, group) in parsed.conflict_groups.iter().enumerate() {
            let _ = out.conflict_groups.register_ordered(
                &group.id.clone(),
                group.clone(),
                index as i32,
                &mut ctx,
            );
        }
        out
    }

    /// Parse the game configs under `root` (tolerant: a missing root yields
    /// builtins only) and build the registries from them.
    pub fn from_configs(root: &Path) -> Self {
        Self::from_parsed(&ParsedAttachments::load(root))
    }

    /// Counters of the bundle.
    pub fn counts(&self) -> AttachmentCounts {
        AttachmentCounts {
            attachments: self.attachments.len(),
            mounts: self.mounts.len(),
            weapon_sections: self.sockets.len(),
            sockets: self.sockets.iter().map(|(_, e)| e.value.sockets.len()).sum(),
            defaults: self.sockets.iter().map(|(_, e)| e.value.defaults.len()).sum(),
            policies: self.policies.len(),
            conflict_groups: self.conflict_groups.len(),
            hud_attach: self.hud_attach.len(),
        }
    }

    /// Move the bundle into a shared [`RegistryHub`] as
    /// `gwe-items.attachments`.
    pub fn into_hub(self, hub: &RegistryHub) -> Result<RegistryRef<Self>, HubError> {
        hub.insert("gwe-items.attachments", self)
    }

    /// Remove every record owned by `owner` from all six registries.
    pub fn remove_owner(&mut self, owner: &Owner) -> OwnerRemoval {
        OwnerRemoval {
            attachments: self.attachments.remove_owner(owner),
            mounts: self.mounts.remove_owner(owner),
            weapon_sections: self.sockets.remove_owner(owner),
            policies: self.policies.remove_owner(owner),
            conflict_groups: self.conflict_groups.remove_owner(owner),
            hud_attach: self.hud_attach.remove_owner(owner),
        }
    }

    /// Addon definition by section (case-insensitive).
    pub fn attachment(&self, section: &str) -> Option<&AttachmentDef> {
        self.attachments.get(section)
    }

    /// Owner of an addon definition, when registered.
    pub fn owner_of(&self, section: &str) -> Option<&Owner> {
        self.attachments.owner_of(section)
    }

    /// Weapon socket table by section (case-insensitive).
    pub fn weapon(&self, section: &str) -> Option<&WeaponSockets> {
        self.sockets.get(section)
    }

    /// Mount definition by id (case-insensitive).
    pub fn mount(&self, id: &str) -> Option<&MountTypeDef> {
        self.mounts.get(id)
    }

    /// True when a socket of `socket_mount` accepts an addon of `addon_mount`:
    /// equal ids always match, otherwise the socket's mount definition must
    /// list the addon mount in `accepts`. Unknown socket mounts only accept
    /// themselves.
    pub fn accepts(&self, socket_mount: &str, addon_mount: &str) -> bool {
        if socket_mount.eq_ignore_ascii_case(addon_mount) {
            return true;
        }
        self.mounts
            .get(socket_mount)
            .is_some_and(|def| def.accepts_mount(addon_mount))
    }

    /// Attachment registry.
    pub fn attachments(&self) -> &AttachmentRegistry {
        &self.attachments
    }

    /// Mutable attachment registry.
    pub fn attachments_mut(&mut self) -> &mut AttachmentRegistry {
        &mut self.attachments
    }

    /// Mount registry.
    pub fn mounts(&self) -> &MountTypeRegistry {
        &self.mounts
    }

    /// Mutable mount registry.
    pub fn mounts_mut(&mut self) -> &mut MountTypeRegistry {
        &mut self.mounts
    }

    /// Weapon socket registry.
    pub fn sockets(&self) -> &SocketDefRegistry {
        &self.sockets
    }

    /// Mutable weapon socket registry.
    pub fn sockets_mut(&mut self) -> &mut SocketDefRegistry {
        &mut self.sockets
    }

    /// Auto-slot policy list.
    pub fn policies(&self) -> &AutoSlotPolicyRegistry {
        &self.policies
    }

    /// Mutable auto-slot policy list.
    pub fn policies_mut(&mut self) -> &mut AutoSlotPolicyRegistry {
        &mut self.policies
    }

    /// Conflict group registry.
    pub fn conflict_groups(&self) -> &ConflictGroupRegistry {
        &self.conflict_groups
    }

    /// Mutable conflict group registry.
    pub fn conflict_groups_mut(&mut self) -> &mut ConflictGroupRegistry {
        &mut self.conflict_groups
    }

    /// HUD attach registry.
    pub fn hud_attach(&self) -> &HudAttachRegistry {
        &self.hud_attach
    }

    /// Mutable HUD attach registry.
    pub fn hud_attach_mut(&mut self) -> &mut HudAttachRegistry {
        &mut self.hud_attach
    }

    /// Config diagnostics (A0 validator): unknown mounts, dangling whitelist
    /// entries, defaults pointing at missing sockets/sections and conflict
    /// groups that are not registered. Capped at 128 messages.
    pub fn validate(&self) -> Vec<String> {
        let mut out: Vec<String> = Vec::new();
        let mut push = |message: String| {
            if out.len() < 128 {
                out.push(message);
            }
        };
        for (_, entry) in self.attachments.iter() {
            let def = &entry.value;
            if !self.mounts.contains(&def.mount) {
                push(format!("[{}]: unknown mount `{}`", def.section, def.mount));
            }
            for mount in &def.provides {
                if !self.mounts.contains(mount) {
                    push(format!(
                        "[{}]: unknown provided mount `{mount}`",
                        def.section
                    ));
                }
            }
            for socket in &def.sockets {
                if !self.mounts.contains(&socket.mount) {
                    push(format!(
                        "[{}]: nested socket `{}` has unknown mount `{}`",
                        def.section, socket.id, socket.mount
                    ));
                }
                if let Some(list) = &socket.whitelist {
                    for section in list {
                        if !self.attachments.contains(section) {
                            push(format!(
                                "[{}]: nested socket `{}` whitelist names unknown addon `{section}`",
                                def.section, socket.id
                            ));
                        }
                    }
                }
                for group in slot_groups(&socket.conflict) {
                    if !self.conflict_groups.contains(group) {
                        push(format!(
                            "[{}]: nested socket `{}` uses unregistered conflict group `{group}`",
                            def.section, socket.id
                        ));
                    }
                }
            }
            for group in def.occupy_groups.iter().chain(def.conflict_groups.iter()) {
                if !self.conflict_groups.contains(group) {
                    push(format!(
                        "[{}]: uses unregistered conflict group `{group}`",
                        def.section
                    ));
                }
            }
        }
        for (_, entry) in self.sockets.iter() {
            let ws = &entry.value;
            for socket in &ws.sockets {
                if !self.mounts.contains(&socket.mount) {
                    push(format!(
                        "[{}]: socket `{}` has unknown mount `{}`",
                        ws.section, socket.id, socket.mount
                    ));
                }
                if let Some(list) = &socket.whitelist {
                    for section in list {
                        if !self.attachments.contains(section) {
                            push(format!(
                                "[{}]: socket `{}` whitelist names unknown addon `{section}`",
                                ws.section, socket.id
                            ));
                        }
                    }
                }
            }
            for default in &ws.defaults {
                let key = default.key();
                if !self.attachments.contains(&default.section) {
                    push(format!(
                        "[{}]: default `{key}` names unknown addon `{}`",
                        ws.section, default.section
                    ));
                }
                if default.is_root() && ws.socket(&default.path[0]).is_none() {
                    push(format!(
                        "[{}]: default `{key}` names unknown socket `{}`",
                        ws.section, default.path[0]
                    ));
                }
                for pair in default.path.chunks(3) {
                    if pair.len() == 3 && !self.attachments.contains(&pair[1]) {
                        push(format!(
                            "[{}]: default `{key}` path names unknown container `{}`",
                            ws.section, pair[1]
                        ));
                    }
                }
            }
        }
        out
    }

    /// Project an attachment record to a patchable [`Value`] (API-2a
    /// `PatchLayer`).
    pub fn attachment_value(&self, section: &str) -> Option<Value> {
        self.attachments
            .get(section)
            .map(crate::attachment::value::attachment_value)
    }

    /// Project a mount record to a patchable [`Value`].
    pub fn mount_value(&self, id: &str) -> Option<Value> {
        self.mounts
            .get(id)
            .map(crate::attachment::value::mount_type_value)
    }

    /// Project a weapon socket table to a patchable [`Value`].
    pub fn weapon_value(&self, section: &str) -> Option<Value> {
        self.sockets
            .get(section)
            .map(crate::attachment::value::weapon_sockets_value)
    }
}

/// All group ids referenced by a slot conflict override.
fn slot_groups(conflict: &SlotConflict) -> Vec<&String> {
    let mut out: Vec<&String> = Vec::new();
    if let Some(list) = &conflict.occupy_groups {
        out.extend(list.iter());
    }
    if let Some(list) = &conflict.conflict_groups {
        out.extend(list.iter());
    }
    out
}
