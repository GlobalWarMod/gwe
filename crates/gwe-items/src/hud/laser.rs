//! Laser sight (ЛЦУ) metadata: [`LaserConfig`] with defaults of the engine's
//! `Weapon.cpp` laser-dot block, conversions to/from the attachment
//! [`LaserParams`], and the parser-facing key list (plan 48, wave 2C-2).
//!
//! GW configs carry only `laser_status` on weapon sections and
//! `addon_type = lsa` on a single addon (see `docs/hud_items.md`); the other
//! `laser_*` keys are honoured when present so addons and future content can
//! describe the dot without code changes.

use crate::attachment::types::{AssetPath, BoneName, LaserParams, SectionId, LASER_DOT_BONE};

/// Default dot bone of an LЦУ model (the engine constant `DOT`).
pub const DEFAULT_LASER_DOT_BONE: &str = LASER_DOT_BONE;
/// Default dot color (red, `Fcolor(1, 0, 0, 1)` in `Weapon.cpp`).
pub const DEFAULT_LASER_COLOR: [f32; 3] = [1.0, 0.0, 0.0];
/// Default effective range (`laser_range = 20000.f` in `Weapon.cpp`).
pub const DEFAULT_LASER_RANGE: f32 = 20_000.0;
/// Default glow radius (`laser_glow_radius = 0.1f` in `Weapon.cpp`).
pub const DEFAULT_LASER_GLOW_RADIUS: f32 = 0.1;
/// Default glow texture (`glow\glow_torch_r2` in `Weapon.cpp`).
pub const DEFAULT_LASER_GLOW_TEXTURE: &str = "glow\\glow_torch_r2";
/// Default glow brightness multiplier.
pub const DEFAULT_LASER_BRIGHTNESS: f32 = 1.0;
/// Default minimum screen-space dot size in pixels.
pub const DEFAULT_LASER_MIN_PIXELS: f32 = 2.0;
/// Default maximum screen-space dot size in pixels.
pub const DEFAULT_LASER_MAX_PIXELS: f32 = 48.0;
/// Default distance attenuation coefficient (`0` = no fade, `1` = linear).
pub const DEFAULT_LASER_ATTENUATION: f32 = 1.0;

/// `laser_*` keys understood by the HUD parser.
pub const LASER_KEYS: &[&str] = &[
    "laser_status",
    "laser_color",
    "laser_range",
    "laser_beam",
    "laser_glow_texture",
    "laser_glow_radius",
    "laser_brightness",
    "laser_min_pixels",
    "laser_max_pixels",
    "laser_attenuation",
    "laser_dot_bone",
];

/// Full metadata of one laser sight (dot + optional beam).
///
/// Plain data only: no GPU, render or engine handles. [`LaserConfig::to_params`]
/// and [`LaserConfig::from_params`] keep the link with the attachment
/// [`LaserParams`] (and therefore with [`crate::attachment::AttachmentDef`]).
#[derive(Clone, Debug, PartialEq)]
pub struct LaserConfig {
    /// Config section the record belongs to (weapon or addon).
    pub section: SectionId,
    /// Dot bone on the model (default `dot`).
    pub dot_bone: BoneName,
    /// Laser is on by default (`laser_status` / `addon_type = lsa`).
    pub enabled: bool,
    /// Dot color, RGB in `0..=1`.
    pub color: [f32; 3],
    /// Effective range in config units (`laser_range`, default `20000`).
    pub range: f32,
    /// Glow texture (`laser_glow_texture`); `None` = [`DEFAULT_LASER_GLOW_TEXTURE`].
    pub glow_texture: Option<AssetPath>,
    /// Glow radius in metres (`laser_glow_radius`, default `0.1`).
    pub glow_radius: f32,
    /// Emissive brightness multiplier (`laser_brightness`, default `1.0`).
    pub brightness: f32,
    /// Draw the beam from the emitter to the hit point (`laser_beam`).
    pub beam: bool,
    /// Minimum screen-space dot size in pixels (`laser_min_pixels`).
    pub min_pixels: f32,
    /// Maximum screen-space dot size in pixels (`laser_max_pixels`).
    pub max_pixels: f32,
    /// Distance attenuation coefficient (`laser_attenuation`, `0..=1` typical).
    pub attenuation: f32,
}

impl Default for LaserConfig {
    fn default() -> Self {
        Self {
            section: String::new(),
            dot_bone: DEFAULT_LASER_DOT_BONE.to_owned(),
            enabled: false,
            color: DEFAULT_LASER_COLOR,
            range: DEFAULT_LASER_RANGE,
            glow_texture: None,
            glow_radius: DEFAULT_LASER_GLOW_RADIUS,
            brightness: DEFAULT_LASER_BRIGHTNESS,
            beam: false,
            min_pixels: DEFAULT_LASER_MIN_PIXELS,
            max_pixels: DEFAULT_LASER_MAX_PIXELS,
            attenuation: DEFAULT_LASER_ATTENUATION,
        }
    }
}

impl LaserConfig {
    /// Default laser metadata for `section` (off by default).
    pub fn new(section: &str) -> Self {
        Self {
            section: section.to_ascii_lowercase(),
            ..Self::default()
        }
    }

    /// Default laser metadata for `section`, enabled (the `LaserParams::dot`
    /// convention: an LЦУ addon is on unless `laser_status = false`).
    pub fn dot(section: &str) -> Self {
        Self {
            enabled: true,
            ..Self::new(section)
        }
    }

    /// Build from the attachment [`LaserParams`]; fields absent there keep the
    /// engine defaults.
    pub fn from_params(section: &str, params: &LaserParams) -> Self {
        let mut out = Self::new(section);
        out.dot_bone = params
            .dot_bone
            .clone()
            .unwrap_or_else(|| DEFAULT_LASER_DOT_BONE.to_owned());
        out.enabled = params.enabled;
        if let Some(color) = params.color {
            out.color = color;
        }
        if let Some(range) = params.range {
            out.range = range;
        }
        out.beam = params.beam;
        out
    }

    /// Project to the attachment [`LaserParams`] (all scalar fields present).
    pub fn to_params(&self) -> LaserParams {
        LaserParams {
            dot_bone: Some(self.dot_bone.clone()),
            enabled: self.enabled,
            color: Some(self.color),
            range: Some(self.range),
            beam: self.beam,
        }
    }

    /// Glow texture name with the engine fallback applied.
    pub fn glow_texture_or_default(&self) -> &str {
        self.glow_texture
            .as_deref()
            .unwrap_or(DEFAULT_LASER_GLOW_TEXTURE)
    }

    /// Set the dot color.
    pub fn with_color(mut self, color: [f32; 3]) -> Self {
        self.color = color;
        self
    }

    /// Set the effective range.
    pub fn with_range(mut self, range: f32) -> Self {
        self.range = range;
        self
    }

    /// Enable or disable the laser.
    pub fn with_enabled(mut self, enabled: bool) -> Self {
        self.enabled = enabled;
        self
    }

    /// Set the beam flag.
    pub fn with_beam(mut self, beam: bool) -> Self {
        self.beam = beam;
        self
    }

    /// Set the dot bone.
    pub fn with_dot_bone(mut self, bone: &str) -> Self {
        self.dot_bone = bone.to_ascii_lowercase();
        self
    }

    /// Set the glow texture.
    pub fn with_glow_texture(mut self, texture: &str) -> Self {
        self.glow_texture = Some(texture.to_owned());
        self
    }

    /// Set the glow radius.
    pub fn with_glow_radius(mut self, radius: f32) -> Self {
        self.glow_radius = radius;
        self
    }

    /// Set the brightness multiplier.
    pub fn with_brightness(mut self, brightness: f32) -> Self {
        self.brightness = brightness;
        self
    }

    /// Set the screen-space dot size clamp in pixels.
    pub fn with_pixels(mut self, min_pixels: f32, max_pixels: f32) -> Self {
        self.min_pixels = min_pixels;
        self.max_pixels = max_pixels;
        self
    }

    /// Set the distance attenuation coefficient.
    pub fn with_attenuation(mut self, attenuation: f32) -> Self {
        self.attenuation = attenuation;
        self
    }

    /// True when the metadata is self-consistent (non-negative sizes, finite
    /// values, `min_pixels <= max_pixels`).
    pub fn is_valid(&self) -> bool {
        let finite = self.range.is_finite()
            && self.glow_radius.is_finite()
            && self.brightness.is_finite()
            && self.min_pixels.is_finite()
            && self.max_pixels.is_finite()
            && self.attenuation.is_finite()
            && self.color.iter().all(|c| c.is_finite());
        finite
            && self.range >= 0.0
            && self.glow_radius >= 0.0
            && self.brightness >= 0.0
            && self.attenuation >= 0.0
            && self.min_pixels >= 0.0
            && self.max_pixels >= self.min_pixels
            && !self.dot_bone.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_match_engine_fallbacks() {
        let cfg = LaserConfig::new("wpn_laser_x");
        assert_eq!(cfg.section, "wpn_laser_x");
        assert_eq!(cfg.dot_bone, "dot");
        assert!(!cfg.enabled);
        assert_eq!(cfg.color, [1.0, 0.0, 0.0]);
        assert_eq!(cfg.range, 20_000.0);
        assert_eq!(cfg.glow_radius, 0.1);
        assert_eq!(cfg.glow_texture_or_default(), "glow\\glow_torch_r2");
        assert_eq!(cfg.brightness, 1.0);
        assert_eq!(cfg.min_pixels, 2.0);
        assert_eq!(cfg.max_pixels, 48.0);
        assert_eq!(cfg.attenuation, 1.0);
        assert!(!cfg.beam);
        assert!(cfg.is_valid());
    }

    #[test]
    fn laser_params_roundtrip() {
        let params = LaserParams {
            dot_bone: Some("dot_2".to_owned()),
            enabled: true,
            color: Some([0.0, 1.0, 0.0]),
            range: Some(120.0),
            beam: true,
        };
        let cfg = LaserConfig::from_params("lsa_x", &params);
        assert_eq!(cfg.section, "lsa_x");
        assert_eq!(cfg.dot_bone, "dot_2");
        assert_eq!(cfg.color, [0.0, 1.0, 0.0]);
        assert_eq!(cfg.range, 120.0);
        assert!(cfg.beam);
        assert_eq!(cfg.to_params(), params);
    }

    #[test]
    fn from_params_fills_absent_fields_with_defaults() {
        let cfg = LaserConfig::from_params("lsa_y", &LaserParams::dot());
        assert_eq!(cfg.dot_bone, "dot");
        assert!(cfg.enabled);
        assert_eq!(cfg.color, DEFAULT_LASER_COLOR);
        assert_eq!(cfg.range, DEFAULT_LASER_RANGE);
        assert!(!cfg.beam);
        assert!(cfg.is_valid());
    }

    #[test]
    fn invalid_metadata_is_detected() {
        let bad = LaserConfig::new("x").with_pixels(10.0, 4.0);
        assert!(!bad.is_valid());
        let nan = LaserConfig::new("x").with_range(f32::NAN);
        assert!(!nan.is_valid());
    }
}
