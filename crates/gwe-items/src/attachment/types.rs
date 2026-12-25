//! Attachment data model (plan 47 §2B, brief §3.4.3): ids, socket / mount /
//! addon definitions, scope and laser parameters, stat modifiers and the
//! per-weapon socket table. Plain data only — no engine, UI or render
//! dependencies; everything is `Clone + PartialEq` and deterministic.


/// Config section name of an addon (lower-case, e.g. `atch_ak_mag_30_1`).
pub type SectionId = String;
/// Id of an attachment definition (same as its [`SectionId`]).
pub type AttachmentId = SectionId;
/// Socket name (`slot_1`, `slot_mag`, `scope`, ...). An open string, not an
/// enum: new socket names are pure config data.
pub type SocketId = String;
/// Mount (attachment slot type) id, e.g. `picatinny`, `legacy_133`.
pub type MountTypeId = String;
/// Conflict group id (`groza_upper_handle_space`).
pub type GroupId = String;
/// Model bone name (`wpn_scope`, `addon_1`, `magazine`, ...).
pub type BoneName = String;
/// Localization string id (`st_addon_...`).
pub type TextId = String;
/// Visual model path relative to `meshes/`.
pub type AssetPath = String;
/// Animation suffix token (`mag_type`, `grip_type`).
pub type Sym = String;
/// Deterministic node id inside an [`crate::attachment::AttachmentTree`].
pub type AttachId = u32;

/// Built-in mount id of the numeric `slot_type = 0`.
pub const MOUNT_PICATINNY: &str = "picatinny";
/// Built-in mount id of the numeric `slot_type = 1`.
pub const MOUNT_WEAVER: &str = "weaver";
/// Built-in mount id of the numeric `slot_type = 2`.
pub const MOUNT_DOVETAIL: &str = "dovetail";
/// Built-in mount id of the numeric `slot_type = 3`.
pub const MOUNT_G3: &str = "g3";
/// Mount of an addon / nested socket without an explicit type (xray `eNone`,
/// numeric `65535`).
pub const MOUNT_NONE: &str = "none";
/// Mount of the numeric `slot_type = 65534` (`[unused_slot_type]`: "fits
/// nowhere").
pub const MOUNT_UNUSED: &str = "unused";
/// Mount of the old-scheme `scope` socket (`scopes` / `scope_status`).
pub const MOUNT_LEGACY_SCOPE: &str = "legacy_scope";
/// Mount of the old-scheme `silencer` socket (`silencer_name` / `WP_SILEN`).
pub const MOUNT_LEGACY_SILENCER: &str = "legacy_silencer";
/// Mount of the old-scheme `launcher` socket (`grenade_launcher_name`).
pub const MOUNT_LEGACY_LAUNCHER: &str = "legacy_launcher";
/// Numeric `slot_type` of `MOUNT_NONE` (`u16::MAX`).
pub const LEGACY_NONE_CODE: u16 = 65535;
/// Numeric `slot_type` of `MOUNT_UNUSED`.
pub const LEGACY_UNUSED_CODE: u16 = 65534;
/// Primary aim bone of a scope addon model.
pub const AIM_BONE: &str = "wpn_scope";
/// Secondary aim bone (second zoom mode) of a scope addon model.
pub const AIM_BONE_SECOND: &str = "wpn_scope_2";
/// Laser dot bone of an LЦУ / laser addon model.
pub const LASER_DOT_BONE: &str = "dot";
/// Bone of the weapon HUD model hidden while the weapon counts as scoped.
pub const WEAPON_SCOPE_BONE: &str = "wpn_scope";

/// Maps a legacy numeric `slot_type` to a mount id: `0..=3` to the built-in
/// rail ids, `65534`/`65535` to `unused`/`none`, everything else to
/// `legacy_<code>`.
pub fn legacy_mount_id(code: u16) -> MountTypeId {
    match code {
        0 => MOUNT_PICATINNY.to_owned(),
        1 => MOUNT_WEAVER.to_owned(),
        2 => MOUNT_DOVETAIL.to_owned(),
        3 => MOUNT_G3.to_owned(),
        LEGACY_UNUSED_CODE => MOUNT_UNUSED.to_owned(),
        LEGACY_NONE_CODE => MOUNT_NONE.to_owned(),
        other => format!("legacy_{other}"),
    }
}

/// Reverse of [`legacy_mount_id`] for the built-in ids and `legacy_<code>`
/// mount ids; `None` for registry-defined mounts without a numeric code.
pub fn legacy_mount_code(id: &str) -> Option<u16> {
    match id {
        MOUNT_PICATINNY => Some(0),
        MOUNT_WEAVER => Some(1),
        MOUNT_DOVETAIL => Some(2),
        MOUNT_G3 => Some(3),
        MOUNT_UNUSED => Some(LEGACY_UNUSED_CODE),
        MOUNT_NONE => Some(LEGACY_NONE_CODE),
        other => other.strip_prefix("legacy_")?.parse::<u16>().ok(),
    }
}

/// Position and rotation (`rot` = H, P, B in radians, as in the configs).
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Transform {
    /// `x, y, z` offset.
    pub pos: [f32; 3],
    /// `H, P, B` rotation in radians.
    pub rot: [f32; 3],
}

impl Transform {
    /// Zero transform.
    pub const ZERO: Self = Self {
        pos: [0.0; 3],
        rot: [0.0; 3],
    };

    /// Build from position and rotation.
    pub const fn new(pos: [f32; 3], rot: [f32; 3]) -> Self {
        Self { pos, rot }
    }

    /// True when every component is zero.
    pub fn is_zero(&self) -> bool {
        self.pos.iter().all(|v| *v == 0.0) && self.rot.iter().all(|v| *v == 0.0)
    }

    /// True when the position is zero (rotation may be non-zero).
    pub fn position_is_zero(&self) -> bool {
        self.pos.iter().all(|v| *v == 0.0)
    }
}

/// Left / right orientation of an addon with `has_ort`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Ort {
    /// Left orientation (default, the `visual` model).
    #[default]
    Left,
    /// Right orientation (`visual_right` model).
    Right,
}

impl Ort {
    /// `"left"` / `"right"`.
    pub fn as_str(&self) -> &'static str {
        match self {
            Ort::Left => "left",
            Ort::Right => "right",
        }
    }

    /// Legacy default-addon suffix: `left` → left, anything else → right (as
    /// the engine reads `section|left|right`).
    pub fn from_suffix(suffix: &str) -> Self {
        if suffix.trim().eq_ignore_ascii_case("left") {
            Ort::Left
        } else {
            Ort::Right
        }
    }

    /// True for [`Ort::Right`].
    pub fn is_right(&self) -> bool {
        matches!(self, Ort::Right)
    }
}

/// Conflict zone mode (`attachment_conflict_mode`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum ConflictMode {
    /// Conflicting addons are detached automatically (default).
    #[default]
    Detach,
    /// Attaching is denied while a conflicting addon is installed.
    Deny,
}

impl ConflictMode {
    /// Parse a config value: `deny` (case-insensitive) → `Deny`, empty or
    /// unknown → `Detach`.
    pub fn parse(raw: &str) -> Self {
        if raw.trim().eq_ignore_ascii_case("deny") {
            ConflictMode::Deny
        } else {
            ConflictMode::Detach
        }
    }

    /// `"detach"` / `"deny"`.
    pub fn as_str(&self) -> &'static str {
        match self {
            ConflictMode::Detach => "detach",
            ConflictMode::Deny => "deny",
        }
    }
}

/// Role of an addon (`addon_type`); open-ended via [`AddonKind::Other`].
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum AddonKind {
    /// Scope (default of the `[addon]` template).
    BaseScope,
    /// Collimator sight.
    ColimScope,
    /// Laser sight / tactical module (`lsa`).
    Lsa,
    /// Structural part: rail, adapter, handguard, magazine, grip.
    Attachment,
    /// Silencer of the new system.
    Silencer,
    /// Any other `addon_type` token (e.g. `gl`).
    Other(String),
}

impl AddonKind {
    /// Parse a config value (lower-cased; empty → [`AddonKind::BaseScope`]).
    pub fn parse(raw: &str) -> Self {
        match raw.trim().to_ascii_lowercase().as_str() {
            "" | "base_scope" => AddonKind::BaseScope,
            "colim_scope" => AddonKind::ColimScope,
            "lsa" => AddonKind::Lsa,
            "attachment" => AddonKind::Attachment,
            "silencer" => AddonKind::Silencer,
            other => AddonKind::Other(other.to_owned()),
        }
    }

    /// Config token of the kind.
    pub fn as_str(&self) -> &str {
        match self {
            AddonKind::BaseScope => "base_scope",
            AddonKind::ColimScope => "colim_scope",
            AddonKind::Lsa => "lsa",
            AddonKind::Attachment => "attachment",
            AddonKind::Silencer => "silencer",
            AddonKind::Other(token) => token.as_str(),
        }
    }

    /// True when the kind is neither `attachment` nor `silencer` — the engine
    /// rule that makes a weapon "scoped" when such an addon sits in a root
    /// socket with zero roll.
    pub fn is_scope_like(&self) -> bool {
        !matches!(self, AddonKind::Attachment | AddonKind::Silencer)
    }
}

/// Scope parameters of an addon (`scope_*`, `3d_*`, aim corrections).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ScopeParams {
    /// The `scope_texture` key is present (even `= none`) — the engine's
    /// "this addon is a scope" marker.
    pub has_scope_texture: bool,
    /// `scope_texture` value (texture name; `None` for `none`/empty).
    pub scope_texture: Option<String>,
    /// Aim bone on the addon model (default `wpn_scope`).
    pub aim_bone: Option<BoneName>,
    /// Second aim bone (second zoom mode, default `wpn_scope_2`).
    pub second_aim_bone: Option<BoneName>,
    /// Optional offset of the aim point relative to the aim bone.
    pub aim_point: Option<Transform>,
    /// `scope_zoom_factor`.
    pub zoom_factor: Option<f32>,
    /// `scope_zoom_factor_alt`.
    pub zoom_factor_alt: Option<f32>,
    /// `scope_zoom_steps`.
    pub zoom_steps: Option<u32>,
    /// `scope_dynamic_zoom`.
    pub zoom_dynamic: bool,
    /// `scope_nightvision`.
    pub nightvision: bool,
    /// `scope_alive_detector`.
    pub alive_detector: bool,
    /// `scope_inertion_factor`.
    pub inertion_factor: Option<f32>,
    /// `min_zoom_k`.
    pub min_zoom_k: Option<f32>,
    /// `scope_reticle_sfp`.
    pub reticle_sfp: Option<AssetPath>,
    /// `3d_fov`.
    pub fov_3d: Option<f32>,
    /// `3d_zoom_factor`.
    pub zoom_3d: Option<f32>,
    /// `scope_lense_fov`.
    pub lense_fov: Option<f32>,
    /// `aim_z_rot` (rotation of the aim chain around Z, radians).
    pub aim_z_rot: Option<f32>,
    /// `correct_offset` (HUD aim correction offset, data for the rig).
    pub correct_offset: Option<[f32; 3]>,
    /// `correct_rot` (HUD aim correction rotation, data for the rig).
    pub correct_rot: Option<[f32; 3]>,
}

impl ScopeParams {
    /// Scope parameters with the standard aim bones (`wpn_scope` /
    /// `wpn_scope_2`).
    pub fn with_aim_bones() -> Self {
        Self {
            aim_bone: Some(AIM_BONE.to_owned()),
            second_aim_bone: Some(AIM_BONE_SECOND.to_owned()),
            ..Self::default()
        }
    }

    /// True when the addon is a scope by its own parameters (scope texture or
    /// zoom-specific keys), independent of `addon_type`.
    pub fn is_scope(&self) -> bool {
        self.has_scope_texture
            || self.zoom_steps.is_some()
            || self.zoom_dynamic
            || self.nightvision
            || self.alive_detector
            || self.reticle_sfp.is_some()
    }
}

/// Laser sight parameters (`laser_*`, `dot` bone).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct LaserParams {
    /// Dot bone on the addon model (default `dot`).
    pub dot_bone: Option<BoneName>,
    /// Laser is active by default.
    pub enabled: bool,
    /// Dot color (RGB 0..1).
    pub color: Option<[f32; 3]>,
    /// Effective range in metres.
    pub range: Option<f32>,
    /// Draw the beam in addition to the dot.
    pub beam: bool,
}

impl LaserParams {
    /// Default laser: `dot` bone, enabled.
    pub fn dot() -> Self {
        Self {
            dot_bone: Some(LASER_DOT_BONE.to_owned()),
            enabled: true,
            ..Self::default()
        }
    }
}

/// Weapon stat an attachment can modify (data only, no combat integration
/// yet).
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum StatId {
    /// Bullet dispersion (`fire_dispersion_base`).
    Dispersion,
    /// Camera recoil (`cam_dispersion*`).
    Recoil,
    /// Zoom factor (`scope_zoom_factor`).
    ZoomFactor,
    /// Zoom inertia (`scope_inertion_factor`).
    ZoomInertion,
    /// Magazine capacity (`ammo_mag_size`).
    MagSize,
    /// Weight (`inv_weight`).
    Weight,
    /// Reload speed multiplier.
    ReloadSpeed,
    /// Silencer flag (`0..1`).
    Silence,
    /// Aim (ADS) speed multiplier.
    AimSpeed,
    /// Laser dot range.
    LaserRange,
    /// Hit power multiplier.
    HitPower,
    /// Bullet speed multiplier.
    BulletSpeed,
    /// Fire distance multiplier.
    FireDistance,
    /// Any other stat token.
    Other(String),
}

impl StatId {
    /// Parse a stat token (`dispersion`, `recoil`, `zoom_factor`, ...).
    pub fn parse(raw: &str) -> Self {
        match raw.trim().to_ascii_lowercase().as_str() {
            "dispersion" => StatId::Dispersion,
            "recoil" => StatId::Recoil,
            "zoom_factor" | "zoom" => StatId::ZoomFactor,
            "zoom_inertion" | "inertion" => StatId::ZoomInertion,
            "mag_size" => StatId::MagSize,
            "weight" => StatId::Weight,
            "reload_speed" | "reload" => StatId::ReloadSpeed,
            "silence" => StatId::Silence,
            "aim_speed" => StatId::AimSpeed,
            "laser_range" => StatId::LaserRange,
            "hit_power" => StatId::HitPower,
            "bullet_speed" => StatId::BulletSpeed,
            "fire_distance" => StatId::FireDistance,
            other => StatId::Other(other.to_owned()),
        }
    }

    /// Token of the stat.
    pub fn as_str(&self) -> &str {
        match self {
            StatId::Dispersion => "dispersion",
            StatId::Recoil => "recoil",
            StatId::ZoomFactor => "zoom_factor",
            StatId::ZoomInertion => "zoom_inertion",
            StatId::MagSize => "mag_size",
            StatId::Weight => "weight",
            StatId::ReloadSpeed => "reload_speed",
            StatId::Silence => "silence",
            StatId::AimSpeed => "aim_speed",
            StatId::LaserRange => "laser_range",
            StatId::HitPower => "hit_power",
            StatId::BulletSpeed => "bullet_speed",
            StatId::FireDistance => "fire_distance",
            StatId::Other(token) => token.as_str(),
        }
    }
}

/// How a [`StatModifier`] combines with the base value.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ModOp {
    /// Add to the base value.
    Add,
    /// Multiply the base value.
    Mul,
    /// Replace the base value.
    Set,
}

impl ModOp {
    /// `"add"` / `"mul"` / `"set"`.
    pub fn as_str(&self) -> &'static str {
        match self {
            ModOp::Add => "add",
            ModOp::Mul => "mul",
            ModOp::Set => "set",
        }
    }

    /// Parse an op token (unknown → `Add`).
    pub fn parse(raw: &str) -> Self {
        match raw.trim().to_ascii_lowercase().as_str() {
            "mul" | "multiply" => ModOp::Mul,
            "set" | "replace" => ModOp::Set,
            _ => ModOp::Add,
        }
    }
}

/// One stat effect of an attachment (data only).
#[derive(Clone, Debug, PartialEq)]
pub struct StatModifier {
    /// Stat affected.
    pub stat: StatId,
    /// Combination op.
    pub op: ModOp,
    /// Value.
    pub value: f32,
}

impl StatModifier {
    /// Additive modifier.
    pub fn add(stat: StatId, value: f32) -> Self {
        Self {
            stat,
            op: ModOp::Add,
            value,
        }
    }

    /// Multiplicative modifier.
    pub fn mul(stat: StatId, value: f32) -> Self {
        Self {
            stat,
            op: ModOp::Mul,
            value,
        }
    }

    /// Absolute modifier.
    pub fn set(stat: StatId, value: f32) -> Self {
        Self {
            stat,
            op: ModOp::Set,
            value,
        }
    }
}

/// Second copy of a socket bound to a second model bone (`_offset_2`, used by
/// the two-magazine reload animations).
#[derive(Clone, Debug, PartialEq)]
pub struct SecondBone {
    /// Second bone name (`magazine2`).
    pub bone: BoneName,
    /// Transform of the second copy relative to that bone.
    pub offset: Transform,
}

/// Slot-level conflict override (`<slot>_occupy_groups`, `<slot>_conflict_groups`,
/// `<slot>_conflict_mode`); `None` means "not overridden" and keeps looking
/// down the chain, `Some(vec![])` is an explicit empty override.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct SlotConflict {
    /// `<slot>_occupy_groups`.
    pub occupy_groups: Option<Vec<GroupId>>,
    /// `<slot>_conflict_groups`.
    pub conflict_groups: Option<Vec<GroupId>>,
    /// `<slot>_conflict_mode`.
    pub conflict_mode: Option<ConflictMode>,
}

impl SlotConflict {
    /// True when none of the three fields is overridden.
    pub fn is_empty(&self) -> bool {
        self.occupy_groups.is_none() && self.conflict_groups.is_none() && self.conflict_mode.is_none()
    }
}

/// One socket of a weapon or of a container addon.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct SocketDef {
    /// Socket name (`slot_1`, `slot_mag`, `scope`, ...).
    pub id: SocketId,
    /// Mount type the socket provides.
    pub mount: MountTypeId,
    /// Position + HPB on the HUD model (offset over `bone` when bound).
    pub hud: Transform,
    /// Separate transform for the world model (`_world`).
    pub world: Option<Transform>,
    /// Bone the socket is bound to (the transform is an offset over it).
    pub bone: Option<BoneName>,
    /// Second copy bound to a second bone (`_offset_2`).
    pub second_bone: Option<SecondBone>,
    /// Whitelist of allowed addon sections; `None` = open for any addon of a
    /// compatible mount.
    pub whitelist: Option<Vec<SectionId>>,
    /// Required socket (`dont_detachable_slots`): cannot be left empty.
    pub required: bool,
    /// UI label id (`slot_1`, `slot_mag`, ...).
    pub ui_label: Option<TextId>,
    /// Slot-level conflict overrides.
    pub conflict: SlotConflict,
}

impl SocketDef {
    /// Socket with a mount and zero transform.
    pub fn new(id: &str, mount: &str) -> Self {
        Self {
            id: id.to_owned(),
            mount: mount.to_owned(),
            ui_label: Some(id.to_owned()),
            ..Self::default()
        }
    }

    /// Socket with an explicit HUD transform.
    pub fn with_hud(mut self, hud: Transform) -> Self {
        self.hud = hud;
        self
    }

    /// Socket bound to a model bone (zero offset transform).
    pub fn bone_bound(id: &str, mount: &str, bone: &str) -> Self {
        Self {
            id: id.to_owned(),
            mount: mount.to_owned(),
            bone: Some(bone.to_owned()),
            ui_label: Some(id.to_owned()),
            ..Self::default()
        }
    }

    /// True when the socket accepts `section`: an empty or missing whitelist
    /// accepts everything, otherwise the section must be listed
    /// (ASCII case-insensitive).
    pub fn allows(&self, section: &str) -> bool {
        match &self.whitelist {
            None => true,
            Some(list) if list.is_empty() => true,
            Some(list) => list.iter().any(|s| s.eq_ignore_ascii_case(section)),
        }
    }
}

/// Type of a nested socket declared in an addon section (`slot_<N> = <type>`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NestedMount {
    /// Numeric socket index (`slot_<index>`).
    pub index: u32,
    /// Socket name (`slot_<index>`).
    pub socket: SocketId,
    /// Mount type of that nested socket.
    pub mount: MountTypeId,
}

/// `<addon_section>_occupy_groups` / `_conflict_groups` / `_conflict_mode`
/// override placed in a weapon or container section.
#[derive(Clone, Debug, PartialEq)]
pub struct AddonConflictOverride {
    /// Addon section the override applies to (lower-case).
    pub section: SectionId,
    /// Override of `occupy_groups`.
    pub occupy_groups: Option<Vec<GroupId>>,
    /// Override of `conflict_groups`.
    pub conflict_groups: Option<Vec<GroupId>>,
    /// Override of `conflict_mode`.
    pub conflict_mode: Option<ConflictMode>,
}

/// Where an [`AttachmentDef`] came from.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum LegacySource {
    /// Origin unknown (constructed manually).
    #[default]
    Unknown,
    /// Section inherits `[addon]` (the new attachment system).
    AttachmentSystem,
    /// Old-scheme section (`WP_SCOPE`, `WP_SILEN`, `WP_GLAUN`).
    OldScheme,
    /// Registered by an addon through the registry API.
    Registered,
}

/// Legacy GW / xray field mapping kept next to a parsed definition.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct LegacyMapping {
    /// Where the definition came from.
    pub source: LegacySource,
    /// Raw numeric `slot_type` after the engine's `u16` truncation.
    pub raw_slot_type: Option<u16>,
    /// Raw numeric `provided_slot_type` (truncated to `u16`).
    pub raw_provided_slot_type: Option<u16>,
    /// Raw numeric `slot_<N>` nested socket types.
    pub raw_nested: Vec<(u32, u16)>,
    /// True when a raw `slot_type` exceeded `65535` and was truncated (xray
    /// turns `99999` into `34463`).
    pub raw_slot_type_truncated: bool,
    /// Base sections the config section inherited (`addon`,
    /// `picatinny_slot_type`, ...).
    pub inherited: Vec<String>,
}

/// Old-scheme weapon keys (`scopes`, `silencer_name`, `*_status`, icon
/// offsets) kept for the legacy adapter and for the price rule.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct LegacyWeaponInfo {
    /// `scopes` section (usually `wpn_addon_scope`).
    pub scopes: Option<SectionId>,
    /// `scope_status` (`0` none, `1` built-in, `2` attachable).
    pub scope_status: Option<i32>,
    /// `silencer_name`.
    pub silencer_name: Option<SectionId>,
    /// `silencer_status`.
    pub silencer_status: Option<i32>,
    /// `grenade_launcher_name`.
    pub grenade_launcher_name: Option<SectionId>,
    /// `grenade_launcher_status`.
    pub grenade_launcher_status: Option<i32>,
    /// `addon_flags` tokens (`scope`, `silencer`, `grenade_launcher`).
    pub addon_flags: Vec<String>,
    /// `scope_x`, `scope_y` inventory icon offset.
    pub scope_icon: Option<[i32; 2]>,
    /// `silencer_x`, `silencer_y`.
    pub silencer_icon: Option<[i32; 2]>,
    /// `grenade_launcher_x`, `grenade_launcher_y`.
    pub launcher_icon: Option<[i32; 2]>,
    /// `laser_status`.
    pub laser_status: bool,
}

