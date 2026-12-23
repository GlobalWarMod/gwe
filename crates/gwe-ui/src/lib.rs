//! `gwe-ui` v0 - CPU UI document model, layout and draw lists for GWE.
//!
//! Pipeline:
//! 1. [`xml::UiDocument`] parses X-Ray / GlobalWar UI XML (UTF-8 or CP1251,
//!    XML fragments, `#include`).
//! 2. [`layout::UiResources`] loads string tables (`configs/text/<lang>`),
//!    font sections (`configs/fonts.ltx` + TTF files), texture descriptors
//!    (`configs/ui/textures_descr`) and named colors (`color_defs.xml`).
//! 3. [`xml::UiDocument::layout`] computes a [`layout::UiLayout`] (textured
//!    quads + text items with resolved localization/color runs) for a target
//!    resolution.
//! 4. [`layout::UiLayout::draw_list`] rasterizes text glyphs into an RGBA8
//!    atlas with [`atlas::TextShaper`] and produces a POD [`draw::UiDrawList`]
//!    (vertices with `pos/uv/color`, indices, texture batches, text batches).
//!
//! No GPU/wgpu types are used anywhere in this crate.

pub mod atlas;
pub mod draw;
pub mod encoding;
pub mod fonts;
pub mod layout;
pub mod ltx;
pub mod strings;
pub mod textures;
pub mod xml;

pub use atlas::{AtlasPage, GlyphInfo, TextShaper};
pub use draw::{TextBatch, TextureBatch, UiDrawList, Vertex};
pub use fonts::{FontBook, FontDef};
pub use layout::{
    HAlign, TextItem, TextRun, TextureQuad, UiLayout, UiResources, VAlign, UI_BASE_HEIGHT,
    UI_BASE_WIDTH,
};
pub use strings::StringTable;
pub use textures::{ColorDefs, TexInfo, TextureCatalog};
pub use xml::{UiDocument, UiNode};

use std::path::{Path, PathBuf};

/// Accept either the game directory (`...\GlobalWarRust`) or its `gamedata`
/// directory (`...\GlobalWarRust\gamedata`).
pub fn normalize_gamedata_root(root: &Path) -> PathBuf {
    if root.join("configs").is_dir() {
        root.to_path_buf()
    } else if root.join("gamedata").join("configs").is_dir() {
        root.join("gamedata")
    } else {
        root.to_path_buf()
    }
}
