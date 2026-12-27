//! HUD profiles, hands / hand slots and laser (ЛЦУ) metadata (plan 48, wave
//! 2C-2).
//!
//! | module | contents |
//! |---|---|
//! | [`types`] | [`HudSlot`], [`HudHandState`], [`HudMeasures`], [`HudAnchor`], [`HudProfileDef`], [`HudHandsBinding`], [`HudRigProfile`] |
//! | [`laser`] | [`LaserConfig`] with engine defaults, conversions to [`crate::attachment::types::LaserParams`] |
//! | [`state`] | [`HudSlotState`], [`HudRigState`], [`HudRigSnapshot`], [`HudActiveItem`], [`HudActiveAddon`] |
//! | [`registry`] | [`HudSlotRegistry`], [`HudHandsBindingRegistry`], [`HudProfileRegistry`], [`HudRigRegistry`], [`LaserRegistry`], [`HudRegistries`] |
//! | [`parser`] | [`HudParser`], [`ParsedHud`], [`HudParserStats`] — tolerant parser of the real GW configs |
//! | [`measures`] / [`sections`] | `hud_item_measures` / anchor / `laser_*` parsing and the merged section store |
//!
//! Nothing here changes the existing `attachment` API: [`HudAttach`](crate::attachment::defs::HudAttach),
//! [`LaserParams`](crate::attachment::types::LaserParams) and
//! [`AttachmentRegistries`](crate::attachment::registry::AttachmentRegistries)
//! are reused as-is. Data is plain-old-data: no render, UI, Lua, save or
//! network integration; hand animations and reload logic are out of scope.

pub mod laser;
pub mod measures;
pub mod parser;
pub mod registry;
mod sections;
pub mod state;
pub mod types;

pub use laser::{
    LaserConfig, DEFAULT_LASER_ATTENUATION, DEFAULT_LASER_BRIGHTNESS, DEFAULT_LASER_COLOR,
    DEFAULT_LASER_DOT_BONE, DEFAULT_LASER_GLOW_RADIUS, DEFAULT_LASER_GLOW_TEXTURE,
    DEFAULT_LASER_MAX_PIXELS, DEFAULT_LASER_MIN_PIXELS, DEFAULT_LASER_RANGE, LASER_KEYS,
};
pub use parser::{
    HudParser, HudParserStats, ParsedHud, ACTOR_CONFIG, DEFINES_CONFIG, MP_ACTOR_CONFIG,
    OUTFIT_CONFIG_DIR, SKIP_DIRS, SKIP_FILES, WEAPON_CONFIG_DIR,
};
pub use registry::{
    HudCounts, HudHandsBindingRegistry, HudOwnerRemoval, HudProfileRegistry, HudRegistries,
    HudRigRegistry, HudSlotRegistry, LaserRegistry,
};
pub use state::{
    HudActiveAddon, HudActiveItem, HudRigSnapshot, HudRigState, HudSlotState,
};
pub use types::{
    HudAction, HudActionMotion, HudAnchor, HudHandState, HudHandsBinding, HudMeasures, HudOffset, HudProfileDef,
    HudProfileKind, HudRigProfile, HudSlot,
};