//! Text shaping (`parley`) and glyph rasterization (`swash`) with an RGBA8
//! atlas.
//!
//! * `parley` + HarfRust does shaping, font fallback, word wrapping and
//!   alignment metrics; `swash` rasterizes outlines into 8-bit alpha masks.
//! * Shaped results are cached by `(text, family, size, weight, width, flags)`
//!   (plus an interned run-style signature for [`TextRun`] rich text) and
//!   glyph bitmaps by `(font, size, glyph id)`, so repeated layout / draw
//!   list builds do not re-shape or re-rasterize anything.
//! * Atlas pages are 1024x1024 RGBA8 (2048x2048 for oversized glyphs), one
//!   group of pages per quantized font size to avoid cross-size fragmentation.
//!   Pixels are white with coverage in alpha. Each page tracks its own
//!   last-mutation revision ([`TextShaper::dirty_pages_since`] /
//!   [`TextShaper::atlas_info`]) so hosts can upload only changed pages.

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
    /// Inline colour from a [`TextRun`] (`None` = use the node's style
    /// `text_color`).
    pub color: Option<Color>,
}

/// One styled span of a rich-text node (`runs` on a `Text` node).
///
/// Runs are laid out as a single shaped paragraph: `color`, `size_scale`
/// (multiplier of the node's font size, e.g. `0.5..4`) and `weight` override
/// the node style for the span; word wrap, alignment, ellipsis and line
/// height are computed across the whole run sequence.
#[derive(Clone, Debug, PartialEq)]
pub struct TextRun {
    pub text: String,
    pub color: Option<Color>,
    /// Font size multiplier relative to the node font size (`None` = 1.0).
    pub size_scale: Option<f32>,
    /// Font weight override (`None` = node weight).
    pub weight: Option<u32>,
}

impl TextRun {
    pub fn new(text: impl Into<String>) -> Self {
        Self {
            text: text.into(),
            color: None,
            size_scale: None,
            weight: None,
        }
    }
    pub fn color(mut self, color: Color) -> Self {
        self.color = Some(color);
        self
    }
    pub fn size_scale(mut self, scale: f32) -> Self {
        self.size_scale = Some(scale);
        self
    }
    pub fn weight(mut self, weight: u32) -> Self {
        self.weight = Some(weight);
        self
    }
    /// Concatenated plain text of a run sequence.
    pub fn concat_text(runs: &[TextRun]) -> String {
        let mut out = String::new();
        for run in runs {
            out.push_str(&run.text);
        }
        out
    }
}

/// Snapshot of the incremental glyph atlas state ([`TextShaper::atlas_info`]).
///
/// `dirty_pages` lists pages whose pixels changed after revision `since_rev`
/// (a page is dirtied when a glyph bitmap is rasterized into it; cached
/// shapes / glyphs never dirty a page). Hosts upload only these pages.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct AtlasInfo {
    /// Current global atlas revision ([`TextShaper::atlas_revision`]).
    pub revision: u64,
    /// Revision the caller asked to diff against.
    pub since_rev: u64,
    /// Number of allocated pages.
    pub page_count: u32,
    /// Per-page last mutation revision (0 = never written).
    pub page_revisions: Vec<u64>,
    /// Pages with `page_revision > since_rev` (ascending page index).
    pub dirty_pages: Vec<u32>,
    /// Total RGBA8 bytes across all pages.
    pub bytes: usize,
}

/// One changed atlas page with its pixels (see
/// [`TextShaper::dirty_page_updates_since`]): a host uploads only these pages
/// into its persistent GPU atlas textures instead of the whole atlas.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AtlasPageUpdate<'a> {
    /// Page index (ascending across the returned list).
    pub page: u32,
    /// Page width in pixels.
    pub width: u32,
    /// Page height in pixels.
    pub height: u32,
    /// Last-mutation revision of the page.
    pub revision: u64,
    /// RGBA8 pixels (white RGB + coverage alpha), `width * height * 4` bytes.
    pub pixels: &'a [u8],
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
    /// Interned run-style signature id (0 = plain single-style text).
    runs: u32,
}

const FLAG_WRAP: u32 = 1;
const FLAG_ELLIPSIS: u32 = 2;
const FLAG_HAS_WIDTH: u32 = 4;

/// Maximum number of shaped texts kept by the bounded cache (plan 63 U1).
/// When full, the oldest slot is evicted round-robin and its cache key is
/// dropped, so a later use simply reshapes it.
pub const MAX_SHAPED_ENTRIES: usize = 512;
/// Maximum number of unique interned text strings kept.
pub const MAX_INTERNED_TEXTS: usize = 512;
/// Maximum total bytes of the interned text strings.
pub const MAX_INTERNED_TEXT_BYTES: usize = 256 * 1024;
/// Maximum number of interned run-style signatures kept (id 0 is the plain
/// sentinel).
pub const MAX_RUN_SIGNATURES: usize = 512;
/// Low bits of a packed shaped id: the slot index inside the bounded table.
const SHAPED_SLOT_BITS: u32 = 16;
const SHAPED_SLOT_MASK: u32 = (1 << SHAPED_SLOT_BITS) - 1;
const SHAPED_GEN_MASK: u32 = u32::MAX >> SHAPED_SLOT_BITS;

fn pack_shaped_id(slot: usize, gen: u32) -> u32 {
    ((gen & SHAPED_GEN_MASK) << SHAPED_SLOT_BITS) | (slot as u32 & SHAPED_SLOT_MASK)
}

fn next_shaped_gen(old: u32) -> u32 {
    let mut gen = (old & SHAPED_GEN_MASK).wrapping_add(1) & SHAPED_GEN_MASK;
    if gen == 0 {
        gen = 1;
    }
    gen
}

/// Snapshot of the bounded text caches (`TextShaper::cache_stats`, plan 63
/// U1 / M2). All sizes are bounded even under an endless stream of unique
/// strings (e.g. the F3 overlay frame counter).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct TextCacheStats {
    /// Live shaped entries (`<= shaped_capacity`).
    pub shaped_entries: usize,
    /// Capacity of the bounded shaped table ([`MAX_SHAPED_ENTRIES`]).
    pub shaped_capacity: usize,
    /// Total glyphs inside the live shaped entries.
    pub shaped_glyphs: usize,
    /// `ShapeKey -> shaped id` cache entries.
    pub shape_cache: usize,
    /// Cached glyph placements (`(font, size, glyph)`).
    pub glyph_cache: usize,
    /// Unique interned text strings (`<= MAX_INTERNED_TEXTS`).
    pub text_interned: usize,
    /// Bytes of the interned text strings (`<= MAX_INTERNED_TEXT_BYTES`
    /// except a single oversized string).
    pub text_bytes: usize,
    /// Interned run-style signatures (`<= MAX_RUN_SIGNATURES`).
    pub run_interned: usize,
    /// Evicted shaped / interned entries since creation (each reshapes on
    /// reuse).
    pub evictions: u64,
    /// Allocated glyph atlas pages.
    pub atlas_pages: usize,
    /// RGBA8 bytes of the glyph atlas pages.
    pub atlas_bytes: usize,
}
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
    /// Bounded interned text slots (id = slot index, `None` = evicted).
    text_values: Vec<Option<String>>,
    text_bytes: usize,
    text_live: usize,
    text_next_evict: usize,
    text_free: Vec<u32>,
    family_intern: HashMap<String, u32>,
    family_values: Vec<String>,
    run_intern: HashMap<String, u32>,
    /// Bounded run-style signatures (`id = slot + 1`).
    run_values: Vec<Option<String>>,
    run_live: usize,
    run_next_evict: usize,
    run_free: Vec<u32>,
    shape_cache: HashMap<ShapeKey, u32>,
    /// Bounded shaped-text slot table (plan 63 U1).
    shaped: Vec<ShapedText>,
    /// Generation of the entry in each `shaped` slot (0 = never used).
    shaped_gen: Vec<u32>,
    /// Cache key owning each `shaped` slot.
    shaped_keys: Vec<Option<ShapeKey>>,
    /// Round-robin victim slot once the table is full.
    shaped_next: usize,
    /// Returned for stale packed ids (never wrong text).
    empty_shaped: ShapedText,
    /// Evicted shaped / interned entries since creation.
    cache_evictions: u64,
    /// Per-page last-mutation revision (parallel to `atlas.pages`).
    page_revisions: Vec<u64>,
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
            text_bytes: 0,
            text_live: 0,
            text_next_evict: 0,
            text_free: Vec::new(),
            family_intern: HashMap::new(),
            family_values: Vec::new(),
            run_intern: HashMap::new(),
            run_values: Vec::new(),
            run_live: 0,
            run_next_evict: 0,
            run_free: Vec::new(),
            shape_cache: HashMap::new(),
            shaped: Vec::new(),
            shaped_gen: Vec::new(),
            shaped_keys: Vec::new(),
            shaped_next: 0,
            empty_shaped: ShapedText::default(),
            cache_evictions: 0,
            page_revisions: Vec::new(),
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

    /// Number of allocated RGBA8 atlas pages.
    pub fn atlas_page_count(&self) -> usize {
        self.atlas.pages.len()
    }

    /// Last-mutation revision of one atlas page (0 for an untouched / missing
    /// page). A page revision grows whenever a glyph bitmap is rasterized into
    /// it, so hosts can detect which single page changed.
    pub fn atlas_page_revision(&self, page: u32) -> u64 {
        self.page_revisions
            .get(page as usize)
            .copied()
            .unwrap_or(0)
    }

    /// Per-page last-mutation revisions (parallel to [`TextShaper::pages`]).
    pub fn atlas_page_revisions(&self) -> &[u64] {
        &self.page_revisions
    }

    /// Pages dirtied after `rev` (their `page_revision > rev`), ascending.
    ///
    /// A newly allocated page is dirty as soon as the first glyph lands on it;
    /// pages that were not touched keep their old revision and are omitted.
    /// Cached shaping / glyph lookups never dirty a page.
    pub fn dirty_pages_since(&self, rev: u64) -> Vec<u32> {
        self.page_revisions
            .iter()
            .enumerate()
            .filter(|(_, r)| **r > rev)
            .map(|(i, _)| i as u32)
            .collect()
    }

    /// Snapshot of the atlas state compared against `since_rev` (see
    /// [`AtlasInfo`]).
    pub fn atlas_info(&self, since_rev: u64) -> AtlasInfo {
        let page_revisions = self.page_revisions.clone();
        let dirty_pages = self.dirty_pages_since(since_rev);
        AtlasInfo {
            revision: self.atlas_revision,
            since_rev,
            page_count: self.atlas.pages.len() as u32,
            page_revisions,
            dirty_pages,
            bytes: self.atlas_bytes(),
        }
    }

    /// RGBA8 pixels of one atlas page (white RGB + coverage alpha).
    pub fn page_pixels(&self, page: u32) -> Option<&[u8]> {
        self.atlas.pages.get(page as usize).map(|p| p.pixels.as_slice())
    }

    /// RGBA8 pixels of `page` only when the page changed after `rev`
    /// (`page_revision > rev`); `None` for clean or missing pages.
    pub fn page_pixels_since(&self, page: u32, rev: u64) -> Option<&[u8]> {
        if self.atlas_page_revision(page) <= rev {
            return None;
        }
        self.page_pixels(page)
    }

    /// Zero-copy list of every dirty page after `rev` (ascending page index)
    /// with its pixels — one call for hosts that upload only changed atlas
    /// pages. Clean pages are omitted; an unchanged atlas yields an empty
    /// list.
    pub fn dirty_page_updates_since(&self, rev: u64) -> Vec<AtlasPageUpdate<'_>> {
        self.dirty_pages_since(rev)
            .into_iter()
            .filter_map(|page| {
                let index = page as usize;
                let info = self.atlas.pages.get(index)?;
                Some(AtlasPageUpdate {
                    page,
                    width: info.width,
                    height: info.height,
                    revision: self.atlas_page_revision(page),
                    pixels: info.pixels.as_slice(),
                })
            })
            .collect()
    }

    /// Pixel dimensions `(width, height)` of one atlas page.
    pub fn page_size(&self, page: u32) -> Option<(u32, u32)> {
        self.atlas
            .pages
            .get(page as usize)
            .map(|p| (p.width, p.height))
    }

    /// Pixel dimensions of every allocated page (ascending page index).
    pub fn atlas_dimensions(&self) -> Vec<(u32, u32)> {
        self.atlas
            .pages
            .iter()
            .map(|p| (p.width, p.height))
            .collect()
    }

    pub fn glyph_cache_len(&self) -> usize {
        self.glyph_cache.len()
    }

    /// Live shaped entries in the bounded table (`<= MAX_SHAPED_ENTRIES`).
    pub fn shaped_count(&self) -> usize {
        self.shaped.len()
    }

    pub fn shape_cache_len(&self) -> usize {
        self.shape_cache.len()
    }

    /// Snapshot of the bounded text caches (plan 63 U1 / M2).
    pub fn cache_stats(&self) -> TextCacheStats {
        TextCacheStats {
            shaped_entries: self.shaped.len(),
            shaped_capacity: MAX_SHAPED_ENTRIES,
            shaped_glyphs: self.shaped.iter().map(|s| s.glyphs.len()).sum(),
            shape_cache: self.shape_cache.len(),
            glyph_cache: self.glyph_cache.len(),
            text_interned: self.text_live,
            text_bytes: self.text_bytes,
            run_interned: self.run_live,
            evictions: self.cache_evictions,
            atlas_pages: self.atlas.pages.len(),
            atlas_bytes: self.atlas_bytes(),
        }
    }

    /// Stores one shaped result in the bounded slot table (plan 63 U1).
    ///
    /// Slots fill up to [`MAX_SHAPED_ENTRIES`], then the oldest is evicted
    /// round-robin: its cache key leaves `shape_cache` (so the next request
    /// reshapes it) and the slot generation is bumped so stale packed ids
    /// never alias the new occupant.
    fn store_shaped(&mut self, key: ShapeKey, shaped: ShapedText) -> u32 {
        let slot = if self.shaped.len() < MAX_SHAPED_ENTRIES {
            let slot = self.shaped.len();
            self.shaped.push(shaped);
            self.shaped_gen.push(0);
            self.shaped_keys.push(None);
            slot
        } else {
            let slot = self.shaped_next % MAX_SHAPED_ENTRIES;
            self.shaped_next = (slot + 1) % MAX_SHAPED_ENTRIES;
            if let Some(old_key) = self.shaped_keys[slot].take() {
                let old_id = pack_shaped_id(slot, self.shaped_gen[slot]);
                if self.shape_cache.get(&old_key).copied() == Some(old_id) {
                    self.shape_cache.remove(&old_key);
                }
                self.cache_evictions = self.cache_evictions.saturating_add(1);
            }
            self.shaped[slot] = shaped;
            slot
        };
        let gen = next_shaped_gen(self.shaped_gen[slot]);
        self.shaped_gen[slot] = gen;
        self.shaped_keys[slot] = Some(key);
        let id = pack_shaped_id(slot, gen);
        self.shape_cache.insert(key, id);
        id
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
            runs: 0,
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
        let text = self.text_values[text_id as usize].clone().unwrap_or_default();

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
        let id = self.store_shaped(key, shaped);
        self.shape_passes += 1;
        id
    }

    /// Shape (or fetch from cache) text with inline styles ([`TextRun`]s).
    ///
    /// `req.text` must be the concatenation of the run texts (see
    /// [`TextRun::concat_text`]); `req.px` / `req.weight` are the base style
    /// of the node. Runs are shaped as one parley paragraph with ranged
    /// styles, so they flow inline, wrap across lines, align and ellipsize
    /// together; `ShapedGlyph::color` carries the per-run colour override.
    /// The cache key includes the run boundaries, colours, size scales and
    /// weights.
    pub fn shape_runs(&mut self, req: &ShapeRequest<'_>, runs: &[TextRun]) -> u32 {
        if runs.is_empty() {
            return self.shape(req);
        }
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
        let runs_id = self.intern_runs(runs);
        let key = ShapeKey {
            text: text_id,
            family: family_id,
            px_q,
            weight: req.weight.min(u16::MAX as u32) as u16,
            max_width_q,
            flags: flags | (req.max_lines.min(0xFFFF) << 4),
            runs: runs_id,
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
        let text = self.text_values[text_id as usize].clone().unwrap_or_default();

        let mut truncated = false;
        let mut effective = text.clone();
        let mut layout = self.build_runs_layout(
            &effective,
            &family,
            px,
            req.weight,
            req.wrap,
            max_width,
            runs,
            effective.len(),
        );
        let needs_ellipsis = req.ellipsis
            && match (req.wrap, max_width) {
                (false, Some(maxw)) => layout.width() > maxw + 0.01,
                (true, Some(_)) if req.max_lines > 0 => {
                    layout.lines().count() > req.max_lines as usize
                }
                _ => false,
            };
        if needs_ellipsis {
            truncated = true;
            let chars: Vec<char> = text.chars().collect();
            let byte_len_of = |n: usize| -> usize { chars[..n].iter().map(|c| c.len_utf8()).sum() };
            let mut lo = 0usize;
            let mut hi = chars.len();
            while lo < hi {
                let mid = (lo + hi + 1) / 2;
                let prefix: String = chars[..mid].iter().collect();
                let prefix_bytes = byte_len_of(mid);
                let candidate = format!("{prefix}…");
                let probe = self.build_runs_layout(
                    &candidate,
                    &family,
                    px,
                    req.weight,
                    req.wrap,
                    max_width,
                    runs,
                    prefix_bytes,
                );
                let fits = if req.wrap {
                    let lines_ok =
                        req.max_lines == 0 || probe.lines().count() <= req.max_lines as usize;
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
            let prefix: String = chars[..lo].iter().collect();
            let prefix_bytes = byte_len_of(lo);
            effective = format!("{prefix}…");
            layout = self.build_runs_layout(
                &effective,
                &family,
                px,
                req.weight,
                req.wrap,
                max_width,
                runs,
                prefix_bytes,
            );
        }

        let shaped = self.extract(&layout, truncated);
        let id = self.store_shaped(key, shaped);
        self.shape_passes += 1;
        id
    }

    /// Interns the run-style signature (boundaries, colours, scales,
    /// weights). Id 0 is reserved for plain single-style text.
    fn intern_runs(&mut self, runs: &[TextRun]) -> u32 {
        use std::fmt::Write as _;
        let mut sig = String::new();
        for run in runs {
            let _ = write!(sig, "{}:", run.text.len());
            if let Some(c) = run.color {
                let _ = write!(
                    sig,
                    "{:08x}{:08x}{:08x}{:08x}",
                    c.r.to_bits(),
                    c.g.to_bits(),
                    c.b.to_bits(),
                    c.a.to_bits()
                );
            }
            sig.push('|');
            if let Some(s) = run.size_scale {
                let s = if s.is_finite() { s.clamp(0.05, 16.0) } else { 1.0 };
                let _ = write!(sig, "{:08x}", s.to_bits());
            }
            sig.push('|');
            if let Some(w) = run.weight {
                let _ = write!(sig, "{w}");
            }
            sig.push(';');
        }
        if let Some(&id) = self.run_intern.get(&sig) {
            return id;
        }
        // Bound the run-signature table (id 0 is the plain-style sentinel).
        while self.run_live >= MAX_RUN_SIGNATURES {
            self.evict_one_run();
        }
        let slot = match self.run_free.pop() {
            Some(slot) => slot as usize,
            None => {
                self.run_values.push(None);
                self.run_values.len() - 1
            }
        };
        let id = slot as u32 + 1;
        self.run_values[slot] = Some(sig.clone());
        self.run_intern.insert(sig, id);
        self.run_live += 1;
        id
    }

    /// Evicts the oldest run-style signature and drops the cached shapes
    /// referencing its id.
    fn evict_one_run(&mut self) {
        let n = self.run_values.len();
        if n == 0 {
            return;
        }
        let mut scanned = 0usize;
        while scanned < n {
            let slot = self.run_next_evict % n;
            self.run_next_evict = (slot + 1) % n;
            scanned += 1;
            if let Some(old) = self.run_values[slot].take() {
                self.run_intern.remove(&old);
                let id = slot as u32 + 1;
                self.run_free.push(slot as u32);
                self.shape_cache.retain(|k, _| k.runs != id);
                self.run_live = self.run_live.saturating_sub(1);
                self.cache_evictions = self.cache_evictions.saturating_add(1);
                return;
            }
        }
    }

    /// Build a parley layout with ranged run styles. `style_limit` bounds the
    /// byte prefix that keeps run styles (bytes past it, e.g. an appended
    /// ellipsis, use the base style).
    #[allow(clippy::too_many_arguments)]
    fn build_runs_layout(
        &mut self,
        text: &str,
        family: &str,
        px: f32,
        base_weight: u32,
        wrap: bool,
        max_width: Option<f32>,
        runs: &[TextRun],
        style_limit: usize,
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
        let mut builder = self
            .layout_ctx
            .ranged_builder(&mut self.font_ctx, text, 1.0, true);
        builder.push_default(StyleProperty::FontFamily(font_family));
        builder.push_default(StyleProperty::FontSize(px));
        builder.push_default(StyleProperty::FontWeight(FontWeight::new(base_weight as f32)));
        // `Color::TRANSPARENT` is the "no override" sentinel for the brush.
        builder.push_default(StyleProperty::Brush(Color::TRANSPARENT));
        let limit = style_limit.min(text.len());
        let mut offset = 0usize;
        for run in runs {
            let begin = offset;
            let raw_end = offset + run.text.len();
            offset = raw_end;
            let mut b = begin.min(limit);
            while b < limit && !text.is_char_boundary(b) {
                b += 1;
            }
            let mut e = raw_end.min(limit);
            while e > b && !text.is_char_boundary(e) {
                e -= 1;
            }
            if e > b {
                if let Some(scale) = run.size_scale {
                    let scale = if scale.is_finite() {
                        scale.clamp(0.05, 16.0)
                    } else {
                        1.0
                    };
                    if (scale - 1.0).abs() > 1e-6 {
                        builder.push(StyleProperty::FontSize(px * scale), b..e);
                    }
                }
                if let Some(weight) = run.weight {
                    builder.push(
                        StyleProperty::FontWeight(FontWeight::new(weight as f32)),
                        b..e,
                    );
                }
                if let Some(color) = run.color {
                    builder.push(StyleProperty::Brush(color), b..e);
                }
            }
            if begin >= limit {
                break;
            }
        }
        let mut layout: Layout<Color> = builder.build(text);
        let max_advance = if wrap {
            Some(max_width.unwrap_or(f32::MAX))
        } else {
            None
        };
        layout.break_all_lines(max_advance);
        layout
    }

    pub fn shaped(&self, id: u32) -> &ShapedText {
        let slot = (id & SHAPED_SLOT_MASK) as usize;
        let gen = id >> SHAPED_SLOT_BITS;
        if gen != 0 && slot < self.shaped.len() && self.shaped_gen.get(slot) == Some(&gen) {
            &self.shaped[slot]
        } else {
            // Stale id (its entry was evicted by the bounded cache): an
            // empty shaped text is safe and never aliases another entry.
            &self.empty_shaped
        }
    }

    fn intern_text(&mut self, text: &str) -> u32 {
        if let Some(&id) = self.text_intern.get(text) {
            return id;
        }
        let new_bytes = text.len();
        // Bound the interned text table (plan 63 U1): evict the oldest
        // strings until the new one fits the entry / byte limits. A single
        // string larger than the byte budget is still admitted once.
        while self.text_live > 0
            && (self.text_live >= MAX_INTERNED_TEXTS
                || self.text_bytes.saturating_add(new_bytes) > MAX_INTERNED_TEXT_BYTES)
        {
            self.evict_one_text();
        }
        let slot = match self.text_free.pop() {
            Some(slot) => slot as usize,
            None => {
                self.text_values.push(None);
                self.text_values.len() - 1
            }
        };
        let id = slot as u32;
        self.text_values[slot] = Some(text.to_string());
        self.text_intern.insert(text.to_string(), id);
        self.text_bytes += new_bytes;
        self.text_live += 1;
        id
    }

    /// Evicts the oldest interned text string and drops every cached shape
    /// that referenced its id (the id is then free for reuse).
    fn evict_one_text(&mut self) {
        let n = self.text_values.len();
        if n == 0 {
            return;
        }
        let mut scanned = 0usize;
        while scanned < n {
            let slot = self.text_next_evict % n;
            self.text_next_evict = (slot + 1) % n;
            scanned += 1;
            if let Some(old) = self.text_values[slot].take() {
                self.text_bytes = self.text_bytes.saturating_sub(old.len());
                self.text_intern.remove(&old);
                let id = slot as u32;
                self.text_free.push(id);
                self.shape_cache.retain(|k, _| k.text != id);
                self.text_live = self.text_live.saturating_sub(1);
                self.cache_evictions = self.cache_evictions.saturating_add(1);
                return;
            }
        }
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
        // `Color::TRANSPARENT` is the "no override" brush sentinel.
        builder.push_default(StyleProperty::Brush(Color::TRANSPARENT));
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
                    let brush = glyph_run.style().brush;
                    let color = if brush == Color::TRANSPARENT {
                        None
                    } else {
                        Some(brush)
                    };
                    for g in glyph_run.positioned_glyphs() {
                        out.glyphs.push(ShapedGlyph {
                            glyph_id: g.id,
                            x: g.x,
                            y: g.y,
                            font_id,
                            px_q,
                            line: line_index.min(u16::MAX as usize) as u16,
                            color,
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
                    let rev = self.atlas_revision;
                    if self.page_revisions.len() < self.atlas.pages.len() {
                        self.page_revisions.resize(self.atlas.pages.len(), 0);
                    }
                    if let Some(slot) = self.page_revisions.get_mut(page as usize) {
                        *slot = rev;
                    }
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

#[cfg(test)]
mod cache_tests {
    use super::*;

    const FONT_BYTES: &[u8] = include_bytes!("../tests/fixtures/DroidSans.ttf");

    fn shaper() -> TextShaper {
        let mut book = FontBook::new();
        book.add("DroidSans", FONT_BYTES.to_vec());
        TextShaper::new(book)
    }

    fn req(text: &str) -> ShapeRequest<'_> {
        ShapeRequest {
            text,
            family: "DroidSans",
            px: 14.0,
            weight: 400,
            wrap: false,
            max_width: None,
            ellipsis: false,
            max_lines: 0,
        }
    }

    #[test]
    fn unique_texts_keep_shaped_and_intern_caches_bounded() {
        let mut s = shaper();
        assert_eq!(s.cache_stats().shaped_capacity, MAX_SHAPED_ENTRIES);
        let first = s.shape(&req("frame #0"));
        let first_width = s.shaped(first).width;
        assert!(!s.shaped(first).glyphs.is_empty());
        let total = MAX_SHAPED_ENTRIES + 300;
        for i in 1..total {
            let text = format!("frame #{i}");
            let id = s.shape(&req(&text));
            assert!(!s.shaped(id).glyphs.is_empty(), "iter {i}");
        }
        let stats = s.cache_stats();
        assert_eq!(stats.shaped_entries, MAX_SHAPED_ENTRIES, "{stats:?}");
        assert!(stats.shape_cache <= MAX_SHAPED_ENTRIES, "{stats:?}");
        assert!(stats.text_interned <= MAX_INTERNED_TEXTS, "{stats:?}");
        assert!(stats.text_bytes <= MAX_INTERNED_TEXT_BYTES, "{stats:?}");
        assert!(stats.evictions > 0, "{stats:?}");
        // The first text was evicted: its stale packed id must yield an
        // empty shaped entry (never another text's glyphs), and asking for
        // the text again reshapes it correctly.
        assert!(s.shaped(first).glyphs.is_empty());
        let again = s.shape(&req("frame #0"));
        assert!(!s.shaped(again).glyphs.is_empty());
        assert_eq!(s.shaped(again).width, first_width);
        // A repeated request is a cache hit with the same id.
        let again2 = s.shape(&req("frame #0"));
        assert_eq!(again, again2);
        assert!(s.shape_cache_hits > 0);
    }

    #[test]
    fn long_unique_strings_are_bounded_by_bytes_and_reshape_on_reuse() {
        let mut s = shaper();
        // ~610 bytes per unique text: 600 of them exceed the byte budget and
        // force text / run / shaped eviction.
        let filler = "x".repeat(600);
        for i in 0..600u32 {
            let runs = vec![
                TextRun::new(format!("L{i:04} {filler}"))
                    .color(Color::from_rgba8(200, 200, 200, 255))
                    .weight(400),
                TextRun::new(format!("R{i:04}")).color(Color::from_rgba8(100, 200, 100, 255)),
            ];
            let text = TextRun::concat_text(&runs);
            let id = s.shape_runs(&req(&text), &runs);
            assert!(!s.shaped(id).glyphs.is_empty(), "iter {i}");
        }
        let stats = s.cache_stats();
        assert!(stats.text_bytes <= MAX_INTERNED_TEXT_BYTES, "{stats:?}");
        assert!(stats.text_interned <= MAX_INTERNED_TEXTS, "{stats:?}");
        assert!(stats.run_interned <= MAX_RUN_SIGNATURES, "{stats:?}");
        assert!(stats.shaped_entries <= MAX_SHAPED_ENTRIES, "{stats:?}");
        assert!(stats.evictions > 0, "{stats:?}");
        // Re-shaping after eviction works and yields a fresh valid layout.
        let i = 0u32;
        let runs = vec![
            TextRun::new(format!("L{i:04} {filler}"))
                .color(Color::from_rgba8(200, 200, 200, 255))
                .weight(400),
            TextRun::new(format!("R{i:04}")).color(Color::from_rgba8(100, 200, 100, 255)),
        ];
        let text = TextRun::concat_text(&runs);
        let id = s.shape_runs(&req(&text), &runs);
        assert!(!s.shaped(id).glyphs.is_empty());
    }
}
