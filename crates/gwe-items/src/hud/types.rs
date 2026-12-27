//! HUD data model (plan 48, wave 2C-2): hand slots, the five hand states of
//! `hud_item_measures`, anchors `ancor_N`, hands / weapon HUD profiles and the
//! resolved rig bundle. Plain data only: no render, engine or UI references.

use crate::attachment::types::{AssetPath, BoneName, SectionId};

/// One of the two hand slots of the first-person HUD (`g_player_hud[2]`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum HudSlot {
    /// Right hand (`g_player_hud[0]`, anchor 0, `lead_gun`).
    Right,
    /// Left hand (`g_player_hud[1]`, anchor 1, `l_hand`).
    Left,
}

impl HudSlot {
    /// Number of hand slots.
    pub const COUNT: usize = 2;
    /// Both slots in engine order (right first).
    pub const ALL: [HudSlot; 2] = [HudSlot::Right, HudSlot::Left];

    /// Engine index (`0` right, `1` left).
    pub const fn index(self) -> usize {
        match self {
            HudSlot::Right => 0,
            HudSlot::Left => 1,
        }
    }

    /// Slot by engine index.
    pub const fn from_index(index: usize) -> Option<Self> {
        match index {
            0 => Some(HudSlot::Right),
            1 => Some(HudSlot::Left),
            _ => None,
        }
    }

    /// `"right"` / `"left"`.
    pub const fn as_str(self) -> &'static str {
        match self {
            HudSlot::Right => "right",
            HudSlot::Left => "left",
        }
    }

    /// Parse `right` / `left` (ASCII case-insensitive).
    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "right" | "r" | "r_hand" => Some(HudSlot::Right),
            "left" | "l" | "l_hand" => Some(HudSlot::Left),
            _ => None,
        }
    }

    /// The other slot.
    pub const fn other(self) -> Self {
        match self {
            HudSlot::Right => HudSlot::Left,
            HudSlot::Left => HudSlot::Right,
        }
    }
}

/// One of the five hand-offset states of `hud_item_measures`
/// (`m_hands_offset[2][5]` in `player_hud.h`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum HudHandState {
    /// Hip / normal pose (index 0, always zero in the engine).
    Normal,
    /// Aiming pose (`aim_hud_offset_pos/rot`).
    Aim,
    /// Underbarrel grenade launcher pose (`gl_hud_offset_pos/rot`).
    GrenadeLauncher,
    /// Aim correction (`aim_hud_correct_offset_pos/rot`).
    Correct,
    /// Alternative aim correction (`aim_hud_correct_alt_offset_pos/rot`).
    AltCorrect,
}

impl HudHandState {
    /// Number of hand states (`m_hands_offset[*][5]`).
    pub const COUNT: usize = 5;
    /// All states in engine index order.
    pub const ALL: [HudHandState; 5] = [
        HudHandState::Normal,
        HudHandState::Aim,
        HudHandState::GrenadeLauncher,
        HudHandState::Correct,
        HudHandState::AltCorrect,
    ];

    /// Engine index of the state.
    pub const fn index(self) -> usize {
        match self {
            HudHandState::Normal => 0,
            HudHandState::Aim => 1,
            HudHandState::GrenadeLauncher => 2,
            HudHandState::Correct => 3,
            HudHandState::AltCorrect => 4,
        }
    }

    /// State by engine index.
    pub const fn from_index(index: usize) -> Option<Self> {
        match index {
            0 => Some(HudHandState::Normal),
            1 => Some(HudHandState::Aim),
            2 => Some(HudHandState::GrenadeLauncher),
            3 => Some(HudHandState::Correct),
            4 => Some(HudHandState::AltCorrect),
            _ => None,
        }
    }

    /// Stable token of the state.
    pub const fn as_str(self) -> &'static str {
        match self {
            HudHandState::Normal => "normal",
            HudHandState::Aim => "aim",
            HudHandState::GrenadeLauncher => "grenade_launcher",
            HudHandState::Correct => "correct",
            HudHandState::AltCorrect => "alt_correct",
        }
    }

    /// Parse a state token (also `gl` for the grenade launcher pose).
    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "normal" | "idle" => Some(HudHandState::Normal),
            "aim" => Some(HudHandState::Aim),
            "gl" | "grenade_launcher" | "grenade" => Some(HudHandState::GrenadeLauncher),
            "correct" => Some(HudHandState::Correct),
            "alt_correct" | "correct_alt" => Some(HudHandState::AltCorrect),
            _ => None,
        }
    }

    /// Config key prefix of the `_pos` / `_rot` pairs; `None` for
    /// [`HudHandState::Normal`] (no keys in the engine).
    pub const fn key_prefix(self) -> Option<&'static str> {
        match self {
            HudHandState::Normal => None,
            HudHandState::Aim => Some("aim_hud_offset"),
            HudHandState::GrenadeLauncher => Some("gl_hud_offset"),
            HudHandState::Correct => Some("aim_hud_correct_offset"),
            HudHandState::AltCorrect => Some("aim_hud_correct_alt_offset"),
        }
    }
}

/// Raw HUD position + rotation pair (`pos`, `rot`) in config units: offsets
/// are metres / radians, `item_attach.rot` is degrees (`item_orientation`).
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct HudOffset {
    /// `x, y, z` offset.
    pub pos: [f32; 3],
    /// `H, P, B` rotation (config units).
    pub rot: [f32; 3],
}

impl HudOffset {
    /// Zero offset.
    pub const ZERO: Self = Self {
        pos: [0.0; 3],
        rot: [0.0; 3],
    };

    /// Build from position and rotation.
    pub const fn new(pos: [f32; 3], rot: [f32; 3]) -> Self {
        Self { pos, rot }
    }

    /// True when both position and rotation are zero.
    pub fn is_zero(&self) -> bool {
        self.pos.iter().all(|v| *v == 0.0) && self.rot.iter().all(|v| *v == 0.0)
    }
}

/// Anchor bone of a hands profile (`ancor_N = <bone>`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HudAnchor {
    /// Numeric suffix `N` of `ancor_N` (`0` right hand, `1` left hand).
    pub index: u32,
    /// Model bone name (lower-case).
    pub bone: BoneName,
}

impl HudAnchor {
    /// Anchor record.
    pub fn new(index: u32, bone: &str) -> Self {
        Self {
            index,
            bone: bone.to_ascii_lowercase(),
        }
    }
}

/// Parsed `hud_item_measures` of one HUD section.
///
/// Covers the engine struct fields: hand attach (`hands_position/orientation`),
/// item attach (`item_position/orientation`), the five hand states, fire /
/// shell points, extra GW offsets (`lean_*`, `lowered_*`, `base_*`,
/// `aim_hud_offset_alt_*`, `hands_position_reload`) and the `_16x9` variants.
#[derive(Clone, Debug, PartialEq)]
pub struct HudMeasures {
    /// `hands_position` / `hands_orientation`.
    pub hands_attach: HudOffset,
    /// `item_position` / `item_orientation`.
    pub item_attach: HudOffset,
    /// Five hand states, indexed by [`HudHandState::index`].
    pub hands: [HudOffset; HudHandState::COUNT],
    /// `aim_hud_offset_alt_pos/rot` (old-scheme weapon aim override).
    pub alt_aim_offset: Option<HudOffset>,
    /// `lean_hud_offset_pos/rot`.
    pub lean_offset: Option<HudOffset>,
    /// `lowered_hud_offset_pos/rot`.
    pub lowered_offset: Option<HudOffset>,
    /// `base_hud_offset_pos/rot` (rare).
    pub base_offset: Option<HudOffset>,
    /// `hands_position_reload` / `hands_orientation_reload` (rare).
    pub reload_hands_attach: Option<HudOffset>,
    /// `fire_bone`.
    pub fire_bone: Option<BoneName>,
    /// `fire_point`.
    pub fire_point: [f32; 3],
    /// `fire_bone2`.
    pub fire_bone2: Option<BoneName>,
    /// `fire_point2`.
    pub fire_point2: [f32; 3],
    /// `shell_bone`.
    pub shell_bone: Option<BoneName>,
    /// `shell_point`.
    pub shell_point: [f32; 3],
    /// `shell_dir`.
    pub shell_dir: Option<[f32; 3]>,
    /// `freelook_z_offset_mul`.
    pub freelook_z_offset_mul: Option<f32>,
    /// The `_16x9` variant was selected (`true` = widescreen keys).
    pub widescreen: bool,
    /// At least one `_16x9` key exists in the section.
    pub has_16x9: bool,
    /// Number of measure keys resolved for this section (own or inherited).
    pub key_count: usize,
}

impl Default for HudMeasures {
    fn default() -> Self {
        Self::new(false)
    }
}

impl HudMeasures {
    /// Zero measures for the requested screen mode.
    pub fn new(widescreen: bool) -> Self {
        Self {
            hands_attach: HudOffset::ZERO,
            item_attach: HudOffset::ZERO,
            hands: [HudOffset::ZERO; HudHandState::COUNT],
            alt_aim_offset: None,
            lean_offset: None,
            lowered_offset: None,
            base_offset: None,
            reload_hands_attach: None,
            fire_bone: None,
            fire_point: [0.0; 3],
            fire_bone2: None,
            fire_point2: [0.0; 3],
            shell_bone: None,
            shell_point: [0.0; 3],
            shell_dir: None,
            freelook_z_offset_mul: None,
            widescreen,
            has_16x9: false,
            key_count: 0,
        }
    }

    /// Offset pair of a hand state.
    pub fn hand_offset(&self, state: HudHandState) -> HudOffset {
        self.hands[state.index()]
    }

    /// Position of a hand state.
    pub fn hand_offset_pos(&self, state: HudHandState) -> [f32; 3] {
        self.hand_offset(state).pos
    }

    /// Rotation of a hand state.
    pub fn hand_offset_rot(&self, state: HudHandState) -> [f32; 3] {
        self.hand_offset(state).rot
    }

    /// True when the section declared `fire_bone`.
    pub fn has_fire_point(&self) -> bool {
        self.fire_bone.is_some()
    }

    /// True when the section declared `fire_bone2`.
    pub fn has_fire_point2(&self) -> bool {
        self.fire_bone2.is_some()
    }

    /// True when the section declared `shell_bone`.
    pub fn has_shell_point(&self) -> bool {
        self.shell_bone.is_some()
    }

    /// True when no measure key was present at all.
    pub fn is_empty(&self) -> bool {
        self.key_count == 0
    }
}

/// Kind of a HUD section profile.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum HudProfileKind {
    /// Hands profile (`[actor_hud*]`, `player_hud_section` target).
    Hands,
    /// Weapon / item HUD section (`hud = <section>`, `*_hud`, `hud_base`).
    Weapon,
    /// Any other HUD section (`hud_base` itself, generic).
    #[default]
    Generic,
}

impl HudProfileKind {
    /// `"hands"` / `"weapon"` / `"generic"`.
    pub const fn as_str(self) -> &'static str {
        match self {
            HudProfileKind::Hands => "hands",
            HudProfileKind::Weapon => "weapon",
            HudProfileKind::Generic => "generic",
        }
    }
}

/// Key of a paired hand and item clip in a weapon HUD profile.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(usize)]
pub enum HudAction {
    /// Hip-fire recoil.
    Shot,
    /// Aimed recoil.
    AimShot,
    /// Magazine change.
    Reload,
    /// Magazine change from empty.
    ReloadEmpty,
    /// Opening the action to reload.
    Open,
    /// Opening an empty weapon.
    OpenEmpty,
    /// Inserting a round.
    Insert,
    /// Inserting the first round into an empty weapon.
    InsertEmpty,
    /// Closing the action after reloading.
    Close,
    /// Closing after a reload that began empty.
    CloseEmpty,
    /// Clearing a misfire.
    ClearJam,
}

impl HudAction {
    /// Number of supported action aliases.
    pub const COUNT: usize = Self::ClearJam as usize + 1;
    /// Actions in alias table order.
    pub const ALL: [Self; Self::COUNT] = [
        Self::Shot, Self::AimShot, Self::Reload, Self::ReloadEmpty,
        Self::Open, Self::OpenEmpty, Self::Insert, Self::InsertEmpty,
        Self::Close, Self::CloseEmpty, Self::ClearJam,
    ];

    /// Short action name for runtime diagnostics.
    pub fn label(self) -> &'static str {
        match self {
            Self::Shot | Self::AimShot => "shot",
            Self::Reload | Self::ReloadEmpty => "reload",
            Self::Open | Self::OpenEmpty => "open",
            Self::Insert | Self::InsertEmpty => "insert",
            Self::Close | Self::CloseEmpty => "close",
            Self::ClearJam => "clear jam",
        }
    }
}

/// Separate hand and item motion names from a weapon HUD animation alias.
#[derive(Clone, Debug, PartialEq)]
pub struct HudActionMotion {
    pub hands: String,
    pub item: String,
    pub speed: f32,
}

/// Parsed HUD section: hands profile (`[actor_hud*]`) or weapon HUD section
/// (`[wpn_*_hud]:hud_base`).
#[derive(Clone, Debug, PartialEq)]
pub struct HudProfileDef {
    /// Section name (lower-case, registry key).
    pub section: SectionId,
    /// Hands / weapon / generic.
    pub kind: HudProfileKind,
    /// Primary HUD model: `visual` (hands) or `item_visual` (weapon); for a
    /// monolithic weapon HUD section (`visual` without `item_visual`).
    pub visual: Option<AssetPath>,
    /// Separate left-hand visual (`visual_left`), when declared.
    pub visual_left: Option<AssetPath>,
    /// Separate section for the left hand (`player_hud_section_left` /
    /// `left_hud_section`); `None` = the same hands model for both slots.
    pub left_section: Option<SectionId>,
    /// Weapon HUD section has `visual` and no `item_visual` (monolithic).
    pub monolithic: bool,
    /// Hands clip declared by the weapon HUD's idle alias.
    pub idle_motion: Option<String>,
    /// Hands clip declared by the weapon HUD's aim idle alias.
    pub aim_idle_motion: Option<String>,
    /// Moving hands clip and its configured playback scale.
    pub moving_motion: Option<(String, f32)>,
    /// Sprinting hands clip and its configured playback scale.
    pub sprint_motion: Option<(String, f32)>,
    /// Paired action aliases, indexed by the action key.
    pub action_motions: [Option<HudActionMotion>; HudAction::COUNT],
    /// Hands `position` (metres).
    pub position: Option<[f32; 3]>,
    /// Hands `orientation`.
    pub orientation: Option<[f32; 3]>,
    /// `ancor_N` bones sorted by `N`.
    pub anchors: Vec<HudAnchor>,
    /// Parsed measures; `None` when the section carries no measure keys.
    pub measures: Option<HudMeasures>,
    /// `attach_place_idx` (default `0`).
    pub attach_place_idx: u32,
    /// `zoom_hide_crosshair`.
    pub zoom_hide_crosshair: Option<bool>,
    /// `hud_fov` declared on the HUD section itself, when present.
    pub fov: Option<f32>,
    /// `hud_fov_addition_modifier` declared on the HUD section itself.
    pub fov_addition: Option<f32>,
    /// First base section (`hud_base`, `actor_hud`), when declared.
    pub base: Option<SectionId>,
}

impl HudProfileDef {
    /// Empty profile of `section`.
    pub fn new(section: &str, kind: HudProfileKind) -> Self {
        Self {
            section: section.to_ascii_lowercase(),
            kind,
            visual: None,
            visual_left: None,
            left_section: None,
            monolithic: false,
            idle_motion: None,
            aim_idle_motion: None,
            moving_motion: None,
            sprint_motion: None,
            action_motions: Default::default(),
            position: None,
            orientation: None,
            anchors: Vec::new(),
            measures: None,
            attach_place_idx: 0,
            zoom_hide_crosshair: None,
            fov: None,
            fov_addition: None,
            base: None,
        }
    }

    /// True for a hands profile.
    pub fn is_hands(&self) -> bool {
        self.kind == HudProfileKind::Hands
    }

    /// True for a weapon HUD section.
    pub fn is_weapon(&self) -> bool {
        self.kind == HudProfileKind::Weapon
    }

    /// Anchor bone with numeric index `index`.
    pub fn anchor(&self, index: u32) -> Option<&str> {
        self.anchors
            .iter()
            .find(|a| a.index == index)
            .map(|a| a.bone.as_str())
    }

    /// Anchor bone of a hand slot (`Right` → `ancor_0`, `Left` → `ancor_1`).
    pub fn anchor_for_slot(&self, slot: HudSlot) -> Option<&str> {
        self.anchor(slot.index() as u32)
    }

    /// Number of anchors.
    pub fn anchor_count(&self) -> usize {
        self.anchors.len()
    }

    /// Measures or zero measures for the profile's screen mode.
    pub fn measures_or_default(&self) -> HudMeasures {
        self.measures.clone().unwrap_or_default()
    }
}

/// Binding of an actor / outfit section to the hands sections of its slots
/// (`player_hud_section`, optional `player_hud_section_left`).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct HudHandsBinding {
    /// Actor / outfit section (registry key).
    pub section: SectionId,
    /// Hands section of the right hand (`player_hud_section`).
    pub right: Option<SectionId>,
    /// Hands section of the left hand (`player_hud_section_left`);
    /// `None` = the right section is used for both slots.
    pub left: Option<SectionId>,
}

impl HudHandsBinding {
    /// Empty binding for `section`.
    pub fn new(section: &str) -> Self {
        Self {
            section: section.to_ascii_lowercase(),
            right: None,
            left: None,
        }
    }

    /// Right-hand section or the same as the left one.
    pub fn right_or_same(&self) -> Option<&str> {
        self.right.as_deref().or(self.left.as_deref())
    }

    /// Left-hand section, falling back to the right one.
    pub fn left_or_same(&self) -> Option<&str> {
        self.left.as_deref().or(self.right.as_deref())
    }

    /// Hands section for `slot` (left falls back to the right section).
    pub fn section_for(&self, slot: HudSlot) -> Option<&str> {
        match slot {
            HudSlot::Right => self.right_or_same(),
            HudSlot::Left => self.left_or_same(),
        }
    }

    /// True when neither hand section is set.
    pub fn is_empty(&self) -> bool {
        self.right.is_none() && self.left.is_none()
    }
}

/// Resolved HUD rig profile of one weapon / item section: the HUD section
/// reference, model, measures, FOV keys, hands section and anchors.
#[derive(Clone, Debug, PartialEq)]
pub struct HudRigProfile {
    /// Weapon / item section (registry key).
    pub section: SectionId,
    /// Resolved HUD section (`hud` key or `<section>_hud` fallback).
    pub hud_section: Option<SectionId>,
    /// HUD model (`item_visual` / `visual` of the HUD section).
    pub visual: Option<AssetPath>,
    /// Separate left-hand visual, when declared on the HUD section.
    pub visual_left: Option<AssetPath>,
    /// Monolithic HUD section (`visual` without `item_visual`).
    pub monolithic: bool,
    /// Measures of the HUD section (zero measures when missing).
    pub measures: HudMeasures,
    /// `hud_fov` (per-weapon HUD FOV scale).
    pub fov: Option<f32>,
    /// `weapon_hud` (engine HUD FOV override).
    pub weapon_hud: Option<f32>,
    /// `hud_fov_addition_modifier`.
    pub fov_addition: Option<f32>,
    /// Hands section (`player_hud_section`), when declared on the item or
    /// attached through [`HudRigProfile::with_hands`].
    pub hands_section: Option<SectionId>,
    /// Anchors of the hands profile, when known.
    pub anchors: Vec<HudAnchor>,
    /// `attach_place_idx` of the HUD section (default `0`).
    pub attach_place_idx: u32,
    /// `zoom_hide_crosshair` of the HUD section.
    pub zoom_hide_crosshair: Option<bool>,
    /// `laser_status` flag of the weapon section.
    pub laser_status: bool,
}

impl HudRigProfile {
    /// Empty rig profile for `section`.
    pub fn new(section: &str) -> Self {
        Self {
            section: section.to_ascii_lowercase(),
            hud_section: None,
            visual: None,
            visual_left: None,
            monolithic: false,
            measures: HudMeasures::default(),
            fov: None,
            weapon_hud: None,
            fov_addition: None,
            hands_section: None,
            anchors: Vec::new(),
            attach_place_idx: 0,
            zoom_hide_crosshair: None,
            laser_status: false,
        }
    }

    /// Attach the hands profile: copies its section name and anchors (and the
    /// left-hand visual when the rig has none).
    pub fn with_hands(mut self, hands: &HudProfileDef) -> Self {
        self.hands_section = Some(hands.section.clone());
        self.anchors = hands.anchors.clone();
        if self.visual_left.is_none() {
            self.visual_left = hands.visual_left.clone();
        }
        self
    }

    /// Anchor bone with numeric index `index`.
    pub fn anchor(&self, index: u32) -> Option<&str> {
        self.anchors
            .iter()
            .find(|a| a.index == index)
            .map(|a| a.bone.as_str())
    }

    /// Anchor bone of a hand slot.
    pub fn anchor_for_slot(&self, slot: HudSlot) -> Option<&str> {
        self.anchor(slot.index() as u32)
    }

    /// Hand offset of a state.
    pub fn hand_offset(&self, state: HudHandState) -> HudOffset {
        self.measures.hand_offset(state)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn slots_and_states_map_to_engine_indices() {
        assert_eq!(HudSlot::Right.index(), 0);
        assert_eq!(HudSlot::Left.index(), 1);
        assert_eq!(HudSlot::from_index(0), Some(HudSlot::Right));
        assert_eq!(HudSlot::from_index(2), None);
        assert_eq!(HudSlot::parse("LEFT"), Some(HudSlot::Left));
        assert_eq!(HudSlot::Right.other(), HudSlot::Left);
        for state in HudHandState::ALL {
            assert_eq!(HudHandState::from_index(state.index()), Some(state));
            assert_eq!(HudHandState::parse(state.as_str()), Some(state));
        }
        assert_eq!(HudHandState::Aim.key_prefix(), Some("aim_hud_offset"));
        assert_eq!(HudHandState::GrenadeLauncher.key_prefix(), Some("gl_hud_offset"));
        assert_eq!(HudHandState::Correct.key_prefix(), Some("aim_hud_correct_offset"));
        assert_eq!(
            HudHandState::AltCorrect.key_prefix(),
            Some("aim_hud_correct_alt_offset")
        );
        assert_eq!(HudHandState::Normal.key_prefix(), None);
    }

    #[test]
    fn hands_binding_falls_back_to_the_right_section() {
        let mut binding = HudHandsBinding::new("Outfit_X");
        assert!(binding.is_empty());
        binding.right = Some("actor_hud_05".to_owned());
        assert_eq!(binding.section_for(HudSlot::Right), Some("actor_hud_05"));
        assert_eq!(binding.section_for(HudSlot::Left), Some("actor_hud_05"));
        binding.left = Some("actor_hud_left".to_owned());
        assert_eq!(binding.section_for(HudSlot::Left), Some("actor_hud_left"));
        assert_eq!(binding.section_for(HudSlot::Right), Some("actor_hud_05"));
    }

    #[test]
    fn anchors_resolve_by_slot() {
        let mut profile = HudProfileDef::new("actor_hud", HudProfileKind::Hands);
        profile.anchors = vec![HudAnchor::new(0, "Lead_Gun"), HudAnchor::new(1, "l_hand")];
        assert_eq!(profile.anchor_for_slot(HudSlot::Right), Some("lead_gun"));
        assert_eq!(profile.anchor_for_slot(HudSlot::Left), Some("l_hand"));
        assert_eq!(profile.anchor(2), None);
        assert_eq!(profile.anchor_count(), 2);
    }
}
