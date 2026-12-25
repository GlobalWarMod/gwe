//! Attachment / socket / mount definitions and per-weapon socket tables
//! (plan 47 §2B, brief §3.4.3). Split from `types.rs` to keep files small.

use crate::attachment::types::*;

/// Definition of one attachment (addon) section.
#[derive(Clone, Debug, PartialEq)]
pub struct AttachmentDef {
    /// Config section (lower-case) — also the registry key.
    pub section: SectionId,
    /// HUD / world visual model path.
    pub visual: Option<AssetPath>,
    /// Model for the right orientation (`has_ort`).
    pub visual_right: Option<AssetPath>,
    /// `addon_type` role.
    pub kind: AddonKind,
    /// Mount type the addon itself needs (`slot_type`).
    pub mount: MountTypeId,
    /// Default mount type of the addon's nested sockets
    /// (`provided_slot_type`, at most one entry).
    pub provides: Vec<MountTypeId>,
    /// Explicit nested sockets (`slot_<N>` types and their conflict
    /// overrides).
    pub sockets: Vec<SocketDef>,
    /// `inv_weight` in kg.
    pub weight: f32,
    /// `cost` in roubles.
    pub cost: i64,
    /// Stat effects (data only).
    pub mods: Vec<StatModifier>,
    /// Scope parameters, when the addon is a scope / carries scope keys.
    pub scope: Option<ScopeParams>,
    /// Laser parameters, when the addon is an LЦУ / carries `laser_*` keys.
    pub laser: Option<LaserParams>,
    /// `mag_type` reload animation suffix.
    pub mag_type: Option<Sym>,
    /// `grip_type` reload animation suffix.
    pub grip_type: Option<Sym>,
    /// `ammo_mag_size` override of the magazine capacity.
    pub mag_size: Option<u32>,
    /// `attachment_occupy_groups`.
    pub occupy_groups: Vec<GroupId>,
    /// `attachment_conflict_groups`.
    pub conflict_groups: Vec<GroupId>,
    /// `attachment_conflict_mode` (default `Detach`).
    pub conflict_mode: ConflictMode,
    /// Bones hidden on the addon / weapon model while installed.
    pub hide_bones: Vec<BoneName>,
    /// Bones shown while installed.
    pub show_bones: Vec<BoneName>,
    /// `inverted_attachment`: do not inherit the parent roll when aiming.
    pub inverted: bool,
    /// `has_ort`: the addon has left and right orientations.
    pub has_ort: bool,
    /// `inv_name` localization id.
    pub name_id: Option<TextId>,
    /// Per-child `<addon>_*` conflict overrides declared in this (container)
    /// section.
    pub addon_overrides: Vec<AddonConflictOverride>,
    /// Legacy field mapping.
    pub legacy: LegacyMapping,
}

impl AttachmentDef {
    /// Definition skeleton: `base_scope` kind, `none` mount, `Detach`
    /// conflict mode.
    pub fn new(section: &str) -> Self {
        Self {
            section: section.to_ascii_lowercase(),
            visual: None,
            visual_right: None,
            kind: AddonKind::BaseScope,
            mount: MOUNT_NONE.to_owned(),
            provides: Vec::new(),
            sockets: Vec::new(),
            weight: 0.0,
            cost: 0,
            mods: Vec::new(),
            scope: None,
            laser: None,
            mag_type: None,
            grip_type: None,
            mag_size: None,
            occupy_groups: Vec::new(),
            conflict_groups: Vec::new(),
            conflict_mode: ConflictMode::Detach,
            hide_bones: Vec::new(),
            show_bones: Vec::new(),
            inverted: false,
            has_ort: false,
            name_id: None,
            addon_overrides: Vec::new(),
            legacy: LegacyMapping::default(),
        }
    }

    /// Explicit nested socket definition by id.
    pub fn nested_socket(&self, id: &str) -> Option<&SocketDef> {
        self.sockets.iter().find(|s| s.id.eq_ignore_ascii_case(id))
    }

    /// Mount type of a bone-derived nested socket `slot_<N>`: explicit
    /// `slot_<N>` type, then `provides` (`provided_slot_type`), then `none`.
    pub fn socket_mount_for_bone(&self, id: &str) -> MountTypeId {
        if let Some(index) = parse_slot_index(id) {
            if let Some(found) = self
                .sockets
                .iter()
                .find(|s| s.id.eq_ignore_ascii_case(id))
            {
                return found.mount.clone();
            }
            if let Some(found) = self.sockets.iter().find(|s| {
                s.id.strip_prefix("slot_")
                    .and_then(|n| n.parse::<u32>().ok())
                    == Some(index)
            }) {
                return found.mount.clone();
            }
        }
        self.provides
            .first()
            .cloned()
            .unwrap_or_else(|| MOUNT_NONE.to_owned())
    }

    /// Resolve a nested socket: the explicit definition when present, else a
    /// bone-derived socket for `slot_<N>` (identity transform, mount from
    /// [`AttachmentDef::socket_mount_for_bone`], conflict override taken from
    /// the explicit definition if only that part exists).
    pub fn resolve_nested_socket(&self, id: &str) -> Option<SocketDef> {
        if let Some(explicit) = self.nested_socket(id) {
            return Some(explicit.clone());
        }
        if parse_slot_index(id).is_none() {
            return None;
        }
        let mount = self.socket_mount_for_bone(id);
        if mount == MOUNT_NONE && self.provides.is_empty() {
            return None;
        }
        Some(SocketDef {
            id: id.to_owned(),
            mount,
            ui_label: Some(id.to_owned()),
            ..SocketDef::default()
        })
    }

    /// `<addon_section>_*` override for a child addon section.
    pub fn addon_override(&self, section: &str) -> Option<&AddonConflictOverride> {
        self.addon_overrides
            .iter()
            .find(|o| o.section.eq_ignore_ascii_case(section))
    }

    /// True when the addon is a scope by its parameters.
    pub fn is_scope(&self) -> bool {
        self.scope.as_ref().is_some_and(|s| s.is_scope())
    }
}

/// Parse `slot_<N>` into `N`.
fn parse_slot_index(id: &str) -> Option<u32> {
    let digits = id.strip_prefix("slot_")?;
    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    digits.parse::<u32>().ok()
}

/// Mount type definition (registry record of `MountTypeRegistry`).
#[derive(Clone, Debug, PartialEq)]
pub struct MountTypeDef {
    /// Mount id (registry key).
    pub id: MountTypeId,
    /// Human-readable name.
    pub name: String,
    /// Additional mount ids a socket of this mount accepts (a picatinny rail
    /// accepts weaver accessories). A mount always accepts itself.
    pub accepts: Vec<MountTypeId>,
    /// Numeric `slot_type` this mount maps to, when it has one.
    pub legacy_code: Option<u16>,
}

impl MountTypeDef {
    /// Mount that accepts only itself.
    pub fn new(id: &str, name: &str) -> Self {
        Self {
            id: id.to_owned(),
            name: name.to_owned(),
            accepts: Vec::new(),
            legacy_code: legacy_mount_code(id),
        }
    }

    /// Extend the list of accepted mounts.
    pub fn with_accepts<I, S>(mut self, accepts: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: AsRef<str>,
    {
        self.accepts = accepts
            .into_iter()
            .map(|s| s.as_ref().to_owned())
            .collect();
        self
    }

    /// True when a socket of this mount accepts an addon of `addon_mount`
    /// (always true for the same mount).
    pub fn accepts_mount(&self, addon_mount: &str) -> bool {
        self.id.eq_ignore_ascii_case(addon_mount)
            || self
                .accepts
                .iter()
                .any(|a| a.eq_ignore_ascii_case(addon_mount))
    }
}

/// Conflict group record (`ConflictGroupRegistry`), for diagnostics and UI.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ConflictGroupDef {
    /// Group id (registry key, lower-case).
    pub id: GroupId,
    /// Human-readable name.
    pub name: String,
    /// Optional description.
    pub description: Option<String>,
}

impl ConflictGroupDef {
    /// Group with `id` as its name.
    pub fn new(id: &str) -> Self {
        Self {
            id: id.to_owned(),
            name: id.to_owned(),
            description: None,
        }
    }
}

/// How an addon is drawn in the hands (`HudAttachRegistry` record, link to
/// the HUD profile of the brief §3.5).
#[derive(Clone, Debug, PartialEq)]
pub struct HudAttach {
    /// Addon section (registry key).
    pub section: SectionId,
    /// HUD visual (defaults to the attachment `visual`).
    pub visual: Option<AssetPath>,
    /// HUD visual for the right orientation.
    pub visual_right: Option<AssetPath>,
    /// Explicit HUD bone / socket override; `None` = use the socket transform.
    pub bone: Option<BoneName>,
    /// HUD-only scale (`<addon>_scale`).
    pub scale: f32,
    /// Bones hidden while the addon is drawn.
    pub hide_bones: Vec<BoneName>,
    /// Bones shown while the addon is drawn.
    pub show_bones: Vec<BoneName>,
    /// Use the right-orientation visual (`has_ort` + `Ort::Right`).
    pub use_ortho_visual: bool,
}

impl Default for HudAttach {
    fn default() -> Self {
        Self {
            section: String::new(),
            visual: None,
            visual_right: None,
            bone: None,
            scale: 1.0,
            hide_bones: Vec::new(),
            show_bones: Vec::new(),
            use_ortho_visual: false,
        }
    }
}

impl HudAttach {
    /// HUD record for `section` with scale `1.0`.
    pub fn new(section: &str) -> Self {
        Self {
            section: section.to_ascii_lowercase(),
            ..Self::default()
        }
    }
}

/// One default addon of a weapon (`SpawnDefaultAddons` data).
///
/// `path` is the key split by `.`: `[socket]` for a root default and
/// `[root_socket, addon, socket, addon, socket, ...]` for nested ones.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DefaultAddon {
    /// Key path (lower-case).
    pub path: Vec<String>,
    /// Default addon section.
    pub section: SectionId,
    /// Orientation (`section|left|right` suffix).
    pub ort: Ort,
}

impl DefaultAddon {
    /// Root default: `slot = section`.
    pub fn root(socket: &str, section: &str) -> Self {
        Self {
            path: vec![socket.to_ascii_lowercase()],
            section: section.to_ascii_lowercase(),
            ort: Ort::Left,
        }
    }

    /// Parse a default addon key/value pair. The key is a socket name
    /// (`slot_mag`) or a dotted path (`slot_cev_down.atch_x.slot_1`); the
    /// value is `<section>` or `<section>|left|right`.
    pub fn parse_key(key: &str, value: &str) -> Result<Self, String> {
        let value = value.trim();
        if value.is_empty() {
            return Err(format!("default addon `{key}` has an empty section"));
        }
        let mut parts = value.split('|');
        let section = parts.next().unwrap_or("").trim().to_ascii_lowercase();
        if section.is_empty() {
            return Err(format!("default addon `{key}` has an empty section"));
        }
        let ort = match parts.next() {
            Some(suffix) if !suffix.trim().is_empty() => Ort::from_suffix(suffix),
            _ => Ort::Left,
        };
        let path: Vec<String> = key
            .trim()
            .to_ascii_lowercase()
            .split('.')
            .map(|p| p.trim().to_owned())
            .filter(|p| !p.is_empty())
            .collect();
        if path.is_empty() || path.len() % 2 == 0 {
            return Err(format!(
                "default addon key `{key}` must be `socket` or `socket.addon.socket[...]`"
            ));
        }
        Ok(Self { path, section, ort })
    }

    /// Canonical key of the default (`a.b.c`).
    pub fn key(&self) -> String {
        self.path.join(".")
    }

    /// True for a root default (`slot = section`).
    pub fn is_root(&self) -> bool {
        self.path.len() == 1
    }

    /// Root socket of the path.
    pub fn root_socket(&self) -> &str {
        self.path.first().map(|s| s.as_str()).unwrap_or("")
    }
}

/// Raw `<slot>_*` override stored on the weapon for nested-socket lookups.
#[derive(Clone, Debug, PartialEq)]
pub struct SlotConflictEntry {
    /// Socket name the override is keyed by.
    pub socket: SocketId,
    /// The override.
    pub conflict: SlotConflict,
}

/// Per-weapon adjustment of one addon model (`<addon>_scale`, `<addon>_offset`).
#[derive(Clone, Debug, PartialEq)]
pub struct AddonAdjust {
    /// Addon section.
    pub section: SectionId,
    /// HUD-only scale.
    pub scale: Option<f32>,
    /// Offset relative to the socket anchor (HUD and world).
    pub offset: Option<[f32; 3]>,
    /// True when the section is in a whitelist of this weapon (the engine
    /// reads `<addon>_offset` only for whitelisted addons).
    pub offset_allowed: bool,
}

/// Sockets, defaults and legacy info of one weapon section
/// (`SocketDefRegistry` record).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct WeaponSockets {
    /// Weapon section (lower-case, registry key).
    pub section: SectionId,
    /// Root sockets in config order (numbered first, then named).
    pub sockets: Vec<SocketDef>,
    /// Default addons (`slot_X = section`, `slot_X.addon.slot_Y = section`).
    pub defaults: Vec<DefaultAddon>,
    /// Raw `<slot>_*` overrides (used for nested sockets whose container has
    /// no own override).
    pub slot_overrides: Vec<SlotConflictEntry>,
    /// `<addon>_*` overrides.
    pub addon_overrides: Vec<AddonConflictOverride>,
    /// `<addon>_scale` / `<addon>_offset` adjustments.
    pub addon_adjust: Vec<AddonAdjust>,
    /// `attachment_system_offset_on_world_model` (`x, y, z, kren`).
    pub world_offset: Option<[f32; 4]>,
    /// `parent_section` (slot-line source fallback).
    pub parent_section: Option<SectionId>,
    /// `use_attachment_system` flag.
    pub use_attachment_system: bool,
    /// Old-scheme keys.
    pub legacy_weapon: LegacyWeaponInfo,
}

impl WeaponSockets {
    /// Empty socket table for `section`.
    pub fn new(section: &str) -> Self {
        Self {
            section: section.to_ascii_lowercase(),
            ..Self::default()
        }
    }

    /// Root socket by id (case-insensitive).
    pub fn socket(&self, id: &str) -> Option<&SocketDef> {
        self.sockets.iter().find(|s| s.id.eq_ignore_ascii_case(id))
    }

    /// Mutable root socket by id.
    pub fn socket_mut(&mut self, id: &str) -> Option<&mut SocketDef> {
        self.sockets.iter_mut().find(|s| s.id.eq_ignore_ascii_case(id))
    }

    /// `<slot>_*` override by socket name.
    pub fn slot_override(&self, socket: &str) -> Option<&SlotConflict> {
        self.slot_overrides
            .iter()
            .find(|e| e.socket.eq_ignore_ascii_case(socket))
            .map(|e| &e.conflict)
    }

    /// `<addon>_*` override by addon section.
    pub fn addon_override(&self, section: &str) -> Option<&AddonConflictOverride> {
        self.addon_overrides
            .iter()
            .find(|o| o.section.eq_ignore_ascii_case(section))
    }

    /// Adjustment record of an addon section.
    pub fn add_adjust(&self, section: &str) -> Option<&AddonAdjust> {
        self.addon_adjust
            .iter()
            .find(|a| a.section.eq_ignore_ascii_case(section))
    }

    /// True when `section` is in the whitelist of any root socket.
    pub fn whitelisted(&self, section: &str) -> bool {
        self.sockets.iter().any(|s| {
            s.whitelist
                .as_ref()
                .is_some_and(|list| list.iter().any(|w| w.eq_ignore_ascii_case(section)))
        })
    }
}

/// When an [`AutoSlotPolicy`] applies to an addon.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PolicyMatch {
    /// The addon has the `scope_texture` key.
    HasScopeTexture,
    /// The addon kind equals this one.
    Kind(AddonKind),
    /// The addon section starts with this prefix (`plnk_`, `atch_`).
    SectionPrefix(String),
    /// Fallback: every addon.
    Any,
}

impl PolicyMatch {
    /// True when the policy applies to `addon`.
    pub fn matches(&self, addon: &AttachmentDef) -> bool {
        match self {
            PolicyMatch::HasScopeTexture => addon
                .scope
                .as_ref()
                .is_some_and(|s| s.has_scope_texture),
            PolicyMatch::Kind(kind) => &addon.kind == kind,
            PolicyMatch::SectionPrefix(prefix) => addon.section.starts_with(prefix.as_str()),
            PolicyMatch::Any => true,
        }
    }
}

/// One ordered step of an auto-slot policy (data form of the legacy
/// `DeterminateParentSlotForAddon` if-chain).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PolicyStep {
    /// Free root socket with this id.
    RootSocket(SocketId),
    /// Free nested socket `socket` of an installed container whose section
    /// starts with `section_prefix`.
    NestedSocketInPrefix {
        /// Nested socket id (`slot_1`).
        socket: SocketId,
        /// Container section prefix (`plnk_`, `atch_`).
        section_prefix: String,
    },
    /// Free nested socket with this id in any container.
    NestedSocket(SocketId),
    /// Occupied root socket with this id (replacement; needs
    /// `AttachOptions::allow_replace`).
    OccupiedRootSocket(SocketId),
    /// Occupied nested socket of a container with this section prefix.
    OccupiedNestedInPrefix {
        /// Nested socket id.
        socket: SocketId,
        /// Container section prefix.
        section_prefix: String,
    },
    /// Last free root socket in alphabetical order of the socket id.
    LastFreeRoot,
    /// Last free nested socket in alphabetical order of `(socket, path)`.
    LastFreeNested,
}

/// Data-driven auto-slot selection policy (`AutoSlotPolicyRegistry` entry).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AutoSlotPolicy {
    /// Policy id (`scope`, `lsa`, `plnk`, `default`).
    pub id: String,
    /// Addons the policy applies to.
    pub matches: PolicyMatch,
    /// Ordered selection steps; the first step that yields an attachable
    /// candidate wins.
    pub steps: Vec<PolicyStep>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn legacy_mount_mapping_roundtrips() {
        assert_eq!(legacy_mount_id(0), MOUNT_PICATINNY);
        assert_eq!(legacy_mount_id(1), MOUNT_WEAVER);
        assert_eq!(legacy_mount_id(2), MOUNT_DOVETAIL);
        assert_eq!(legacy_mount_id(3), MOUNT_G3);
        assert_eq!(legacy_mount_id(65534), MOUNT_UNUSED);
        assert_eq!(legacy_mount_id(65535), MOUNT_NONE);
        assert_eq!(legacy_mount_id(92), "legacy_92");
        assert_eq!(legacy_mount_code("legacy_92"), Some(92));
        assert_eq!(legacy_mount_code(MOUNT_PICATINNY), Some(0));
        assert_eq!(legacy_mount_code("custom"), None);
    }

    #[test]
    fn default_addon_keys_parse_and_reject() {
        let root = DefaultAddon::parse_key("slot_mag", "atch_ak_mag_30_1").unwrap();
        assert!(root.is_root());
        assert_eq!(root.root_socket(), "slot_mag");
        assert_eq!(root.ort, Ort::Left);
        let nested =
            DefaultAddon::parse_key("slot_cev_down.atch_x.slot_1", "plnk_1|right").unwrap();
        assert!(!nested.is_root());
        assert_eq!(nested.path.len(), 3);
        assert_eq!(nested.ort, Ort::Right);
        assert_eq!(nested.key(), "slot_cev_down.atch_x.slot_1");
        assert!(DefaultAddon::parse_key("slot_a.addon", "x").is_err());
        assert!(DefaultAddon::parse_key("slot_a", "  ").is_err());
    }

    #[test]
    fn nested_socket_resolution_prefers_explicit_type() {
        let mut def = AttachmentDef::new("atch_x");
        def.provides = vec![MOUNT_PICATINNY.to_owned()];
        def.sockets.push(SocketDef::new("slot_1", "legacy_149"));
        assert_eq!(def.socket_mount_for_bone("slot_1"), "legacy_149");
        assert_eq!(def.socket_mount_for_bone("slot_2"), MOUNT_PICATINNY);
        assert_eq!(def.resolve_nested_socket("slot_2").unwrap().mount, MOUNT_PICATINNY);
        assert!(def.resolve_nested_socket("slot_mag").is_none());
    }

    #[test]
    fn addon_kind_scope_like_matches_engine_rule() {
        assert!(AddonKind::parse("base_scope").is_scope_like());
        assert!(AddonKind::parse("colim_scope").is_scope_like());
        assert!(AddonKind::parse("lsa").is_scope_like());
        assert!(AddonKind::parse("gl").is_scope_like());
        assert!(!AddonKind::parse("attachment").is_scope_like());
        assert!(!AddonKind::parse("silencer").is_scope_like());
    }
}
