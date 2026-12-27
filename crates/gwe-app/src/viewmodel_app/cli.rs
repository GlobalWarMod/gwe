//! CLI validation of the `--viewmodel <ogf>` model path (plan 48, wave 2B).
//!
//! The path is relative to `<root>/gamedata/meshes` (e.g.
//! `dynamics/weapons/wpn_9a91/wpn_9a91.ogf` or
//! `dynamics/weapons/wpn_bas/wpn_ak74u_isg/wpn_ak74u_isg_aimpoint_hud.ogf`).
//! Validation happens at CLI parse time (before any asset root is opened) so a
//! typo fails fast with a clear message instead of a file-system error:
//!
//! * non-empty, no control characters or whitespace;
//! * relative only — no drive letter / leading slash, no `.` / `..` components
//!   (the path can never escape the `meshes` directory);
//! * must end with `.ogf` (case-insensitive);
//! * backslashes are normalised to `/` (X-Ray / Windows style paths work).
//!
//! Reading the file (and reporting a missing model without panicking) is the
//! job of [`super::model::ViewModelModel::load`].
//!
//! # HUD hands auto-attach (plan 48 §7 п.1)
//!
//! A `--viewmodel <ogf>` without any explicit `--hud-suit` / `--hud-profile`
//! / `--hud-item*` flag auto-attaches the HUD hands profile of the player:
//! `[actor] player_hud_section` of `configs/creatures/actor.ltx` (`actor_hud`
//! in the stock GlobalWar configs) is resolved through the very same
//! `HudSlotRegistry` path as `--hud-suit <section>`. Explicit HUD flags always
//! win; a missing file / section / key keeps the old behaviour (no hands
//! model, no panic).

use std::path::{Component, Path};

/// Extension every viewmodel model must carry.
pub const MODEL_EXTENSION: &str = ".ogf";

/// Virtual path prefix of the OGF tree inside the asset root.
pub const MESH_PREFIX: &str = "meshes/";

/// Validates a `--viewmodel <ogf>` value and returns the normalised relative
/// path (`/` separators, relative to `gamedata/meshes`).
pub fn validate_model_path(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("empty model path (expected an .ogf relative to gamedata/meshes)".to_string());
    }
    if trimmed
        .chars()
        .any(|c| c.is_control() || c.is_whitespace())
    {
        return Err(format!(
            "'{raw}': path must not contain whitespace or control characters"
        ));
    }
    // Windows drive letters / NTFS streams / X-Ray `$` prefixes are never valid
    // relative mesh paths.
    if trimmed.contains(':') {
        return Err(format!(
            "'{raw}': absolute or drive-qualified paths are not allowed (expected a path relative to gamedata/meshes)"
        ));
    }
    let normalized = trimmed.replace('\\', "/");
    if normalized.starts_with('/') {
        return Err(format!(
            "'{raw}': absolute paths are not allowed (expected a path relative to gamedata/meshes)"
        ));
    }
    if !normalized.to_ascii_lowercase().ends_with(MODEL_EXTENSION) {
        return Err(format!(
            "'{raw}': expected a {MODEL_EXTENSION} model file"
        ));
    }
    for part in normalized.split('/') {
        if part.is_empty() {
            return Err(format!("'{raw}': empty path component"));
        }
        if part == "." || part == ".." {
            return Err(format!(
                "'{raw}': '.' and '..' path components are not allowed"
            ));
        }
        if part.ends_with('.') || part.starts_with('.') {
            return Err(format!(
                "'{raw}': hidden or trailing-dot path components are not allowed"
            ));
        }
    }
    // Cross-check with `std::path` (catches platform-specific absolute forms).
    if Path::new(&normalized).is_absolute()
        || Path::new(&normalized)
            .components()
            .any(|c| !matches!(c, Component::Normal(_)))
    {
        return Err(format!(
            "'{raw}': expected a plain relative path below gamedata/meshes"
        ));
    }
    Ok(normalized)
}

/// Virtual asset-root path of a validated model (`meshes/<relative>`).
pub fn model_virtual_path(relative: &str) -> String {
    format!("{MESH_PREFIX}{relative}")
}

/// Actor config carrying `[actor] player_hud_section` (same file the body rig
/// reads `[actor] visual` from, see `body_app::config::ACTOR_LTX`).
pub const ACTOR_LTX: &str = "configs/creatures/actor.ltx";

/// Where the HUD hands profile of the process comes from (plan 48 §7 п.1).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HandsMode {
    /// Explicit `--hud-suit` / `--hud-profile` / `--hud-item*` flags: the HUD
    /// profiles are built exactly as before (suit and items as given).
    Explicit,
    /// `--viewmodel` without any HUD flag: the hands section is resolved from
    /// `[actor] player_hud_section` (the `--hud-suit <section>` path).
    AutoFromActor,
    /// No HUD profile at all: built-in rig constants, no hands model.
    Off,
}

/// Pure decision of the hands profile source: explicit HUD flags win, then
/// `--viewmodel` auto-attaches the player hands profile, otherwise the
/// pre-existing behaviour (no HUD profile).
pub fn hands_mode(
    viewmodel: Option<&str>,
    hud_suit: Option<&str>,
    hud_item: Option<&str>,
    hud_item_left: Option<&str>,
) -> HandsMode {
    if hud_suit.is_some() || hud_item.is_some() || hud_item_left.is_some() {
        HandsMode::Explicit
    } else if viewmodel.is_some() {
        HandsMode::AutoFromActor
    } else {
        HandsMode::Off
    }
}

/// `[actor] player_hud_section` of `configs/creatures/actor.ltx` (`actor_hud`
/// in the stock GlobalWar configs), validated like a CLI section name. `None`
/// when the root, the file, the section or the key is missing or the value is
/// not a valid section name (logged as a warning, never a panic).
pub fn actor_hud_section(root: &Path) -> Option<String> {
    let assets = gwe_assets::AssetRoot::open(root).ok()?;
    let doc = gwe_assets::LtxDocument::load(&assets, ACTOR_LTX).ok()?;
    let raw = doc.get("actor", "player_hud_section")?;
    match super::profile::validate_section_name(raw) {
        Ok(section) => Some(section),
        Err(e) => {
            log::warn!("viewmodel: {ACTOR_LTX} [actor] player_hud_section '{raw}': {e}");
            None
        }
    }
}

/// HUD profile selection derived from the CLI flags and the game configs;
/// `main.rs` feeds it into `HudProfiles::from_configs`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HudSelection {
    /// Value passed as `HudProfileRequest::suit`: `--hud-suit`, or the
    /// auto-resolved `[actor] player_hud_section`; `None` = `HudProfiles`
    /// default (`actor_hud`).
    pub suit: Option<String>,
    /// `true` when the HUD profiles are built at all (explicit HUD flag or
    /// `--viewmodel` auto-attach).
    pub enabled: bool,
    /// `viewmodel:` report line of the auto-attached hands profile (stdout +
    /// `log::info!`), when the profile came from `[actor] player_hud_section`.
    pub auto_log: Option<String>,
}

/// Resolves the HUD profile selection of the process (plan 48 §7 п.1):
///
/// 1. any explicit `--hud-suit` / `--hud-profile` / `--hud-item*` flag keeps
///    the previous behaviour (`suit` = `--hud-suit`);
/// 2. `--viewmodel` without HUD flags -> hands section from `[actor]
///    player_hud_section` of `actor.ltx`, resolved through the same
///    `HudSlotRegistry` path as `--hud-suit <section>`; a missing root / file
///    / section / key disables the auto-attach (no hands model, no panic);
/// 3. otherwise no HUD profile (built-in rig constants).
pub fn resolve_hud_selection(
    root: &Path,
    viewmodel: Option<&str>,
    hud_suit: Option<&str>,
    hud_item: Option<&str>,
    hud_item_left: Option<&str>,
) -> HudSelection {
    match hands_mode(viewmodel, hud_suit, hud_item, hud_item_left) {
        HandsMode::Explicit => HudSelection {
            suit: hud_suit.map(str::to_owned),
            enabled: true,
            auto_log: None,
        },
        HandsMode::Off => HudSelection {
            suit: None,
            enabled: false,
            auto_log: None,
        },
        HandsMode::AutoFromActor => match actor_hud_section(root) {
            Some(section) => HudSelection {
                suit: Some(section.clone()),
                enabled: true,
                auto_log: Some(format!(
                    "viewmodel: hands auto-attached from {section} ([actor] player_hud_section)"
                )),
            },
            None => HudSelection {
                suit: None,
                enabled: false,
                auto_log: None,
            },
        },
    }
}

#[cfg(test)]
use std::path::PathBuf;

/// Temp asset root with a synthetic `gamedata/configs/creatures/actor.ltx`
/// (tests only, removed on drop).
#[cfg(test)]
struct TempRoot {
    path: PathBuf,
}

#[cfg(test)]
impl TempRoot {
    fn new(tag: &str, actor_ltx: Option<&str>) -> Self {
        let path = std::env::temp_dir().join(format!("gwe-vm-hands-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&path);
        let dir = path.join("gamedata/configs/creatures");
        if actor_ltx.is_some() {
            std::fs::create_dir_all(&dir).expect("create fixture dir");
        } else {
            std::fs::create_dir_all(&path).expect("create fixture root");
        }
        if let Some(text) = actor_ltx {
            std::fs::write(dir.join("actor.ltx"), text).expect("write actor.ltx");
        }
        Self { path }
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

#[cfg(test)]
impl Drop for TempRoot {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accepts_real_weapon_paths_and_normalises_separators() {
        let rel = "dynamics/weapons/wpn_bas/wpn_ak74u_isg/wpn_ak74u_isg_aimpoint_hud.ogf";
        assert_eq!(validate_model_path(rel).unwrap(), rel);
        let win = r"dynamics\weapons\wpn_9a91\wpn_9a91.ogf";
        assert_eq!(
            validate_model_path(win).unwrap(),
            "dynamics/weapons/wpn_9a91/wpn_9a91.ogf"
        );
        // Extension check is case-insensitive, the path itself is preserved.
        assert_eq!(
            validate_model_path("dynamics/weapons/wpn_9a91/wpn_9a91.OGF").unwrap(),
            "dynamics/weapons/wpn_9a91/wpn_9a91.OGF"
        );
        assert_eq!(
            model_virtual_path(rel),
            format!("meshes/{rel}")
        );
    }

    #[test]
    fn rejects_negative_paths() {
        for bad in [
            "",
            "   ",
            "dynamics/weapons/wpn_9a91/wpn_9a91.txt",
            "dynamics/weapons/wpn_9a91/wpn_9a91",
            "dynamics/weapons/wpn 9a91.ogf",
            "../wpn_9a91.ogf",
            "dynamics/../../secret.ogf",
            "dynamics/./wpn_9a91.ogf",
            "/dynamics/weapons/wpn_9a91.ogf",
            r"\dynamics\weapons\wpn_9a91.ogf",
            r"C:\Games\wpn_9a91.ogf",
            "C:/Games/wpn_9a91.ogf",
            "meshes/dynamics/weapons/wpn_9a91.ogf/",
            "dynamics//weapons/wpn_9a91.ogf",
            "dynamics/weapons/.hidden.ogf",
            "dynamics/weapons/wpn_9a91.ogf.",
            "dynamics/weapons/with space.ogf",
            "dynamics/weapons/wpn_9a91.ogf\0",
        ] {
            let err = validate_model_path(bad)
                .expect_err(&format!("'{bad}' must be rejected"));
            assert!(!err.is_empty(), "'{bad}': empty error message");
        }
    }

    // --- HUD hands auto-attach (plan 48 §7 п.1) ---------------------------

    fn viewmodel_flag() -> Option<&'static str> {
        Some("dynamics/weapons/wpn_ak74/wpn_ak74.ogf")
    }

    #[test]
    fn hands_mode_prefers_explicit_hud_flags_and_auto_attaches_only_on_viewmodel() {
        // No viewmodel, no HUD flags: pre-existing behaviour (no HUD profile).
        assert_eq!(hands_mode(None, None, None, None), HandsMode::Off);
        // `--viewmodel` alone: hands profile from `[actor] player_hud_section`.
        assert_eq!(
            hands_mode(viewmodel_flag(), None, None, None),
            HandsMode::AutoFromActor
        );
        // Explicit flags always win, with or without `--viewmodel`.
        assert_eq!(
            hands_mode(viewmodel_flag(), Some("outfit_novice_base"), None, None),
            HandsMode::Explicit
        );
        assert_eq!(
            hands_mode(viewmodel_flag(), None, Some("wpn_ak74_n"), None),
            HandsMode::Explicit
        );
        assert_eq!(
            hands_mode(viewmodel_flag(), None, None, Some("wpn_9a91")),
            HandsMode::Explicit
        );
        assert_eq!(
            hands_mode(None, Some("outfit_novice_base"), None, None),
            HandsMode::Explicit
        );
        // `--viewmodel-left` alone never triggers the auto-attach.
        assert_eq!(hands_mode(None, None, None, None), HandsMode::Off);
    }

    #[test]
    fn viewmodel_without_hud_flags_uses_the_actor_hud_section() {
        let root = TempRoot::new("auto", Some("[actor]\nplayer_hud_section = actor_hud\n"));
        let sel = resolve_hud_selection(root.path(), viewmodel_flag(), None, None, None);
        assert!(sel.enabled, "auto-attach builds the HUD profiles");
        assert_eq!(sel.suit.as_deref(), Some("actor_hud"));
        let line = sel.auto_log.expect("explicit auto-attach log line");
        assert_eq!(
            line,
            "viewmodel: hands auto-attached from actor_hud ([actor] player_hud_section)"
        );
        // Any other `player_hud_section` value is honoured as written.
        let root = TempRoot::new(
            "auto05",
            Some("[actor]\nplayer_hud_section = actor_hud_05\n"),
        );
        let sel = resolve_hud_selection(root.path(), viewmodel_flag(), None, None, None);
        assert!(sel.enabled);
        assert_eq!(sel.suit.as_deref(), Some("actor_hud_05"));
        assert!(sel
            .auto_log
            .as_deref()
            .is_some_and(|l| l.contains("actor_hud_05")));
    }

    #[test]
    fn explicit_hud_flags_keep_their_old_behaviour_with_viewmodel() {
        let root = TempRoot::new("explicit", Some("[actor]\nplayer_hud_section = actor_hud\n"));
        // `--viewmodel --hud-suit X` -> X (auto-attach never overrides it).
        let sel = resolve_hud_selection(
            root.path(),
            viewmodel_flag(),
            Some("outfit_novice_base"),
            None,
            None,
        );
        assert!(sel.enabled);
        assert_eq!(sel.suit.as_deref(), Some("outfit_novice_base"));
        assert!(sel.auto_log.is_none(), "no auto-attach line for explicit flags");
        // `--viewmodel --hud-item Y` -> explicit path (suit stays None, the
        // `HudProfiles` default fallback applies, exactly as before).
        let sel = resolve_hud_selection(root.path(), viewmodel_flag(), None, Some("wpn_ak74_n"), None);
        assert!(sel.enabled);
        assert!(sel.suit.is_none());
        assert!(sel.auto_log.is_none());
        // `--hud-item-left` alone is explicit too.
        let sel = resolve_hud_selection(root.path(), None, None, None, Some("wpn_eft_9a91"));
        assert!(sel.enabled);
        assert!(sel.suit.is_none());
        assert!(sel.auto_log.is_none());
    }

    #[test]
    fn without_viewmodel_no_hud_profile_is_built() {
        let root = TempRoot::new("off", Some("[actor]\nplayer_hud_section = actor_hud\n"));
        let sel = resolve_hud_selection(root.path(), None, None, None, None);
        assert!(!sel.enabled, "no flags at all: zero-cost untouched path");
        assert!(sel.suit.is_none());
        assert!(sel.auto_log.is_none());
    }

    #[test]
    fn missing_player_hud_section_disables_auto_attach_without_panic() {
        // actor.ltx present but without `[actor] player_hud_section`.
        let root = TempRoot::new(
            "nokey",
            Some("[actor]\nvisual = actors\\stalker_hero\\stalker_hero_1.ogf\n"),
        );
        let sel = resolve_hud_selection(root.path(), viewmodel_flag(), None, None, None);
        assert!(!sel.enabled, "no hands profile when the key is missing");
        assert!(sel.suit.is_none());
        assert!(sel.auto_log.is_none());
        // No actor.ltx at all.
        let root = TempRoot::new("nofile", None);
        let sel = resolve_hud_selection(root.path(), viewmodel_flag(), None, None, None);
        assert!(!sel.enabled);
        assert!(sel.suit.is_none());
        assert!(sel.auto_log.is_none());
        // Root does not exist at all.
        let missing = std::env::temp_dir().join("gwe-vm-hands-definitely-missing-root");
        let sel = resolve_hud_selection(&missing, viewmodel_flag(), None, None, None);
        assert!(!sel.enabled);
        assert!(sel.suit.is_none());
        assert!(sel.auto_log.is_none());
        // An invalid section value is rejected, not auto-attached.
        let root = TempRoot::new(
            "badvalue",
            Some("[actor]\nplayer_hud_section = ../evil\n"),
        );
        let sel = resolve_hud_selection(root.path(), viewmodel_flag(), None, None, None);
        assert!(!sel.enabled);
        assert!(sel.suit.is_none());
    }

    #[test]
    fn auto_attached_section_resolves_the_same_hands_profile_as_hud_suit() {
        let root = TempRoot::new(
            "profile",
            Some(
                "[actor]\nplayer_hud_section = actor_hud\n\n[actor_hud]\nvisual = dynamics\\weapons\\wpn_hand\\wpn_hand_01\nhands_position = 0,0,0\nhands_orientation = 0,0,0\n",
            ),
        );
        let sel = resolve_hud_selection(root.path(), viewmodel_flag(), None, None, None);
        assert!(sel.enabled);
        let auto = super::super::HudProfiles::from_configs(
            root.path(),
            &super::super::HudProfileRequest {
                suit: sel.suit.as_deref(),
                right_item: None,
                left_item: None,
            },
        );
        let right = auto.right.as_ref().expect("auto-attached right profile");
        assert_eq!(right.hands_section.as_deref(), Some("actor_hud"));
        assert_eq!(
            auto.right_visual(),
            Some("dynamics/weapons/wpn_hand/wpn_hand_01.ogf")
        );
        // The same profiles as an explicit `--hud-suit actor_hud`.
        let explicit = super::super::HudProfiles::from_configs(
            root.path(),
            &super::super::HudProfileRequest {
                suit: Some("actor_hud"),
                right_item: None,
                left_item: None,
            },
        );
        assert_eq!(auto.right, explicit.right);
        assert_eq!(auto.left, explicit.left);
    }
}
