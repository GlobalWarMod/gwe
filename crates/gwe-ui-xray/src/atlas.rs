//! CPU TTF glyph rasterizer and RGBA8 texture atlas (`ab_glyph`).
//!
//! Each glyph is rasterized at the exact pixel height computed for the target
//! resolution and packed into 1024x1024 RGBA8 pages (1px transparent padding
//! around each glyph).  Pixels are white RGB with the coverage in alpha, so
//! the vertex color multiplies cleanly in a renderer.

use std::collections::HashMap;
use std::fs;
use std::path::PathBuf;

use ab_glyph::{point, Font, FontArc, PxScale, ScaleFont};

use crate::fonts::{FontBook, FontDef};

pub const ATLAS_PAGE_SIZE: u32 = 1024;
const GLYPH_PAD: u32 = 1;

#[derive(Clone, Debug)]
pub struct AtlasPage {
    pub width: u32,
    pub height: u32,
    /// RGBA8, row-major, `width * height * 4` bytes.
    pub pixels: Vec<u8>,
}

impl AtlasPage {
    pub fn new(width: u32, height: u32) -> Self {
        Self {
            width,
            height,
            pixels: vec![0; (width * height * 4) as usize],
        }
    }

    pub fn texel(&self, x: u32, y: u32) -> [u8; 4] {
        if x >= self.width || y >= self.height {
            return [0, 0, 0, 0];
        }
        let idx = ((y * self.width + x) * 4) as usize;
        [
            self.pixels[idx],
            self.pixels[idx + 1],
            self.pixels[idx + 2],
            self.pixels[idx + 3],
        ]
    }
}

/// Positioned glyph data ready to emit a textured quad.
#[derive(Clone, Copy, Debug, Default)]
pub struct GlyphInfo {
    pub page: u32,
    pub uv_min: [f32; 2],
    pub uv_max: [f32; 2],
    /// Offset from the glyph origin (pen x, baseline y) to the quad's top-left.
    pub offset: [f32; 2],
    /// Bitmap size in pixels (zero for whitespace / missing outlines).
    pub bitmap_size: [f32; 2],
    pub advance: f32,
}

#[derive(Clone, Copy, Debug)]
pub struct FontMetrics {
    pub ascent: f32,
    pub descent: f32,
    pub line_height: f32,
}

#[derive(Hash, PartialEq, Eq, Clone, Debug)]
struct GlyphKey {
    family: String,
    px_q: u32,
    ch: char,
}

#[derive(Clone, Copy, Debug, Default)]
struct PagePack {
    next_x: u32,
    next_y: u32,
    row_h: u32,
}

pub struct TextShaper {
    fonts: FontBook,
    faces: HashMap<String, Option<FontArc>>,
    glyphs: HashMap<GlyphKey, GlyphInfo>,
    pages: Vec<AtlasPage>,
    packs: Vec<PagePack>,
    pub warnings: Vec<String>,
    pub rasterized_glyphs: usize,
    pub missing_fonts: Vec<String>,
    pub missing_outlines: usize,
}

impl std::fmt::Debug for TextShaper {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TextShaper")
            .field("glyphs", &self.glyphs.len())
            .field("pages", &self.pages.len())
            .field("rasterized_glyphs", &self.rasterized_glyphs)
            .finish()
    }
}

impl TextShaper {
    pub fn new(fonts: &FontBook) -> Self {
        Self {
            fonts: fonts.clone(),
            faces: HashMap::new(),
            glyphs: HashMap::new(),
            pages: Vec::new(),
            packs: Vec::new(),
            warnings: Vec::new(),
            rasterized_glyphs: 0,
            missing_fonts: Vec::new(),
            missing_outlines: 0,
        }
    }

    pub fn fonts(&self) -> &FontBook {
        &self.fonts
    }

    fn load_face(&mut self, family: &str) -> Option<FontArc> {
        let key = family.to_ascii_lowercase();
        if let Some(entry) = self.faces.get(&key) {
            return entry.clone();
        }
        let result = match self.fonts.file_for(&key) {
            Some(path) => match fs::read(path) {
                Ok(bytes) => match FontArc::try_from_vec(bytes) {
                    Ok(face) => Some(face),
                    Err(err) => {
                        self.warnings
                            .push(format!("font '{}' ({}): invalid font data: {err}", family, path.display()));
                        None
                    }
                },
                Err(err) => {
                    self.warnings
                        .push(format!("font '{}' ({}): cannot read: {err}", family, path.display()));
                    None
                }
            },
            None => {
                if !self.missing_fonts.iter().any(|f| f.eq_ignore_ascii_case(&key)) {
                    self.missing_fonts.push(key.clone());
                    self.warnings
                        .push(format!("font family '{family}' has no TTF/OTF file"));
                }
                None
            }
        };
        self.faces.insert(key, result.clone());
        result
    }

    /// Quantize pixel sizes to 1/16 px so metrics and atlas cells match
    /// between measuring and drawing.
    pub fn quantize_px(px: f32) -> f32 {
        if !px.is_finite() || px <= 0.0 {
            return 1.0;
        }
        (px * 16.0).round().max(16.0) / 16.0
    }

    pub fn metrics(&mut self, family: &str, px: f32) -> Option<FontMetrics> {
        let px = Self::quantize_px(px);
        let face = self.load_face(family)?;
        let scaled = face.as_scaled(PxScale::from(px));
        Some(FontMetrics {
            ascent: scaled.ascent(),
            descent: scaled.descent(),
            line_height: scaled.height(),
        })
    }

    /// Rasterize (or fetch from cache) a glyph.
    pub fn glyph(&mut self, family: &str, px: f32, ch: char) -> Option<GlyphInfo> {
        let px = Self::quantize_px(px);
        let key = GlyphKey {
            family: family.to_ascii_lowercase(),
            px_q: (px * 16.0).round() as u32,
            ch,
        };
        if let Some(info) = self.glyphs.get(&key) {
            return Some(*info);
        }
        let face = self.load_face(family)?;
        let scale = PxScale::from(px);
        let scaled = face.as_scaled(scale);
        let gid = face.glyph_id(ch);
        let advance = scaled.h_advance(gid);
        let mut info = GlyphInfo {
            advance,
            ..GlyphInfo::default()
        };
        let glyph = gid.with_scale_and_position(scale, point(0.0, 0.0));
        if let Some(outlined) = face.outline_glyph(glyph) {
            let bounds = outlined.px_bounds();
            let w = bounds.width().max(0.0) as u32;
            let h = bounds.height().max(0.0) as u32;
            if w > 0 && h > 0 {
                if let Some((page, ax, ay)) = self.alloc_glyph(w, h) {
                    let mut alpha = vec![0u8; (w * h) as usize];
                    outlined.draw(|gx, gy, coverage| {
                        if gx < w && gy < h {
                            let idx = (gy * w + gx) as usize;
                            alpha[idx] = (coverage.clamp(0.0, 1.0) * 255.0).round() as u8;
                        }
                    });
                    let page_ref = &mut self.pages[page as usize];
                    let pw = page_ref.width as f32;
                    let ph = page_ref.height as f32;
                    let dst_x = ax + GLYPH_PAD;
                    let dst_y = ay + GLYPH_PAD;
                    for y in 0..h {
                        for x in 0..w {
                            let a = alpha[(y * w + x) as usize];
                            if a == 0 {
                                continue;
                            }
                            let px_idx = ((dst_y + y) * page_ref.width + dst_x + x) * 4;
                            let idx = px_idx as usize;
                            page_ref.pixels[idx] = 255;
                            page_ref.pixels[idx + 1] = 255;
                            page_ref.pixels[idx + 2] = 255;
                            page_ref.pixels[idx + 3] = a;
                        }
                    }
                    info.page = page;
                    info.uv_min = [dst_x as f32 / pw, dst_y as f32 / ph];
                    info.uv_max = [(dst_x + w) as f32 / pw, (dst_y + h) as f32 / ph];
                    info.offset = [bounds.min.x, bounds.min.y];
                    info.bitmap_size = [w as f32, h as f32];
                    self.rasterized_glyphs += 1;
                } else {
                    self.missing_outlines += 1;
                }
            }
        }
        self.glyphs.insert(key, info);
        Some(info)
    }

    fn alloc_glyph(&mut self, w: u32, h: u32) -> Option<(u32, u32, u32)> {
        let alloc_w = w + GLYPH_PAD * 2;
        let alloc_h = h + GLYPH_PAD * 2;
        if alloc_w > ATLAS_PAGE_SIZE || alloc_h > ATLAS_PAGE_SIZE {
            self.warnings.push(format!(
                "glyph {}x{} does not fit into a {}px atlas page",
                w, h, ATLAS_PAGE_SIZE
            ));
            return None;
        }
        if self.pages.is_empty() {
            self.new_page();
        }
        for page_idx in 0..self.pages.len() {
            let pack = &mut self.packs[page_idx];
            if pack.next_x + alloc_w > ATLAS_PAGE_SIZE {
                pack.next_x = 0;
                pack.next_y += pack.row_h;
                pack.row_h = 0;
            }
            if pack.next_y + alloc_h <= ATLAS_PAGE_SIZE {
                let x = pack.next_x;
                let y = pack.next_y;
                pack.next_x += alloc_w;
                pack.row_h = pack.row_h.max(alloc_h);
                return Some((page_idx as u32, x, y));
            }
        }
        self.new_page();
        let page_idx = self.pages.len() - 1;
        let pack = &mut self.packs[page_idx];
        let x = pack.next_x;
        let y = pack.next_y;
        pack.next_x += alloc_w;
        pack.row_h = alloc_h;
        Some((page_idx as u32, x, y))
    }

    fn new_page(&mut self) {
        self.pages.push(AtlasPage::new(ATLAS_PAGE_SIZE, ATLAS_PAGE_SIZE));
        self.packs.push(PagePack::default());
    }

    /// Pre-rasterize a set of characters for a font size (returns newly
    /// routed glyph cache entries).
    pub fn prewarm(&mut self, family: &str, px: f32, chars: &[char]) -> usize {
        let before = self.rasterized_glyphs;
        for &ch in chars {
            let _ = self.glyph(family, px, ch);
        }
        self.rasterized_glyphs - before
    }

    pub fn px_size(&self, def: &FontDef, width: u32, height: u32) -> f32 {
        self.fonts.px_size(def, width, height)
    }

    pub fn pages(&self) -> &[AtlasPage] {
        &self.pages
    }

    pub fn page_count(&self) -> usize {
        self.pages.len()
    }

    pub fn glyph_cache_len(&self) -> usize {
        self.glyphs.len()
    }

    /// Total RGBA bytes of all atlas pages.
    pub fn atlas_bytes(&self) -> usize {
        self.pages.iter().map(|p| p.pixels.len()).sum()
    }

    /// Paths of font files that were discovered in the font book.
    pub fn font_file(&self, family: &str) -> Option<PathBuf> {
        self.fonts.file_for(family).map(Path::to_path_buf)
    }

    /// Number of cached glyph entries per font family (key is lowercase family).
    pub fn glyph_counts_by_family(&self) -> std::collections::BTreeMap<String, usize> {
        let mut map = std::collections::BTreeMap::new();
        for key in self.glyphs.keys() {
            *map.entry(key.family.clone()).or_insert(0usize) += 1;
        }
        map
    }
}

use std::path::Path;
