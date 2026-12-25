//! Resolution of the first-person body model path from the game configs
//! (plan 48, wave 2C; plan 46 §3.5).
//!
//! Where the body model comes from, in priority order:
//!
//! 1. `--body-visual <ogf>` — explicit override (validated like
//!    `--viewmodel`, relative to `gamedata/meshes`);
//! 2. `actor_visual` of the worn suit — `configs/misc/outfit/*.ltx`
//!    (`[novice_outfit] actor_visual = actors\stalker_neutral\stalker_neutral_1.ogf`,
//!    read by `CustomOutfit.cpp` into `m_ActorVisual`). The app has no worn-suit
//!    state yet (`ItemsApp`/Lua inventory keep the equipped sections only as
//!    data), so this entry point exists and is tested, but the default
//!    resolution falls through to the next step; when an equipped-outfit state
//!    appears, the caller passes its section to [`outfit_actor_visual`];
//! 3. `[actor] visual` of `configs/creatures/actor.ltx`
//!    (`actors\stalker_hero\stalker_hero_1.ogf`) — the model of the actor
//!    without a suit;
//! 4. [`DEFAULT_ACTOR_VISUAL`] when the config is missing or has no `visual`
//!    key (never fails the load).
//!
//! All config reads go through the [`AssetRoot`] (the same VFS layer the rest
//! of the app uses), so an addon layer overriding `actor.ltx` or an outfit
//! file is honoured automatically.

use gwe_assets::{AssetRoot, LtxDocument};

/// `[actor] visual` config of the player without a suit.
pub const ACTOR_LTX: &str = "configs/creatures/actor.ltx";
/// Outfit configs (`actor_visual` = the actor body in that suit).
pub const OUTFIT_DIR: &str = "configs/misc/outfit";
/// Fallback when the configs cannot be read (`[actor] visual` stock value).
pub const DEFAULT_ACTOR_VISUAL: &str = "actors/stalker_hero/stalker_hero_1.ogf";

/// Resolved body model: normalised path relative to `gamedata/meshes` plus a
/// human-readable source note (printed in the load report).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ResolvedVisual {
    /// Path relative to `gamedata/meshes`, `/` separators.
    pub relative: String,
    /// Where the path came from (`--body-visual`, `actor.ltx`, an outfit
    /// section, or the built-in default).
    pub source: String,
}

/// Normalises a config value (`actors\stalker_hero\stalker_hero_1.ogf`,
/// optionally quoted) into a validated mesh-relative path.
pub fn normalize_config_visual(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim().trim_matches('"').trim();
    crate::viewmodel_app::validate_model_path(trimmed)
}

/// `[actor] visual` from `configs/creatures/actor.ltx` (the model of the actor
/// without a suit). `None` when the file or the key is missing or invalid.
pub fn actor_visual(root: &AssetRoot) -> Option<String> {
    let doc = LtxDocument::load(root, ACTOR_LTX).ok()?;
    let raw = doc.get("actor", "visual")?;
    match normalize_config_visual(raw) {
        Ok(rel) => Some(rel),
        Err(e) => {
            log::warn!("body rig: {ACTOR_LTX} [actor] visual '{raw}': {e}");
            None
        }
    }
}

/// `actor_visual` of an outfit section (`configs/misc/outfit/*.ltx`), the
/// actor body model of that suit. `None` when no outfit file defines the
/// section or it has no `actor_visual` key (e.g. backpacks).
pub fn outfit_actor_visual(root: &AssetRoot, section: &str) -> Option<String> {
    let section = section.trim();
    if section.is_empty() {
        return None;
    }
    let entries = root.list_dir(OUTFIT_DIR).ok()?;
    for entry in entries {
        let name = entry.to_ascii_lowercase();
        if !name.ends_with(".ltx") {
            continue;
        }
        let vpath = format!("{OUTFIT_DIR}/{entry}");
        let Ok(text) = root.read_text(&vpath) else {
            continue;
        };
        let doc = LtxDocument::parse(&text);
        if let Some(raw) = doc.get(section, "actor_visual") {
            match normalize_config_visual(raw) {
                Ok(rel) => return Some(rel),
                Err(e) => {
                    log::warn!("body rig: {vpath} [{section}] actor_visual '{raw}': {e}");
                    return None;
                }
            }
        }
    }
    None
}

/// Resolves the body model path for the app: `--body-visual` override, else
/// `actor_visual` of `outfit` (the worn suit, when the app knows it), else
/// `[actor] visual` of `actor.ltx`, else [`DEFAULT_ACTOR_VISUAL`].
pub fn resolve_visual(
    root: &AssetRoot,
    cli_override: Option<&str>,
    outfit: Option<&str>,
) -> Result<ResolvedVisual, String> {
    if let Some(raw) = cli_override {
        let relative = crate::body_app::cli::validate_body_model_path(raw)
            .map_err(|e| format!("--body-visual: {e}"))?;
        return Ok(ResolvedVisual {
            relative,
            source: "--body-visual".to_string(),
        });
    }
    if let Some(section) = outfit {
        if let Some(relative) = outfit_actor_visual(root, section) {
            return Ok(ResolvedVisual {
                relative,
                source: format!("outfit [{section}] actor_visual ({OUTFIT_DIR})"),
            });
        }
        log::warn!(
            "body rig: outfit [{section}] has no actor_visual in {OUTFIT_DIR}; falling back to [actor] visual"
        );
    }
    if let Some(relative) = actor_visual(root) {
        return Ok(ResolvedVisual {
            relative,
            source: format!("{ACTOR_LTX} [actor] visual"),
        });
    }
    Ok(ResolvedVisual {
        relative: DEFAULT_ACTOR_VISUAL.to_string(),
        source: "default [actor] visual".to_string(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn config_visual_normalisation_accepts_the_engine_form() {
        assert_eq!(
            normalize_config_visual(r"actors\stalker_hero\stalker_hero_1.ogf").unwrap(),
            "actors/stalker_hero/stalker_hero_1.ogf"
        );
        assert_eq!(
            normalize_config_visual("  \"actors\\stalker_neutral\\stalker_neutral_1.ogf\" ").unwrap(),
            "actors/stalker_neutral/stalker_neutral_1.ogf"
        );
        // A broken config value is rejected, never turned into a path escape.
        assert!(normalize_config_visual(r"..\..\evil.ogf").is_err());
        assert!(normalize_config_visual(r"C:\actors\hero.ogf").is_err());
        assert!(normalize_config_visual("actors/hero.txt").is_err());
        assert!(normalize_config_visual("").is_err());
    }
}
