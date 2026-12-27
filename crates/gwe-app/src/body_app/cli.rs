//! CLI validation of the first-person body rig flags (plan 48, wave 2C).
//!
//! * `--body-visual <ogf>` — the model path relative to `gamedata/meshes`
//!   (e.g. `actors/stalker_hero/stalker_hero_1.ogf` or
//!   `actors/stalker_neutral/stalker_neutral_1.ogf`). The validation is the
//!   same one the viewmodel uses ([`crate::viewmodel_app::validate_model_path`]):
//!   relative only, no `..` / `.` / hidden components, no drive letter or
//!   leading slash, no whitespace, must end with `.ogf`; backslashes are
//!   normalised to `/`.
//! * `--body-mask <lower|all>` — the precomputed visibility mask preset
//!   ([`super::mask::BodyMask`]); `lower` (`LowerBody`) is the default.
//!
//! Validation happens at CLI parse time, before any asset root is opened, so a
//! typo fails fast instead of turning into a file-system error.

use crate::viewmodel_app::validate_model_path;

use super::mask::BodyMask;

/// Preset of the first-person body mask (`--body-mask`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum MaskPreset {
    /// Default: only the legs (thighs, calves, feet, toes); the pelvis and
    /// lower torso are cut away so looking down never shows the torso interior.
    #[default]
    Lower,
    /// No filtering: the whole model (diagnostics / screenshots).
    All,
}

impl MaskPreset {
    /// Every preset in declaration order.
    pub const ALL: [MaskPreset; 2] = [MaskPreset::Lower, MaskPreset::All];

    /// Stable name (`lower` / `all`), used in logs and the CLI.
    pub const fn name(self) -> &'static str {
        match self {
            MaskPreset::Lower => "lower",
            MaskPreset::All => "all",
        }
    }

    /// Parses a `--body-mask` value (case-insensitive; `lowerbody`,
    /// `lower_body`, `full`, `none` are accepted as aliases).
    pub fn parse(raw: &str) -> Result<Self, String> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "lower" | "lowerbody" | "lower_body" | "default" => Ok(MaskPreset::Lower),
            "all" | "full" | "none" => Ok(MaskPreset::All),
            other => {
                let expected = Self::ALL
                    .iter()
                    .map(|p| p.name())
                    .collect::<Vec<_>>()
                    .join("|");
                Err(format!("unknown body mask '{other}' (expected {expected})"))
            }
        }
    }

    /// The mask data of this preset.
    pub fn mask(self) -> BodyMask {
        match self {
            MaskPreset::Lower => BodyMask::lower_body(),
            MaskPreset::All => BodyMask::all(),
        }
    }
}

/// Validates a `--body-visual <ogf>` value and returns the normalised path
/// relative to `gamedata/meshes` (`/` separators).
pub fn validate_body_model_path(raw: &str) -> Result<String, String> {
    validate_model_path(raw)
}


#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mask_preset_parses_and_defaults_to_lower_body() {
        assert_eq!(MaskPreset::default(), MaskPreset::Lower);
        assert_eq!(MaskPreset::Lower.name(), "lower");
        assert_eq!(MaskPreset::All.name(), "all");
        assert_eq!(MaskPreset::parse("lower").unwrap(), MaskPreset::Lower);
        assert_eq!(MaskPreset::parse(" LowerBody ").unwrap(), MaskPreset::Lower);
        assert_eq!(MaskPreset::parse("ALL").unwrap(), MaskPreset::All);
        assert_eq!(MaskPreset::parse("full").unwrap(), MaskPreset::All);
        let err = MaskPreset::parse("arms").unwrap_err();
        assert!(err.contains("lower|all"), "{err}");
        // The presets produce the documented masks.
        let lower = MaskPreset::Lower.mask();
        assert!(!lower.is_unfiltered());
        assert!(lower.is_visible_bone("bip01_l_thigh"));
        assert!(!lower.is_visible_bone("bip01_head"));
        assert!(MaskPreset::All.mask().is_unfiltered());
    }

    #[test]
    fn body_model_path_validation_matches_the_viewmodel_rules() {
        let rel = "actors/stalker_hero/stalker_hero_1.ogf";
        assert_eq!(validate_body_model_path(rel).unwrap(), rel);
        assert_eq!(
            validate_body_model_path(r"actors\stalker_neutral\stalker_neutral_1.ogf").unwrap(),
            "actors/stalker_neutral/stalker_neutral_1.ogf"
        );
        for bad in [
            "",
            "   ",
            "../actors/hero.ogf",
            "actors/../../hero.ogf",
            "actors/./hero.ogf",
            "/actors/hero.ogf",
            r"C:\actors\hero.ogf",
            "actors/hero.txt",
            "actors/hero",
            "actors/my hero.ogf",
            "actors/.hidden.ogf",
        ] {
            let err = validate_body_model_path(bad)
                .expect_err(&format!("'{bad}' must be rejected"));
            assert!(!err.is_empty(), "'{bad}': empty error message");
        }
    }
}
