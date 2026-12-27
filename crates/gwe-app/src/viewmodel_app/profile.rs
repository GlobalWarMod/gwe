//! HUD profile / hand-slot resolution for the app (plan 48, wave 2C-2).
//!
//! Turns the typed HUD data of `gwe-items::hud` (the real `gamedata/configs`
//! parser: `player_hud_section` / `player_hud_section_left`, hands bindings
//! `outfit -> hands section`, `ancor_N`, `hud_item_measures`, `hud_fov`,
//! `hud = <section>` weapon HUD links, `_16x9` variants) into a small resolved
//! profile for the **right** and **left** hand slots of the first-person HUD.
//!
//! Nothing here is loaded unless the app is given a HUD flag (`--hud-suit` /
//! `--hud-profile`, `--hud-item`, `--hud-item-left`): without them
//! [`super::ViewModelApp::from_cli_with_laser`] and
//! [`super::OffhandApp::from_cli`] never touch the config tree, so the default
//! frame stays zero-cost. The registries are parsed **once** per process; a
//! parse panic or a missing root degrades to empty registries with a logged
//! warning (never a panic) and the rigs fall back to the built-in constants.
//!
//! # What is applied to the rig (basic profile)
//!
//! * `hands_attach` (`hands_position` / `hands_orientation`) and `item_attach`
//!   (`item_position` / `item_orientation`) of the resolved `hud_item_measures`
//!   section (the `_16x9` variant on 16:9 — the parser default): the positions
//!   are added to the slot's base camera-local offset with the X-Ray camera
//!   axes mapped to ours (`+X` right, `+Y` up, `+Z` forward → `-Z` forward),
//!   the rotations are added to the base HPB rotation (both
//!   `hands_orientation` and `item_orientation` are degrees in the X-Ray
//!   configs — `r_sign` applies `deg2rad` in the engine; the parser stores
//!   the raw config values);
//! * detector / device HUD models (`dynamics/devices/**`) use the detector
//!   base rotation (heading `0`, they are authored facing the player) via
//!   [`rig_local_for_detector`];
//! * `hud_fov` (or `weapon_hud`): the camera-local offset is divided by the
//!   clamped FOV scale (`0.25..=4.0`), which emulates a narrower/wider HUD
//!   camera by moving the rig along the view ray (the renderer keeps one world
//!   projection for every layer — no per-layer projection matrix);
//! * the left slot mirrors the X delta and the heading/bank deltas of its own
//!   profile; without a left item profile it uses the mirrored base constants.
//!
//! # What is resolved but deferred (not applied to the transform)
//!
//! * `ancor_0` / `ancor_1` (`lead_gun` / `l_hand`) anchor bones: resolved and
//!   reported (checked against the model skeleton by the caller), but the
//!   model root is not re-parented to the anchor bone — the full anchor
//!   kinematics of `player_hud` is out of scope for wave 2C-2;
//! * the five hand states (`aim` / `gl` / `correct` / `alt_correct`): parsed
//!   and stored in the profile, but only the hip (`Normal`) placement is
//!   applied — aim centring stays the `gwe-viewmodel` solver
//!   (`wpn_scope` / `dot`), which is pose- and rig-agnostic;
//! * `lean_*`, `lowered_*`, `base_*`, `reload_hands_attach`, `fov_addition`,
//!   `fire_bone` / `shell_bone` and the `HudRigState` addon list: stored in
//!   the profile / rig state, not rendered yet.

use std::path::Path;
use std::panic::AssertUnwindSafe;

use glam::{Mat4, Vec3};
use gwe_items::hud::{
    HudAnchor, HudCounts, HudHandState, HudMeasures, HudOffset, HudRegistries, HudRigState, HudSlot, ParsedHud,
};
use gwe_viewmodel::hpb_to_quat;

use super::{
    validate_model_path, RIG_OFFSET, RIG_OFFSET_LEFT, RIG_ROTATION_HPB_DEG,
    RIG_ROTATION_HPB_DEG_LEFT,
};

/// Fallback hands section when no suit / actor section resolves one
/// (`[actor] player_hud_section = actor_hud` in the stock configs).
pub const DEFAULT_HANDS_SECTION: &str = "actor_hud";

/// Lower clamp of the `hud_fov` scale (a narrower HUD FOV than 0.25 is not
/// meaningful and would put the model inside the near plane).
pub const MIN_FOV_SCALE: f32 = 0.25;
/// Upper clamp of the `hud_fov` scale.
pub const MAX_FOV_SCALE: f32 = 4.0;

/// Maximum accepted section-name length (config section names are short).
pub const MAX_SECTION_NAME_LEN: usize = 128;

/// Validates a HUD / actor / outfit config section name (`--hud-suit`,
/// `--hud-item`, `--hud-item-left`): non-empty, no whitespace or control
/// characters, only `[A-Za-z0-9_.-]`, at most [`MAX_SECTION_NAME_LEN`] bytes.
/// The value is trimmed; the case is preserved (registry lookups are ASCII
/// case-insensitive).
pub fn validate_section_name(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("empty section name".to_string());
    }
    if trimmed.len() > MAX_SECTION_NAME_LEN {
        return Err(format!(
            "'{raw}': section name is longer than {MAX_SECTION_NAME_LEN} bytes"
        ));
    }
    if trimmed.starts_with('.') || trimmed.ends_with('.') || trimmed.contains("..") {
        return Err(format!(
            "'{raw}': section name must not start/end with '.' or contain '..'"
        ));
    }
    if let Some(bad) = trimmed
        .chars()
        .find(|c| !(c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.')))
    {
        return Err(format!(
            "'{raw}': invalid character '{bad}' in a section name (expected [A-Za-z0-9_.-])"
        ));
    }
    Ok(trimmed.to_string())
}

/// Normalises a HUD model path from the configs (`visual` of a hands profile
/// or `item_visual` / `visual` of a weapon HUD section) into a validated path
/// relative to `gamedata/meshes`. X-Ray omits the `.ogf` extension on hands
/// visuals (`dynamics\weapons\wpn_hand\wpn_hand_01`), so it is appended when
/// missing.
pub fn normalize_hud_visual(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim().trim_matches('"').trim();
    if trimmed.is_empty() {
        return Err("empty HUD model path".to_string());
    }
    let with_ext = if trimmed.to_ascii_lowercase().ends_with(".ogf") {
        trimmed.to_string()
    } else {
        format!("{trimmed}.ogf")
    };
    validate_model_path(&with_ext)
}

/// CLI request of [`HudProfiles::from_configs`]: which actor / outfit section
/// and which weapon / item sections the user asked for.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct HudProfileRequest<'a> {
    /// `--hud-suit <outfit/actor section>` (also `--hud-profile`); `None` =
    /// [`DEFAULT_HANDS_SECTION`].
    pub suit: Option<&'a str>,
    /// `--hud-item <weapon section>` for the right slot.
    pub right_item: Option<&'a str>,
    /// `--hud-item-left <weapon section>` for the left / offhand slot.
    pub left_item: Option<&'a str>,
}

/// Resolved HUD profile of one hand slot (right or left).
#[derive(Clone, Debug, PartialEq)]
pub struct SlotProfile {
    /// Which slot this profile belongs to.
    pub slot: HudSlot,
    /// Hands profile section (`player_hud_section`, e.g. `actor_hud`).
    pub hands_section: Option<String>,
    /// Weapon / item section requested for this slot (`--hud-item*`).
    pub item_section: Option<String>,
    /// Resolved weapon HUD section (`hud = <section>` / `<section>_hud`).
    pub hud_section: Option<String>,
    /// Validated HUD model path relative to `gamedata/meshes` (hands visual or
    /// `item_visual`), when the configs name one.
    pub visual: Option<String>,
    /// Parsed `hud_item_measures` of the slot (hands profile or weapon HUD
    /// section), when the section carries measure keys.
    pub measures: Option<HudMeasures>,
    /// `hud_fov` / `weapon_hud` scale of the slot, when declared.
    pub fov: Option<f32>,
    /// `hud_fov_addition_modifier` (resolved, not applied yet).
    pub fov_addition: Option<f32>,
    /// Anchor bones (`ancor_N`) of the hands profile (resolved, not applied to
    /// the transform yet).
    pub anchors: Vec<HudAnchor>,
    /// Human-readable source note for the load report.
    pub source: String,
}

impl SlotProfile {
    /// Anchor bone of `slot` (`ancor_0` / `ancor_1`), when declared.
    pub fn anchor_for_slot(&self, slot: HudSlot) -> Option<&str> {
        self.anchors
            .iter()
            .find(|a| a.index == slot.index() as u32)
            .map(|a| a.bone.as_str())
    }

    /// Hand offset of a state (`HudHandState`), zero when no measures.
    #[allow(dead_code)]
    pub fn hand_offset(&self, state: HudHandState) -> HudOffset {
        self.measures
            .as_ref()
            .map(|m| m.hand_offset(state))
            .unwrap_or(HudOffset::ZERO)
    }

    /// `true` when the slot has measures that can move the rig.
    pub fn has_measures(&self) -> bool {
        self.measures
            .as_ref()
            .is_some_and(|m| !m.hands_attach.is_zero() || !m.item_attach.is_zero())
    }
}

/// Assets and attachment data for the weapon's separate hands model.
#[derive(Clone, Debug)]
pub(crate) struct GripProfile {
    pub weapon_visual: String,
    pub hands_visual: String,
    pub idle_motion: String,
    pub aim_idle_motion: Option<String>,
    pub moving_motion: Option<(String, f32)>,
    pub sprint_motion: Option<(String, f32)>,
    pub action_motions: [Option<gwe_items::hud::HudActionMotion>; gwe_items::hud::HudAction::COUNT],
    pub anchor: String,
    pub item_attach: HudOffset,
}

/// Resolved HUD profiles of both hand slots plus the runtime slot state.
#[derive(Clone, Debug)]
pub struct HudProfiles {
    /// Registry counters (`HudRegistries::counts`).
    #[allow(dead_code)]
    pub counts: HudCounts,
    /// Right-hand slot profile.
    pub right: Option<SlotProfile>,
    /// Left-hand slot profile.
    pub left: Option<SlotProfile>,
    pub(crate) grip: Option<GripProfile>,
    pub(crate) left_grip: Option<GripProfile>,
    /// Two-slot runtime state (`HudRigState`): the active item of each slot
    /// (H2 hook — no reload / combat logic).
    #[allow(dead_code)]
    pub rig_state: HudRigState,
    /// Load report lines (printed once at start-up).
    pub report: Vec<String>,
}

/// X-Ray selects widescreen measures above 4:3 with a small tolerance.
pub(crate) fn widescreen_hud(width: u32, height: u32) -> bool {
    width as f32 / height.max(1) as f32 > 4.0 / 3.0 + 0.01
}

impl HudProfiles {
    /// Parses the HUD configs under `root` (`<game>` with `gamedata/` or the
    /// `gamedata/` directory itself) and resolves both hand slots. Never
    /// fails: a missing root yields empty registries, a parser panic is caught
    /// and logged, and unresolved sections fall back to the default hands
    /// profile (`actor_hud`) and then to the built-in rig constants.
    #[cfg(test)]
    pub fn from_configs(root: &Path, req: &HudProfileRequest<'_>) -> Self {
        Self::from_configs_with_screen_mode(root, req, true)
    }

    pub(crate) fn from_configs_with_screen_mode(
        root: &Path,
        req: &HudProfileRequest<'_>,
        widescreen: bool,
    ) -> Self {
        let mut report = vec![format!(
            "hud profile format: {}",
            if widescreen { "widescreen" } else { "standard" },
        )];
        let parsed = std::panic::catch_unwind(AssertUnwindSafe(|| {
            HudRegistries::from_parsed(&ParsedHud::load_with_screen_mode(root, widescreen))
        }));
        let regs = match parsed {
            Ok(regs) => regs,
            Err(_) => {
                let line = format!(
                    "hud profiles: parsing the configs under '{}' panicked — continuing without profiles",
                    root.display()
                );
                log::warn!("{line}");
                report.push(line);
                HudRegistries::empty()
            }
        };
        let counts = regs.counts();
        report.push(format!(
            "hud profiles: configs '{}' -> {} hands profiles, {} hands bindings, {} weapon HUD profiles, {} rigs, {} lasers ({} anchors, {} measures, {} with _16x9)",
            root.display(),
            counts.slot_profiles,
            counts.hands_bindings,
            counts.hud_profiles,
            counts.rigs,
            counts.lasers,
            counts.anchors,
            counts.measures,
            counts.wide_16x9
        ));
        let diagnostics = regs.validate();
        for diag in diagnostics.iter().take(8) {
            log::warn!("hud profiles: {diag}");
            report.push(format!("  hud config warning: {diag}"));
        }
        if diagnostics.len() > 8 {
            report.push(format!(
                "  ... {} more HUD config diagnostics (logged)",
                diagnostics.len() - 8
            ));
        }
        let suit = req
            .suit
            .map(|s| s.trim().to_ascii_lowercase())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| DEFAULT_HANDS_SECTION.to_string());
        let mut rig_state = HudRigState::new();
        let right = resolve_slot(&regs, HudSlot::Right, &suit, req.right_item, &mut report);
        let left = resolve_slot(&regs, HudSlot::Left, &suit, req.left_item, &mut report);
        for (slot, profile) in [(HudSlot::Right, right.as_ref()), (HudSlot::Left, left.as_ref())] {
            let Some(profile) = profile else {
                continue;
            };
            let Some(section) = profile.item_section.as_deref() else {
                continue;
            };
            if let Some(item) = regs.resolve_item(section) {
                rig_state.set(slot, item);
            }
        }
        report.push(format!(
            "hud slots: {} active item slot(s) in HudRigState (right: {}, left: {})",
            rig_state.active_slots(),
            rig_state.right().item_section().unwrap_or("-"),
            rig_state.left().item_section().unwrap_or("-")
        ));
        for (slot, profile) in [(HudSlot::Right, right.as_ref()), (HudSlot::Left, left.as_ref())] {
            match profile {
                Some(p) => {
                    let line = format!(
                        "hud slot '{}': hands [{}], item [{}], HUD section [{}], visual [{}], measures {}, hud_fov {}, anchors [{}] ({})",
                        slot.as_str(),
                        p.hands_section.as_deref().unwrap_or("-"),
                        p.item_section.as_deref().unwrap_or("-"),
                        p.hud_section.as_deref().unwrap_or("-"),
                        p.visual.as_deref().unwrap_or("-"),
                        if p.has_measures() { "applied" } else { "none" },
                        p.fov.map(|f| format!("{f:.3}")).unwrap_or_else(|| "-".to_string()),
                        p.anchors
                            .iter()
                            .map(|a| format!("{}={}", a.index, a.bone))
                            .collect::<Vec<_>>()
                            .join(", "),
                        p.source
                    );
                    report.push(line);
                }
                None => report.push(format!(
                    "hud slot '{}': no profile resolved — built-in rig constants",
                    slot.as_str()
                )),
            }
        }
        let grip = right.as_ref().and_then(|slot| resolve_grip(&regs, slot));
        let left_grip = left.as_ref().and_then(|slot| resolve_grip(&regs, slot));
        Self {
            counts,
            right,
            left,
            grip,
            left_grip,
            rig_state,
            report,
        }
    }

    /// Camera-local rig transform of `slot` (right: [`hud_rig_local`], left:
    /// [`hud_rig_local_left`], adjusted by the slot profile).
    pub fn rig_local(&self, slot: HudSlot) -> Mat4 {
        let profile = match slot {
            HudSlot::Right => self.right.as_ref(),
            HudSlot::Left => self.left.as_ref(),
        };
        rig_local_for_slot(slot, profile)
    }

    /// Resolved right-hand HUD model path, when the configs name one.
    pub fn right_visual(&self) -> Option<&str> {
        self.right.as_ref().and_then(|p| p.visual.as_deref())
    }

    /// Resolved left-hand HUD model path, when the configs name one.
    pub fn left_visual(&self) -> Option<&str> {
        self.left.as_ref().and_then(|p| p.visual.as_deref())
    }
}

fn resolve_grip(regs: &HudRegistries, slot: &SlotProfile) -> Option<GripProfile> {
    let item = regs.profile(slot.hud_section.as_deref()?)?;
    let hands = regs.hands_profile(slot.hands_section.as_deref()?)?;
    if item.monolithic {
        return None;
    }
    let anchor = hands.anchors.iter().find(|anchor| anchor.index == item.attach_place_idx)?;
    Some(GripProfile {
        weapon_visual: slot.visual.clone()?,
        hands_visual: normalize_hud_visual(hands.visual.as_deref()?).ok()?,
        idle_motion: item.idle_motion.clone()?,
        aim_idle_motion: item.aim_idle_motion.clone(),
        moving_motion: item.moving_motion.clone(),
        sprint_motion: item.sprint_motion.clone(),
        action_motions: item.action_motions.clone(),
        anchor: anchor.bone.clone(),
        item_attach: item.measures.as_ref().map_or(HudOffset::ZERO, |m| m.item_attach),
    })
}

/// Resolves one hand slot: hands profile of `suit` (falling back to the
/// default `actor_hud`) plus the optional weapon / item section (`--hud-item*`).
fn resolve_slot(
    regs: &HudRegistries,
    slot: HudSlot,
    suit: &str,
    item_section: Option<&str>,
    report: &mut Vec<String>,
) -> Option<SlotProfile> {
    let hands = regs
        .hands_for(suit, slot)
        .or_else(|| regs.hands_for(DEFAULT_HANDS_SECTION, slot))
        .or_else(|| regs.hands_profile(DEFAULT_HANDS_SECTION));
    if hands.is_none() && !regs.slots().is_empty() {
        let line = format!(
            "hud slot '{}': hands section '{suit}' (and fallback '{DEFAULT_HANDS_SECTION}') not found in {} hands profiles",
            slot.as_str(),
            regs.slots().len()
        );
        log::warn!("{line}");
        report.push(format!("  {line}"));
    }
    let mut profile = SlotProfile {
        slot,
        hands_section: hands.map(|h| h.section.clone()),
        item_section: None,
        hud_section: None,
        visual: None,
        measures: None,
        fov: None,
        fov_addition: None,
        anchors: hands.map(|h| h.anchors.clone()).unwrap_or_default(),
        source: match hands {
            Some(h) => format!("hands profile [{}] of '{suit}'", h.section),
            None => format!("built-in constants (no hands profile for '{suit}')"),
        },
    };
    if let Some(h) = hands {
        profile.measures = h.measures.clone();
        profile.fov = h.fov.or(profile.fov);
        profile.fov_addition = h.fov_addition;
        if let Some(raw) = h.visual.as_deref() {
            match normalize_hud_visual(raw) {
                Ok(rel) => profile.visual = Some(rel),
                Err(e) => {
                    let line = format!(
                        "hud slot '{}': hands visual '{raw}' of [{}]: {e}",
                        slot.as_str(),
                        h.section
                    );
                    log::warn!("{line}");
                    report.push(format!("  {line}"));
                }
            }
        }
    }
    let Some(section) = item_section.map(str::trim).filter(|s| !s.is_empty()) else {
        return Some(profile);
    };
    profile.item_section = Some(section.to_ascii_lowercase());
    // An unresolved item has no item visual.
    profile.visual = None;
    // Weapon / item section -> rig (with the hands anchors merged in), else a
    // HUD profile directly, else the `<section>_hud` fallback of `resolve_item`.
    if let Some(rig) = regs
        .rig(section)
        .or_else(|| regs.rig_by_hud_section(section))
        .cloned()
    {
        let rig = match hands {
            Some(h) => rig.with_hands(h),
            None => rig,
        };
        profile.hud_section = rig.hud_section.clone();
        profile.source = format!(
            "rig [{}] -> HUD section [{}] of '{suit}'",
            rig.section,
            rig.hud_section.as_deref().unwrap_or("-")
        );
        if let Some(raw) = rig.visual.as_deref() {
            match normalize_hud_visual(raw) {
                Ok(rel) => profile.visual = Some(rel),
                Err(e) => {
                    let line = format!(
                        "hud slot '{}': rig visual '{raw}' of [{}]: {e}",
                        slot.as_str(),
                        rig.section
                    );
                    log::warn!("{line}");
                    report.push(format!("  {line}"));
                }
            }
        }
        if !rig.measures.is_empty() {
            profile.measures = Some(rig.measures.clone());
        }
        if rig.fov.is_some() || rig.weapon_hud.is_some() {
            profile.fov = rig.fov.or(rig.weapon_hud);
        }
        if rig.fov_addition.is_some() {
            profile.fov_addition = rig.fov_addition;
        }
        if !rig.anchors.is_empty() {
            profile.anchors = rig.anchors;
        }
        if profile.visual.is_none() {
            if let Some(hud_section) = rig.hud_section.as_deref() {
                apply_hud_profile(regs.profile(hud_section), &mut profile, report, slot);
            }
        }
        return Some(profile);
    }
    if let Some(item) = regs.resolve_item(section) {
        profile.hud_section = item.hud_section.clone();
        profile.source = format!(
            "item [{}] -> HUD section [{}] of '{suit}'",
            item.section,
            item.hud_section.as_deref().unwrap_or("-")
        );
        if let Some(visual) = item.visual.as_deref() {
            match normalize_hud_visual(visual) {
                Ok(rel) => profile.visual = Some(rel),
                Err(e) => {
                    let line = format!(
                        "hud slot '{}': item visual '{visual}' of [{}]: {e}",
                        slot.as_str(),
                        item.section
                    );
                    log::warn!("{line}");
                    report.push(format!("  {line}"));
                }
            }
        }
        if let Some(hud_section) = item.hud_section.as_deref() {
            apply_hud_profile(regs.profile(hud_section), &mut profile, report, slot);
        }
        return Some(profile);
    }
    let line = format!(
        "hud slot '{}': section '{section}' is not a known weapon / HUD section — using the hands profile only",
        slot.as_str()
    );
    log::warn!("{line}");
    report.push(format!("  {line}"));
    Some(profile)
}

/// Merges the measures / FOV of a weapon HUD profile into the slot profile.
fn apply_hud_profile(
    hud: Option<&gwe_items::hud::HudProfileDef>,
    profile: &mut SlotProfile,
    report: &mut Vec<String>,
    slot: HudSlot,
) {
    let Some(hud) = hud else {
        return;
    };
    if profile.visual.is_none() {
        if let Some(raw) = hud.visual.as_deref() {
            match normalize_hud_visual(raw) {
                Ok(rel) => profile.visual = Some(rel),
                Err(e) => {
                    let line = format!(
                        "hud slot '{}': HUD profile visual '{raw}' of [{}]: {e}",
                        slot.as_str(),
                        hud.section
                    );
                    log::warn!("{line}");
                    report.push(format!("  {line}"));
                }
            }
        }
    }
    if let Some(measures) = hud.measures.as_ref() {
        if !measures.is_empty() {
            profile.measures = Some(measures.clone());
        }
    }
    if profile.fov.is_none() {
        profile.fov = hud.fov;
    }
    if profile.fov_addition.is_none() {
        profile.fov_addition = hud.fov_addition;
    }
    if profile.anchors.is_empty() && !hud.anchors.is_empty() {
        profile.anchors = hud.anchors.clone();
    }
}

/// Camera-local translation of a detector / device HUD model in the left
/// hand, metres (see [`rig_local_for_detector`]).
pub const RIG_OFFSET_DETECTOR: Vec3 = Vec3::new(-0.16, -0.14, -0.34);

/// Camera-local rotation of a detector / device HUD model in HPB degrees:
/// device HUD models (`dynamics/devices/**`) are authored facing the player
/// (no 180° weapon flip), so the base rotation is identity.
pub const RIG_ROTATION_HPB_DEG_DETECTOR: Vec3 = Vec3::new(0.0, 0.0, 0.0);

/// Camera-local rig transform of `slot` from its resolved profile (falling
/// back to the built-in constants when the profile is absent or carries no
/// usable data). The profile-less right slot equals [`hud_rig_local`], the
/// profile-less left slot equals [`hud_rig_local_left`].
///
/// Applied data (see the module docs): `hands_attach` + `item_attach`
/// position/rotation and the `hud_fov` scale; the left slot mirrors the X /
/// heading / bank deltas. Non-finite config values are ignored (fallback to
/// the constants).
pub fn rig_local_for_slot(slot: HudSlot, profile: Option<&SlotProfile>) -> Mat4 {
    match slot {
        HudSlot::Right => rig_from_base(
            slot,
            RIG_OFFSET,
            RIG_ROTATION_HPB_DEG.map(f32::to_radians),
            profile,
        ),
        HudSlot::Left => rig_from_base(
            slot,
            RIG_OFFSET_LEFT,
            RIG_ROTATION_HPB_DEG_LEFT.map(f32::to_radians),
            profile,
        ),
    }
}

/// Camera-local rig transform of a detector / device HUD model in the left
/// hand: the left slot placement with the detector base rotation (heading
/// `0`, the model faces the player) instead of the 180° weapon flip; a
/// resolved profile's measures / `hud_fov` are still applied on top.
pub fn rig_local_for_detector(profile: Option<&SlotProfile>) -> Mat4 {
    rig_from_base(
        HudSlot::Left,
        RIG_OFFSET_DETECTOR,
        RIG_ROTATION_HPB_DEG_DETECTOR.map(f32::to_radians),
        profile,
    )
}

/// Shared rig construction: `base` camera-local offset/rotation (HPB radians)
/// plus the profile measures (`hands_attach` + `item_attach`, degrees in the
/// X-Ray configs, X-Ray `+Z` forward mapped to our `-Z`) and the `hud_fov`
/// distance scale; the left slot mirrors X / heading / bank.
fn rig_from_base(
    slot: HudSlot,
    base_offset: Vec3,
    base_rot_rad: Vec3,
    profile: Option<&SlotProfile>,
) -> Mat4 {
    let mut pos = base_offset;
    let mut rot = hpb_to_quat(base_rot_rad.map(wrap_angle));
    let mut fov = 1.0f32;
    if let Some(profile) = profile {
        if let Some(measures) = profile.measures.as_ref() {
            let to_camera_space = |offset: HudOffset| {
                let mut pos = Vec3::new(offset.pos[0], offset.pos[1], -offset.pos[2]);
                let mut rot = Vec3::from_array(offset.rot).map(f32::to_radians);
                if slot == HudSlot::Left {
                    pos.x = -pos.x;
                    rot.x = -rot.x;
                    rot.z = -rot.z;
                }
                (pos, rot)
            };
            let (hands_pos, hands_rot) = to_camera_space(measures.hands_attach);
            let (item_pos, item_rot) = to_camera_space(measures.item_attach);
            // Both `hands_orientation` and `item_orientation` are degrees in
            // the X-Ray configs (`r_sign` applies `deg2rad` in the engine).
            if hands_pos.is_finite() && hands_rot.is_finite()
                && item_pos.is_finite() && item_rot.is_finite()
            {
                let hands_rot = hpb_to_quat(hands_rot.map(wrap_angle));
                pos += hands_pos + hands_rot * item_pos;
                rot = hands_rot * hpb_to_quat(item_rot.map(wrap_angle)) * rot;
            }
        }
        if let Some(raw_fov) = profile.fov {
            if raw_fov.is_finite() && raw_fov > 0.0 {
                fov = raw_fov.clamp(MIN_FOV_SCALE, MAX_FOV_SCALE);
            }
        }
    }
    // Preserve the legacy scale of the HUD rig offset.
    pos /= fov;
    Mat4::from_rotation_translation(rot, pos)
}

/// Wraps an angle to `(-PI, PI]` (keeps the HPB construction finite and
/// bounded for extreme config values).
fn wrap_angle(rad: f32) -> f32 {
    if !rad.is_finite() {
        return 0.0;
    }
    let two_pi = std::f32::consts::TAU;
    let wrapped = rad - two_pi * (rad / two_pi).round();
    if wrapped == -std::f32::consts::PI {
        std::f32::consts::PI
    } else {
        wrapped
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::viewmodel_app::{hud_rig_local, hud_rig_local_left};

    #[test]
    fn section_names_and_hud_visuals_are_validated() {
        assert_eq!(validate_section_name(" outfit_novice_base ").unwrap(), "outfit_novice_base");
        assert_eq!(validate_section_name("wpn_ak74u_isg").unwrap(), "wpn_ak74u_isg");
        for bad in ["", "  ", "a b", "a/b", "a\\b", "..", "x\0y", "секция"] {
            assert!(validate_section_name(bad).is_err(), "'{bad}' must be rejected");
        }
        assert!(validate_section_name(&"a".repeat(MAX_SECTION_NAME_LEN + 1)).is_err());
        // Hands visuals omit `.ogf` in the X-Ray configs.
        assert_eq!(
            normalize_hud_visual(r"dynamics\weapons\wpn_hand\wpn_hand_01").unwrap(),
            "dynamics/weapons/wpn_hand/wpn_hand_01.ogf"
        );
        assert_eq!(
            normalize_hud_visual(r"dynamics\weapons\wpn_bas\wpn_ak74u_isg\wpn_ak74u_isg_hud.ogf")
                .unwrap(),
            "dynamics/weapons/wpn_bas/wpn_ak74u_isg/wpn_ak74u_isg_hud.ogf"
        );
        assert!(normalize_hud_visual("../evil").is_err());
        assert!(normalize_hud_visual("C:\\wpn_hud.ogf").is_err());
        assert!(normalize_hud_visual("").is_err());
    }

    #[test]
    fn profile_less_rigs_match_the_builtin_constants() {
        for slot in HudSlot::ALL {
            let base = match slot {
                HudSlot::Right => hud_rig_local(),
                HudSlot::Left => hud_rig_local_left(),
            };
            let got = rig_local_for_slot(slot, None);
            for i in 0..16 {
                assert!(
                    (got.to_cols_array()[i] - base.to_cols_array()[i]).abs() < 1e-6,
                    "slot {:?} element {i}",
                    slot
                );
            }
            // An empty profile (no measures, no fov) is the same as none.
            let empty = SlotProfile {
                slot,
                hands_section: None,
                item_section: None,
                hud_section: None,
                visual: None,
                measures: None,
                fov: None,
                fov_addition: None,
                anchors: Vec::new(),
                source: String::new(),
            };
            let got = rig_local_for_slot(slot, Some(&empty));
            for i in 0..16 {
                assert!((got.to_cols_array()[i] - base.to_cols_array()[i]).abs() < 1e-6);
            }
        }
    }

    #[test]
    fn selects_hud_measures_using_the_render_aspect() {
        assert!(!widescreen_hud(512, 384));
        assert!(!widescreen_hud(1280, 960));
        assert!(widescreen_hud(1280, 720));
        assert!(widescreen_hud(1680, 720));
    }

    #[test]
    fn hands_rotation_also_rotates_the_item_offset() {
        let measures = HudMeasures {
            hands_attach: HudOffset::new([0.0; 3], [90.0, 0.0, 0.0]),
            item_attach: HudOffset::new([0.0, 0.0, 0.2], [0.0; 3]),
            ..HudMeasures::new(false)
        };
        let profile = SlotProfile {
            slot: HudSlot::Right,
            hands_section: None,
            item_section: None,
            hud_section: None,
            visual: None,
            measures: Some(measures),
            fov: None,
            fov_addition: None,
            anchors: Vec::new(),
            source: String::new(),
        };
        let root = rig_local_for_slot(HudSlot::Right, Some(&profile));
        assert!(root.transform_point3(Vec3::ZERO).distance(RIG_OFFSET + Vec3::X * 0.2) < 1e-5);
    }

    #[test]
    fn measures_and_fov_move_the_rig_and_mirror_the_left_slot() {
        let mut measures = HudMeasures::new(true);
        measures.hands_attach = HudOffset::new([0.05, -0.02, -0.10], [0.0, 0.0, 0.0]);
        measures.item_attach = HudOffset::new([0.01, 0.0, 0.02], [10.0, 0.0, 0.0]);
        let profile = SlotProfile {
            slot: HudSlot::Right,
            hands_section: Some("actor_hud".into()),
            item_section: Some("wpn_test".into()),
            hud_section: Some("wpn_test_hud".into()),
            visual: None,
            measures: Some(measures.clone()),
            fov: Some(0.5),
            fov_addition: None,
            anchors: vec![HudAnchor::new(0, "lead_gun"), HudAnchor::new(1, "l_hand")],
            source: "test".into(),
        };
        assert!(profile.has_measures());
        assert_eq!(profile.anchor_for_slot(HudSlot::Right), Some("lead_gun"));
        assert_eq!(profile.anchor_for_slot(HudSlot::Left), Some("l_hand"));
        let right = rig_local_for_slot(HudSlot::Right, Some(&profile));
        let left = rig_local_for_slot(HudSlot::Left, Some(&profile));
        let rp = right.transform_point3(Vec3::ZERO);
        let lp = left.transform_point3(Vec3::ZERO);
        // Right: base (0.14, -0.14, -0.42) + (0.06, -0.02, +0.08 mapped) = ...
        let delta = Vec3::new(0.06, -0.02, 0.08);
        let expected_right = (RIG_OFFSET + delta) / 0.5;
        assert!((rp - expected_right).length() < 1e-5, "right {rp:?} vs {expected_right:?}");
        // Left mirrors the X delta and divides by the same FOV scale.
        let expected_left = (RIG_OFFSET_LEFT + Vec3::new(-delta.x, delta.y, delta.z)) / 0.5;
        assert!((lp - expected_left).length() < 1e-5, "left {lp:?} vs {expected_left:?}");
        // FOV scaling moves the rig closer by 1/fov.
        let wide = SlotProfile {
            fov: Some(2.0),
            measures: None,
            ..profile.clone()
        };
        let far = rig_local_for_slot(HudSlot::Right, Some(&wide)).transform_point3(Vec3::ZERO);
        assert!((far - RIG_OFFSET / 2.0).length() < 1e-5, "fov 2.0: {far:?}");
        // Non-finite / non-positive FOV and measures are ignored.
        let bad = SlotProfile {
            fov: Some(f32::NAN),
            measures: Some(HudMeasures::default()),
            ..profile
        };
        let base = rig_local_for_slot(HudSlot::Right, Some(&bad)).transform_point3(Vec3::ZERO);
        assert!((base - RIG_OFFSET).length() < 1e-5, "fallback: {base:?}");
        assert!(!SlotProfile { measures: Some(HudMeasures::default()), ..SlotProfile { slot: HudSlot::Right, hands_section: None, item_section: None, hud_section: None, visual: None, measures: None, fov: None, fov_addition: None, anchors: Vec::new(), source: String::new() } }.has_measures());
    }
}
