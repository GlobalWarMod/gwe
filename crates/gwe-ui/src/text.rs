//! Text shaping (`parley`) and glyph rasterization (`swash`) with an RGBA8
//! atlas.
//!
//! * `parley` + HarfRust does shaping, font fallback, word wrapping and
//!   alignment metrics; `swash` rasterizes outlines into 8-bit alpha masks.
//! * Shaped results are cached by `(text, family, size, weight, width, flags)`
//!   and glyph bitmaps by `(font, size, glyph id)`, so repeated layout / draw
//!   list builds do not re-shape or re-rasterize anything.
//! * Atlas pages are 1024x1024 RGBA8 (2048x2048 for oversized glyphs), one
//!   group of pages per quantized font size to avoid cross-size fragmentation.
//!   Pixels are white with coverage in alpha.

use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use parley::fontique::{Blob, Collection, CollectionOptions, FontInfoOverride, SourceCache};
use parley::style::{FontFamily, FontFamilyName, StyleProperty};
use parley::{FontContext, FontWeight, Layout, LayoutContext, PositionedLayoutItem};

use crate::style::Color;

pub const ATLAS_PAGE_SIZE: u32 = 1024;
pub const ATLAS_LARGE_PAGE_SIZE: u32 = 2048;
const GLYPH_PAD: u32 = 1;

/// One RGBA8 atlas page. White RGB + coverage alpha.
#[derive(Clone, Debug)]
pub struct AtlasPage {
    pub width: u32,
    pub height: u32,
    /// Quantized font size (`px * 16`) this page serves.
    pub px_q: u32,
    pub pixels: Vec<u8>,
}

impl AtlasPage {
    pub fn new(width: u32, height: u32, px_q: u32) -> Self {
        Self {
            width,
            height,
            px_q,
            pixels: vec![0; (width as usize) * (height as usize) * 4],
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

/// Cached glyph placement inside an atlas page.
#[derive(Clone, Copy, Debug, Default)]
pub struct GlyphInfo {
    pub page: u32,
    pub uv_min: [f32; 2],
    pub uv_max: [f32; 2],
    /// Offset from the glyph pen origin (x, baseline y) to the quad top-left.
    pub offset: [f32; 2],
    pub bitmap_size: [f32; 2],
}

/// One positioned glyph produced by the shaper.
#[derive(Clone, Copy, Debug)]
pub struct ShapedGlyph {
    pub glyph_id: u32,
    /// Layout-space x of the pen origin.
    pub x: f32,
    /// Layout-space baseline y.
    pub y: f32,
    /// Index into the raster font table.
    pub font_id: u32,
    /// Font size quantized to `1/16 px`.
    pub px_q: u32,
    /// Visual line index.
    pub line: u16,
}

#[derive(Clone, Copy, Debug, Default)]
pub struct ShapedLine {
    /// Inline advance of the line (without alignment offset).
    pub width: f32,
}

/// Result of shaping one text run. Fully owned and cacheable.
#[derive(Clone, Debug, Default)]
pub struct ShapedText {
    pub width: f32,
    pub height: f32,
    pub first_baseline: f32,
    pub line_height: f32,
    pub truncated: bool,
    pub lines: Vec<ShapedLine>,
    pub glyphs: Vec<ShapedGlyph>,
}

/// Request for [`TextShaper::shape`].
#[derive(Clone, Copy, Debug)]
pub struct ShapeRequest<'a> {
    pub text: &'a str,
    pub family: &'a str,
    /// Font size in physical pixels (will be quantized to 1/16 px).
    pub px: f32,
    pub weight: u32,
    pub wrap: bool,
    pub max_width: Option<f32>,
    pub ellipsis: bool,
    /// 0 = unlimited.
    pub max_lines: u32,
}

/// Font file registry for the UI core (no `fonts.ltx` here; legacy lives in
/// `gwe-ui-xray`).
#[derive(Clone, Debug, Default)]
pub struct FontBook {
    entries: Vec<FontEntry>,
}

#[derive(Clone, Debug)]
struct FontEntry {
    family: String,
    data: Arc<Vec<u8>>,
}

impl FontBook {
    pub fn new() -> Self {
        Self::default()
    }

    /// Add font bytes under an explicit family name.
    pub fn add(&mut self, family: impl Into<String>, data: Vec<u8>) {
        self.entries.push(FontEntry {
            family: family.into(),
            data: Arc::new(data),
        });
    }

    /// Load a TTF/OTF/TTC file; the family name is read from the font file.
    pub fn load_file(&mut self, path: &Path) -> std::io::Result<String> {
        let data = fs::read(path)?;
        let family = detect_family(&data).unwrap_or_else(|| {
            path.file_stem()
                .and_then(|s| s.to_str())
                .unwrap_or("font")
                .to_string()
        });
        self.add(family.clone(), data);
        Ok(family)
    }

    /// Recursively load all `ttf/otf/ttc` files from a directory.
    pub fn load_dir(&mut self, dir: &Path) -> std::io::Result<usize> {
        let mut count = 0usize;
        let mut stack: Vec<PathBuf> = vec![dir.to_path_buf()];
        while let Some(dir) = stack.pop() {
            for entry in fs::read_dir(&dir)? {
                let entry = entry?;
                let path = entry.path();
                if path.is_dir() {
                    stack.push(path);
                    continue;
                }
                let ext = path
                    .extension()
                    .and_then(|e| e.to_str())
                    .map(|e| e.to_ascii_lowercase());
                if matches!(ext.as_deref(), Some("ttf" | "otf" | "ttc")) {
                    if self.load_file(&path).is_ok() {
                        count += 1;
                    }
                }
            }
        }
        Ok(count)
    }

    pub fn families(&self) -> Vec<&str> {
        self.entries.iter().map(|e| e.family.as_str()).collect()
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }
}

fn detect_family(data: &[u8]) -> Option<String> {
    let mut collection = Collection::new(CollectionOptions {
        shared: false,
        system_fonts: false,
    });
    let blob: Blob<u8> = Blob::new(Arc::new(data.to_vec()));
    let registered = collection.register_fonts(blob, None);
    for (family_id, _) in registered {
        if let Some(name) = collection.family_name(family_id) {
            return Some(name.to_string());
        }
    }
    None
}

fn quantize_px_q(px: f32) -> u32 {
    if !px.is_finite() || px <= 0.0 {
        return 16;
    }
    ((px * 16.0).round() as u32).max(16)
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
struct GlyphCacheKey {
    font_id: u32,
    px_q: u32,
    glyph_id: u32,
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
struct ShapeKey {
    text: u32,
    family: u32,
    px_q: u32,
    weight: u16,
    max_width_q: i32,
    flags: u32,
}

const FLAG_WRAP: u32 = 1;
const FLAG_ELLIPSIS: u32 = 2;
const FLAG_HAS_WIDTH: u32 = 4;

#[derive(Default)]
struct PagePack {
    next_x: u32,
    next_y: u32,
    row_h: u32,
}

#[derive(Default)]
struct GlyphAtlas {
    pages: Vec<AtlasPage>,
    packs: Vec<PagePack>,
}

impl GlyphAtlas {
    /// Allocate `w x h` plus padding in a page of the same size bucket.
    fn alloc(&mut self, px_q: u32, w: u32, h: u32) -> Option<(u32, u32, u32)> {
        let alloc_w = w + GLYPH_PAD * 2;
        let alloc_h = h + GLYPH_PAD * 2;
        let preferred = if alloc_w > ATLAS_PAGE_SIZE || alloc_h > ATLAS_PAGE_SIZE {
            ATLAS_LARGE_PAGE_SIZE
        } else {
            ATLAS_PAGE_SIZE
        };
        if alloc_w > ATLAS_LARGE_PAGE_SIZE || alloc_h > ATLAS_LARGE_PAGE_SIZE {
            return None;
        }
        // Try existing pages of the same size bucket.
        for idx in 0..self.pages.len() {
            if self.pages[idx].px_q != px_q {
                continue;
            }
            let pw = self.pages[idx].width;
            let ph = self.pages[idx].height;
            if alloc_w > pw || alloc_h > ph {
                continue;
            }
            let pack = &mut self.packs[idx];
            if pack.next_x + alloc_w > pw {
                pack.next_x = 0;
                pack.next_y += pack.row_h;
                pack.row_h = 0;
            }
            if pack.next_y + alloc_h <= ph {
                let x = pack.next_x + GLYPH_PAD;
                let y = pack.next_y + GLYPH_PAD;
                pack.next_x += alloc_w;
                pack.row_h = pack.row_h.max(alloc_h);
                return Some((idx as u32, x, y));
            }
        }
        // New page for this size bucket.
        let page_idx = self.pages.len();
        self.pages
            .push(AtlasPage::new(preferred, preferred, px_q));
        self.packs.push(PagePack::default());
        let pack = &mut self.packs[page_idx];
        let x = pack.next_x + GLYPH_PAD;
        let y = pack.next_y + GLYPH_PAD;
        pack.next_x += alloc_w;
        pack.row_h = alloc_h;
        Some((page_idx as u32, x, y))
    }
}

pub struct TextShaper {
    fonts: FontBook,
    fallback_families: Vec<String>,
    font_ctx: FontContext,
    layout_ctx: LayoutContext<Color>,
    scale_cx: swash::scale::ScaleContext,
    atlas: GlyphAtlas,
    glyph_cache: HashMap<GlyphCacheKey, GlyphInfo>,
    raster_fonts: Vec<parley::FontData>,
    raster_font_ids: HashMap<(u64, u32), u32>,
    text_intern: HashMap<String, u32>,
    text_values: Vec<String>,
    family_intern: HashMap<String, u32>,
    family_values: Vec<String>,
    shape_cache: HashMap<ShapeKey, u32>,
    shaped: Vec<ShapedText>,
    pub warnings: Vec<String>,
    pub rasterized_glyphs: usize,
    pub shape_passes: u64,
    pub shape_cache_hits: u64,
    pub glyph_cache_hits: u64,
    /// Monotonic counter of atlas page mutations (new pages / rasterized
    /// glyph pixels). Hosts that upload [`TextShaper::pages`] to a GPU texture
    /// compare it to skip unchanged re-uploads.
    atlas_revision: u64,
}

impl std::fmt::Debug for TextShaper {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TextShaper")
            .field("fonts", &self.fonts.len())
            .field("shaped", &self.shaped.len())
            .field("glyphs", &self.glyph_cache.len())
            .field("pages", &self.atlas.pages.len())
            .finish()
    }
}

impl TextShaper {
    /// Build a shaper from a font book. All fonts are registered in a private
    /// `fontique` collection (system fonts are not scanned).
    pub fn new(fonts: FontBook) -> Self {
        let mut collection = Collection::new(CollectionOptions {
            shared: false,
            system_fonts: false,
        });
        let mut fallback_families = Vec::with_capacity(fonts.entries.len());
        for entry in &fonts.entries {
            let cloned: Arc<Vec<u8>> = Arc::clone(&entry.data);
            let arc: Arc<dyn AsRef<[u8]> + Send + Sync> = cloned;
            let blob = Blob::new(arc);
            let info = FontInfoOverride {
                family_name: Some(entry.family.as_str()),
                ..Default::default()
            };
            collection.register_fonts(blob, Some(info));
            fallback_families.push(entry.family.clone());
        }
        let font_ctx = FontContext {
            collection,
            source_cache: SourceCache::default(),
        };
        Self {
            fonts,
            fallback_families,
            font_ctx,
            layout_ctx: LayoutContext::new(),
            scale_cx: swash::scale::ScaleContext::new(),
            atlas: GlyphAtlas::default(),
            glyph_cache: HashMap::new(),
            raster_fonts: Vec::new(),
            raster_font_ids: HashMap::new(),
            text_intern: HashMap::new(),
            text_values: Vec::new(),
            family_intern: HashMap::new(),
            family_values: Vec::new(),
            shape_cache: HashMap::new(),
            shaped: Vec::new(),
            warnings: Vec::new(),
            rasterized_glyphs: 0,
            shape_passes: 0,
            shape_cache_hits: 0,
            glyph_cache_hits: 0,
            atlas_revision: 0,
        }
    }
    pub fn fonts(&self) -> &FontBook {
        &self.fonts
    }

    pub fn pages(&self) -> &[AtlasPage] {
        &self.atlas.pages
    }

    pub fn page_count(&self) -> usize {
        self.atlas.pages.len()
    }

    pub fn atlas_bytes(&self) -> usize {
        self.atlas.pages.iter().map(|p| p.pixels.len()).sum()
    }

    /// Monotonic revision of the glyph atlas: bumped whenever a glyph bitmap
    /// is rasterized into a page (or a new page is allocated for it). An
    /// unchanged revision means [`TextShaper::pages`] pixels are unchanged.
    pub fn atlas_revision(&self) -> u64 {
        self.atlas_revision
    }

    pub fn glyph_cache_len(&self) -> usize {
        self.glyph_cache.len()
    }

    pub fn shaped_count(&self) -> usize {
        self.shaped.len()
    }

    pub fn shape_cache_len(&self) -> usize {
        self.shape_cache.len()
    }

    /// Shape (or fetch from cache) a text run. Returns an index into the
    /// shaped-text table.
    pub fn shape(&mut self, req: &ShapeRequest<'_>) -> u32 {
        let text_id = self.intern_text(req.text);
        let family_id = self.intern_family(req.family);
        let px_q = quantize_px_q(req.px);
        let max_width_q = match req.max_width {
            Some(w) if w.is_finite() => ((w.max(0.0) * 4.0).round() as i32).min(i32::MAX - 1),
            _ => i32::MIN,
        };
        let mut flags = 0u32;
        if req.wrap {
            flags |= FLAG_WRAP;
        }
        if req.ellipsis {
            flags |= FLAG_ELLIPSIS;
        }
        if max_width_q != i32::MIN {
            flags |= FLAG_HAS_WIDTH;
        }
        let key = ShapeKey {
            text: text_id,
            family: family_id,
            px_q,
            weight: req.weight.min(u16::MAX as u32) as u16,
            max_width_q,
            flags: flags | (req.max_lines.min(0xFFFF) << 4),
        };
        if let Some(&id) = self.shape_cache.get(&key) {
            self.shape_cache_hits += 1;
            return id;
        }

        let px = px_q as f32 / 16.0;
        let max_width = if max_width_q == i32::MIN {
            None
        } else {
            Some(max_width_q as f32 / 4.0)
        };
        let family = self.family_values[family_id as usize].clone();
        let text = self.text_values[text_id as usize].clone();

        // Initial shaping pass.
        let mut truncated = false;
        let mut effective = text.clone();
        let mut layout = self.build_layout(&effective, &family, px, req.weight, req.wrap, max_width);
        let needs_ellipsis = req.ellipsis
            && match (req.wrap, max_width) {
                (false, Some(maxw)) => layout.width() > maxw + 0.01,
                (true, Some(_)) if req.max_lines > 0 => layout.lines().count() > req.max_lines as usize,
                _ => false,
            };
        if needs_ellipsis {
            truncated = true;
            let chars: Vec<char> = text.chars().collect();
            let mut lo = 0usize;
            let mut hi = chars.len();
            while lo < hi {
                let mid = (lo + hi + 1) / 2;
                let candidate = format!("{}…", chars[..mid].iter().collect::<String>());
                let probe = self.build_layout(&candidate, &family, px, req.weight, req.wrap, max_width);
                let fits = if req.wrap {
                    let lines_ok = req.max_lines == 0 || probe.lines().count() <= req.max_lines as usize;
                    let width_ok = match max_width {
                        Some(maxw) => probe.width() <= maxw + 0.5,
                        None => true,
                    };
                    lines_ok && width_ok
                } else {
                    match max_width {
                        Some(maxw) => probe.width() <= maxw + 0.01,
                        None => true,
                    }
                };
                if fits {
                    lo = mid;
                } else {
                    hi = mid - 1;
                }
            }
            effective = format!("{}…", chars[..lo].iter().collect::<String>());
            layout = self.build_layout(&effective, &family, px, req.weight, req.wrap, max_width);
        }

        let shaped = self.extract(&layout, truncated);
        let id = self.shaped.len() as u32;
        self.shaped.push(shaped);
        self.shape_cache.insert(key, id);
        self.shape_passes += 1;
        id
    }

    pub fn shaped(&self, id: u32) -> &ShapedText {
        &self.shaped[id as usize]
    }

    fn intern_text(&mut self, text: &str) -> u32 {
        if let Some(&id) = self.text_intern.get(text) {
            return id;
        }
        let id = self.text_values.len() as u32;
        self.text_values.push(text.to_string());
        self.text_intern.insert(text.to_string(), id);
        id
    }

    fn intern_family(&mut self, family: &str) -> u32 {
        if let Some(&id) = self.family_intern.get(family) {
            return id;
        }
        let id = self.family_values.len() as u32;
        self.family_values.push(family.to_string());
        self.family_intern.insert(family.to_string(), id);
        id
    }

    fn intern_font(&mut self, font: &parley::FontData) -> u32 {
        let key = (font.data.id(), font.index);
        if let Some(&id) = self.raster_font_ids.get(&key) {
            return id;
        }
        let id = self.raster_fonts.len() as u32;
        self.raster_fonts.push(font.clone());
        self.raster_font_ids.insert(key, id);
        id
    }

    /// Build a parley layout. Font fallback is expressed as an ordered family
    /// list: the requested family first, then every other registered family.
    fn build_layout(
        &mut self,
        text: &str,
        family: &str,
        px: f32,
        weight: u32,
        wrap: bool,
        max_width: Option<f32>,
    ) -> Layout<Color> {
        let mut families: Vec<FontFamilyName<'static>> =
            Vec::with_capacity(1 + self.fallback_families.len());
        families.push(FontFamilyName::Named(std::borrow::Cow::Owned(
            family.to_string(),
        )));
        for fb in &self.fallback_families {
            if !fb.eq_ignore_ascii_case(family) {
                families.push(FontFamilyName::Named(std::borrow::Cow::Owned(fb.clone())));
            }
        }
        let font_family = FontFamily::List(std::borrow::Cow::Owned(families));
        let mut builder =
            self.layout_ctx
                .ranged_builder(&mut self.font_ctx, text, 1.0, true);
        builder.push_default(StyleProperty::FontFamily(font_family));
        builder.push_default(StyleProperty::FontSize(px));
        builder.push_default(StyleProperty::FontWeight(FontWeight::new(weight as f32)));
        builder.push_default(StyleProperty::Brush(Color::WHITE));
        let mut layout: Layout<Color> = builder.build(text);
        let max_advance = if wrap {
            Some(max_width.unwrap_or(f32::MAX))
        } else {
            None
        };
        layout.break_all_lines(max_advance);
        layout
    }

    fn extract(&mut self, layout: &Layout<Color>, truncated: bool) -> ShapedText {
        let mut out = ShapedText {
            width: layout.width(),
            height: layout.height(),
            first_baseline: layout.first_baseline().unwrap_or(0.0),
            truncated,
            ..Default::default()
        };
        let mut first_line_height = 0.0f32;
        for (line_index, line) in layout.lines().enumerate() {
            let lm = line.metrics();
            if line_index == 0 {
                first_line_height = lm.line_height;
            }
            out.lines.push(ShapedLine {
                width: (lm.advance - lm.hanging_advance).max(0.0),
            });
            for item in line.items() {
                if let PositionedLayoutItem::GlyphRun(glyph_run) = item {
                    let run = glyph_run.run();
                    let font = run.font();
                    let font_id = self.intern_font(font);
                    let px_q = quantize_px_q(run.font_size());
                    for g in glyph_run.positioned_glyphs() {
                        out.glyphs.push(ShapedGlyph {
                            glyph_id: g.id,
                            x: g.x,
                            y: g.y,
                            font_id,
                            px_q,
                            line: line_index.min(u16::MAX as usize) as u16,
                        });
                    }
                }
            }
        }
        if out.line_height == 0.0 {
            out.line_height = if first_line_height > 0.0 {
                first_line_height
            } else {
                out.lines.len().max(1) as f32
            };
        }
        // Line height: use total height / line count (accounts for leading).
        if !out.lines.is_empty() {
            out.line_height = out.height / out.lines.len() as f32;
        }
        out
    }

    /// Rasterize (or fetch from cache) a glyph bitmap. Returns the atlas
    /// placement of the glyph.
    pub fn glyph_info(&mut self, font_id: u32, px_q: u32, glyph_id: u32) -> GlyphInfo {
        let key = GlyphCacheKey {
            font_id,
            px_q,
            glyph_id,
        };
        if let Some(info) = self.glyph_cache.get(&key) {
            self.glyph_cache_hits += 1;
            return *info;
        }
        let px = px_q as f32 / 16.0;
        let mut info = GlyphInfo::default();
        let font = match self.raster_fonts.get(font_id as usize) {
            Some(f) => f.clone(),
            None => return info,
        };
        let Some(font_ref) = swash::FontRef::from_index(font.data.data(), font.index as usize) else {
            self.warnings.push("invalid font data for rasterization".to_string());
            self.glyph_cache.insert(key, info);
            return info;
        };
        let glyph_u16 = glyph_id.min(u16::MAX as u32) as u16;
        let mut scaler = self.scale_cx.builder(font_ref).size(px).hint(true).build();
        let render = swash::scale::Render::new(&[swash::scale::Source::Outline]);
        if let Some(image) = render.render(&mut scaler, glyph_u16) {
            let w = image.placement.width;
            let h = image.placement.height;
            let is_mask = image.data.len() == (w * h) as usize;
            if w > 0 && h > 0 && is_mask {
                if let Some((page, dst_x, dst_y)) = self.atlas.alloc(px_q, w, h) {
                    let page_ref = &mut self.atlas.pages[page as usize];
                    let pw = page_ref.width as f32;
                    let ph = page_ref.height as f32;
                    for y in 0..h {
                        for x in 0..w {
                            let a = image.data[(y * w + x) as usize];
                            if a == 0 {
                                continue;
                            }
                            let idx = (((dst_y + y) * page_ref.width + dst_x + x) * 4) as usize;
                            page_ref.pixels[idx] = 255;
                            page_ref.pixels[idx + 1] = 255;
                            page_ref.pixels[idx + 2] = 255;
                            page_ref.pixels[idx + 3] = a;
                        }
                    }
                    info = GlyphInfo {
                        page,
                        uv_min: [dst_x as f32 / pw, dst_y as f32 / ph],
                        uv_max: [(dst_x + w) as f32 / pw, (dst_y + h) as f32 / ph],
                        // swash placement top is measured upward from the baseline.
                        offset: [image.placement.left as f32, -(image.placement.top as f32)],
                        bitmap_size: [w as f32, h as f32],
                    };
                    self.rasterized_glyphs += 1;
                    self.atlas_revision += 1;
                } else {
                    self.warnings.push(format!(
                        "glyph {glyph_id} ({w}x{h}) does not fit into an atlas page"
                    ));
                }
            }
        }
        self.glyph_cache.insert(key, info);
        info
    }
}
