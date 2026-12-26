//! POD draw list built from a laid-out [`UiTree`].
//!
//! Everything is plain CPU data (no GPU/wgpu types):
//! * `vertices` / `indices` - one shared vertex/index buffer; `UiVertex`
//!   carries `pos`, `uv`, `color`, `radius` and `mode`.
//! * `texture_batches` - texture layer (`texture` + index range), emitted
//!   first, grouped by `(texture, vertex mode)` in first-appearance order so
//!   a batch never mixes plain (`MODE_SOLID`/`MODE_QUAD`) and SDF (`MODE_SDF`)
//!   quads; rounded solid quads (`radius > 0`) carry `MODE_SDF` with the
//!   corner radius in physical pixels.
//! * `text_batches` - text layer (`atlas_page` + index range), emitted after
//!   the texture layer in the same buffers.
//! * `clips` - scissor ranges (`rect` in pixels + index range) for nodes
//!   inside a clipped subtree (`Scroll`, `clip_children` containers) and for
//!   virtual-list rows. Ranges are ascending, non-overlapping and aligned to
//!   triangles; indices outside all clip ranges are drawn unscissored.
//!
//! Drawing order: nodes are walked in tree pre-order; all texture quads are
//! grouped by texture key (solid quads share the special `__white` texture),
//! then all glyph quads are grouped by atlas page. Overlay nodes (`Modal`,
//! `Tooltip`) are deferred and emitted after the normal layers in a second
//! pass (texture layer then text layer again). `build_into` reuses the
//! vertex/index/batch/scratch buffers, so repeated rebuilds perform no heap
//! allocations once warm.
//!
//! Clipping is rectangle scissor only: nested clips intersect their rects
//! (rounded-rect scissor is not modelled; radius is still applied to the
//! quad SDF). Quads wholly outside the current clip are culled before
//! emission (this is what keeps a scrolled list cheap).

use std::ops::Range;

use crate::layout::{resolved_style, UiLayout};
use crate::style::{Color, ResolvedStyle, TextAlign, TextWrap};
use crate::text::{ShapeRequest, TextRun, TextShaper};
use crate::tree::{ImageData, NodeId, NodeKind, UiNode, UiTree};
use crate::units::{Rect, UiScale};
use crate::fields::{ComboBoxData, EditBoxData, ProgressBarData};
use crate::widgets::{SliderData, VirtualListData};

/// Plain textured/9-slice quad (radius may be non-zero for the SDF SDF path).
pub const MODE_QUAD: u32 = 0;
/// Solid-colour quad using the 1x1 white texture (`__white`).
pub const MODE_SOLID: u32 = 1;
/// Glyph quad from the text atlas page.
pub const MODE_TEXT: u32 = 2;
/// Rounded quad rendered by the SDF pipeline: `UiVertex::radius` is the
/// corner radius in physical pixels (`> 0`). Solid backgrounds/borders/
/// highlights with a non-zero corner radius are emitted with this mode;
/// plain square quads stay [`MODE_SOLID`]. Texture batches never mix modes,
/// so a renderer can bind its SDF shader for `MODE_SDF` ranges.
pub const MODE_SDF: u32 = 3;
/// Texture key used by solid-colour quads.
pub const SOLID_TEXTURE: &str = "__white";
/// Sentinel for "no clip".
const NO_CLIP: u32 = u32::MAX;

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct UiVertex {
    /// Screen pixels, origin top-left.
    pub pos: [f32; 2],
    /// Normalized texture coordinates.
    pub uv: [f32; 2],
    /// Straight RGBA, 0..=1.
    pub color: [f32; 4],
    /// Corner radius in pixels (0 = square; non-zero for SDF rendering).
    pub radius: f32,
    /// One of [`MODE_QUAD`], [`MODE_SOLID`], [`MODE_TEXT`].
    pub mode: u32,
}

#[derive(Clone, Debug)]
pub struct TextureBatch {
    pub texture: String,
    pub index_range: Range<u32>,
}

#[derive(Clone, Debug)]
pub struct TextBatch {
    pub atlas_page: u32,
    pub index_range: Range<u32>,
}

/// One scissor range: all indices in `index_range` are clipped to `rect`
/// (physical pixels, top-left origin). `clips` are ascending, non-overlapping
/// and triangle-aligned.
#[derive(Clone, Debug, PartialEq)]
pub struct ClipRange {
    pub rect: Rect,
    pub index_range: Range<u32>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum TexKey {
    Solid,
    Texture(u32),
}

#[derive(Clone, Copy, Debug)]
struct TexQuad {
    slot: u32,
    clip: u32,
    pos: [f32; 2],
    size: [f32; 2],
    uv_min: [f32; 2],
    uv_max: [f32; 2],
    color: [f32; 4],
    radius: f32,
    mode: u32,
}

#[derive(Clone, Copy, Debug)]
struct GlyphQuad {
    page: u32,
    clip: u32,
    pos: [f32; 2],
    size: [f32; 2],
    uv_min: [f32; 2],
    uv_max: [f32; 2],
    color: [f32; 4],
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct DrawCacheKey {
    revision: u64,
    visual_revision: u64,
    viewport: [u32; 2],
    scale: u32,
}

/// Text drawing parameters (borrowed, so shaping/lookup stays alloc-free).
struct TextSpec<'a> {
    text: &'a str,
    family: &'a str,
    font_size: f32,
    weight: u32,
    color: Color,
    align: TextAlign,
    wrap: TextWrap,
    ellipsis: bool,
    max_lines: u32,
}

#[derive(Clone, Debug, Default)]
pub struct UiDrawList {
    pub vertices: Vec<UiVertex>,
    pub indices: Vec<u32>,
    pub texture_batches: Vec<TextureBatch>,
    pub text_batches: Vec<TextBatch>,
    /// Scissor ranges emitted for clipped subtrees (ascending, non-overlapping).
    pub clips: Vec<ClipRange>,
    pub warnings: Vec<String>,
    /// Number of emitted glyph quads.
    pub glyph_quads: usize,
    /// Number of emitted texture/solid/9-slice quads (excluding glyphs).
    pub quad_count: usize,
    /// Full rebuilds performed by [`UiDrawList::build_into`] /
    /// [`UiDrawList::build_cached`].
    pub build_count: u64,
    /// Calls served from the draw cache without rebuilding.
    pub build_cache_hits: u64,
    // Reusable scratch/pool storage (not part of the public contract).
    free_textures: Vec<String>,
    tex_keys: Vec<TexKey>,
    /// `(slot, mode)` groups of the current pass in first-appearance order:
    /// one texture batch per group so no batch mixes render modes.
    tex_groups: Vec<(u32, u32)>,
    tex_scratch: Vec<TexQuad>,
    glyph_scratch: Vec<GlyphQuad>,
    page_order: Vec<u32>,
    clip_rects: Vec<Rect>,
    open_clip: u32,
    overlay_scratch: Vec<NodeId>,
    draw_cache_key: Option<DrawCacheKey>,
}

impl UiDrawList {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn vertex_count(&self) -> usize {
        self.vertices.len()
    }

    pub fn index_count(&self) -> usize {
        self.indices.len()
    }

    pub fn triangle_count(&self) -> usize {
        self.indices.len() / 3
    }

    pub fn texture_batch_count(&self) -> usize {
        self.texture_batches.len()
    }

    pub fn text_batch_count(&self) -> usize {
        self.text_batches.len()
    }

    pub fn total_batch_count(&self) -> usize {
        self.texture_batches.len() + self.text_batches.len()
    }

    pub fn clip_count(&self) -> usize {
        self.clips.len()
    }

    /// Convenience constructor: builds into a fresh list.
    pub fn build(tree: &UiTree, layout: &UiLayout, shaper: &mut TextShaper) -> Self {
        let mut list = Self::default();
        list.build_into(tree, layout, shaper);
        list
    }

    /// Rebuild the draw list reusing all buffers. Steady-state rebuilds do
    /// not allocate.
    pub fn build_into(&mut self, tree: &UiTree, layout: &UiLayout, shaper: &mut TextShaper) {
        self.reset();
        self.build_count += 1;
        if self.tex_scratch.capacity() == 0 {
            let n = tree.len();
            self.tex_scratch.reserve(n);
            self.glyph_scratch.reserve(n * 8);
            self.vertices.reserve(n * 16);
            self.indices.reserve(n * 24);
            self.free_textures.reserve(64);
            self.texture_batches.reserve(64);
            self.text_batches.reserve(64);
            self.clips.reserve(16);
            self.clip_rects.reserve(16);
        }
        let root = tree.root();
        self.emit_node(tree, layout, shaper, root, None);
        self.finish_texture_layer(tree);
        self.finish_text_layer();

        // Overlay pass: Modal / Tooltip subtrees are drawn after the normal
        // layers (their texture layer, then their text layer).
        let mut overlays = std::mem::take(&mut self.overlay_scratch);
        overlays.clear();
        collect_overlays(tree, root, &mut overlays);
        if !overlays.is_empty() {
            self.begin_pass();
            for &id in &overlays {
                self.emit_node(tree, layout, shaper, id, None);
            }
            self.finish_texture_layer(tree);
            self.finish_text_layer();
        }
        self.overlay_scratch = overlays;

        if !shaper.warnings.is_empty() {
            self.warnings.extend(shaper.warnings.iter().cloned());
        }
    }

    /// Cached rebuild: skips the build when tree revision, visual revision,
    /// viewport and scale are unchanged. Returns `true` when rebuilt.
    pub fn build_cached(
        &mut self,
        tree: &UiTree,
        layout: &UiLayout,
        shaper: &mut TextShaper,
    ) -> bool {
        let key = DrawCacheKey {
            revision: tree.revision(),
            visual_revision: tree.visual_revision(),
            viewport: [layout.viewport[0].to_bits(), layout.viewport[1].to_bits()],
            scale: layout.scale.scale.to_bits(),
        };
        if self.draw_cache_key == Some(key) {
            self.build_cache_hits += 1;
            return false;
        }
        self.build_into(tree, layout, shaper);
        self.draw_cache_key = Some(key);
        true
    }

    /// Clear all emitted data while retaining buffer capacities and the batch
    /// string pool.
    pub fn reset(&mut self) {
        self.begin_pass();
        self.vertices.clear();
        self.indices.clear();
        self.warnings.clear();
        self.glyph_quads = 0;
        self.quad_count = 0;
        self.clips.clear();
        self.clip_rects.clear();
        self.open_clip = NO_CLIP;
        // Return texture batch names to the string pool (LIFO: reverse so
        // pop() hands them back in batch order without growing capacities).
        self.free_textures
            .extend(self.texture_batches.drain(..).map(|b| b.texture));
        self.free_textures.reverse();
        // Text batches hold index ranges into `indices`, so they must be
        // rebuilt with it (otherwise stale ranges from a previous build
        // accumulate and point past the new index buffer).
        self.text_batches.clear();
    }

    /// Prepare the per-layer scratch buffers for another emission pass
    /// (keeps emitted vertices/indices/batches/clips).
    fn begin_pass(&mut self) {
        self.tex_scratch.clear();
        self.tex_keys.clear();
        self.tex_groups.clear();
        self.glyph_scratch.clear();
        self.page_order.clear();
    }

    fn tex_slot(&mut self, tree: &UiTree, key: TexKey) -> u32 {
        for (i, k) in self.tex_keys.iter().enumerate() {
            let same = match (*k, key) {
                (TexKey::Solid, TexKey::Solid) => true,
                (TexKey::Texture(a), TexKey::Texture(b)) => {
                    let ta = tree
                        .nodes()
                        .get(a as usize)
                        .and_then(|n| n.image())
                        .map(|im| im.texture.as_str());
                    let tb = tree
                        .nodes()
                        .get(b as usize)
                        .and_then(|n| n.image())
                        .map(|im| im.texture.as_str());
                    ta.is_some() && ta == tb
                }
                _ => false,
            };
            if same {
                return i as u32;
            }
        }
        self.tex_keys.push(key);
        (self.tex_keys.len() - 1) as u32
    }

    fn intern_clip(&mut self, rect: Option<Rect>) -> u32 {
        let Some(r) = rect else { return NO_CLIP };
        if !r.is_finite() || r.w <= 0.0 || r.h <= 0.0 {
            return NO_CLIP;
        }
        for (i, c) in self.clip_rects.iter().enumerate() {
            if *c == r {
                return i as u32;
            }
        }
        self.clip_rects.push(r);
        (self.clip_rects.len() - 1) as u32
    }

    #[inline]
    fn clip_rect_of(&self, clip: u32) -> Option<Rect> {
        if clip == NO_CLIP {
            None
        } else {
            self.clip_rects.get(clip as usize).copied()
        }
    }

    fn push_tex_quad(
        &mut self,
        clip: u32,
        slot: u32,
        pos: [f32; 2],
        size: [f32; 2],
        uv_min: [f32; 2],
        uv_max: [f32; 2],
        color: Color,
        radius: f32,
        mode: u32,
    ) {
        let radius = if radius.is_finite() && radius > 0.0 {
            radius
        } else {
            0.0
        };
        // Solid quads with a corner radius go through the SDF path.
        let mode = if mode == MODE_SOLID && radius > 0.0 {
            MODE_SDF
        } else {
            mode
        };
        if !(size[0] > 0.0 && size[1] > 0.0) {
            return;
        }
        if !pos[0].is_finite() || !pos[1].is_finite() {
            return;
        }
        if color.a <= 0.0 {
            return;
        }
        if let Some(c) = self.clip_rect_of(clip) {
            let qr = Rect::new(pos[0], pos[1], size[0], size[1]);
            if qr.intersect(&c).is_none() {
                return;
            }
        }
        self.tex_scratch.push(TexQuad {
            slot,
            clip,
            pos,
            size,
            uv_min,
            uv_max,
            color: color.to_array(),
            radius,
            mode,
        });
    }

    fn push_glyph_quad(
        &mut self,
        clip: u32,
        page: u32,
        pos: [f32; 2],
        size: [f32; 2],
        uv_min: [f32; 2],
        uv_max: [f32; 2],
        color: Color,
    ) {
        if !(size[0] > 0.0 && size[1] > 0.0) {
            return;
        }
        if !pos[0].is_finite() || !pos[1].is_finite() {
            return;
        }
        if color.a <= 0.0 {
            return;
        }
        if let Some(c) = self.clip_rect_of(clip) {
            let qr = Rect::new(pos[0], pos[1], size[0], size[1]);
            if qr.intersect(&c).is_none() {
                return;
            }
        }
        self.glyph_scratch.push(GlyphQuad {
            page,
            clip,
            pos,
            size,
            uv_min,
            uv_max,
            color: color.to_array(),
        });
        if !self.page_order.contains(&page) {
            self.page_order.push(page);
        }
    }

    fn track_clip(&mut self, clip: u32, start: u32, end: u32) {
        if clip == self.open_clip {
            if clip != NO_CLIP {
                if let Some(last) = self.clips.last_mut() {
                    last.index_range.end = end;
                }
            }
            return;
        }
        self.open_clip = clip;
        if clip != NO_CLIP {
            if let Some(rect) = self.clip_rect_of(clip) {
                self.clips.push(ClipRange {
                    rect,
                    index_range: start..end,
                });
            }
        }
    }

    fn emit_node(
        &mut self,
        tree: &UiTree,
        layout: &UiLayout,
        shaper: &mut TextShaper,
        id: NodeId,
        clip: Option<Rect>,
    ) {
        if !layout.is_visible(id) {
            return;
        }
        let node = &tree.nodes()[id.index()];
        let style = resolved_style(tree, node, layout);
        let rect = layout.rect(id);
        let scale = &layout.scale;
        let clip_id = self.intern_clip(clip);

        let clips_children =
            node.clip_children || matches!(node.kind, NodeKind::Scroll(_));
        let child_clip: Option<Rect> = if clips_children {
            match clip {
                Some(outer) => outer.intersect(&rect),
                None => Some(rect),
            }
        } else {
            clip
        };
        let skip_children = clips_children && child_clip.is_none();

        match &node.kind {
            NodeKind::View => {
                self.emit_box(tree, &style, rect, scale, clip_id);
                if !skip_children {
                    self.emit_children(tree, layout, shaper, node, child_clip);
                }
            }
            NodeKind::Button(label) => {
                self.emit_box(tree, &style, rect, scale, clip_id);
                self.emit_highlight(tree, node, rect, scale.dp(style.radius.max(0.0)), clip_id);
                if !skip_children {
                    self.emit_children(tree, layout, shaper, node, child_clip);
                }
                if !label.is_empty() || !node.runs.is_empty() {
                    let content = content_rect(rect, &style, scale);
                    self.emit_text(layout, shaper, node, &style, content, true, clip_id);
                }
            }
            NodeKind::Text(text) => {
                if !text.is_empty() || !node.runs.is_empty() {
                    let content = content_rect(rect, &style, scale);
                    self.emit_text(layout, shaper, node, &style, content, false, clip_id);
                }
                if !skip_children {
                    self.emit_children(tree, layout, shaper, node, child_clip);
                }
            }
            NodeKind::Image(img) => {
                self.emit_image(tree, id, img, rect, scale, clip_id);
                if !skip_children {
                    self.emit_children(tree, layout, shaper, node, child_clip);
                }
            }
            NodeKind::Spacer => {
                if !skip_children {
                    self.emit_children(tree, layout, shaper, node, child_clip);
                }
            }
            NodeKind::Scroll(data) => {
                self.emit_box(tree, &style, rect, scale, clip_id);
                if !skip_children {
                    self.emit_children(tree, layout, shaper, node, child_clip);
                }
                self.emit_scrollbar(tree, layout, data, style.border.is_some(), rect, node, clip_id);
            }
            NodeKind::VirtualList(data) => {
                self.emit_box(tree, &style, rect, scale, clip_id);
                self.emit_highlight(
                    tree,
                    node,
                    rect,
                    scale.dp(style.radius.max(0.0)),
                    clip_id,
                );
                self.emit_virtual_list(tree, layout, shaper, node, data, &style, rect, clip_id);
            }
            NodeKind::Slider(data) => {
                self.emit_box(tree, &style, rect, scale, clip_id);
                self.emit_slider(tree, layout, node, data, rect, clip_id);
                self.emit_highlight(tree, node, rect, scale.dp(style.radius.max(0.0)), clip_id);
            }
            NodeKind::Checkbox(data) => {
                self.emit_box(tree, &style, rect, scale, clip_id);
                self.emit_checkbox(tree, layout, shaper, node, data, &style, rect, clip_id);
                self.emit_highlight(tree, node, rect, scale.dp(style.radius.max(0.0)), clip_id);
            }
            NodeKind::Tabs(data) => {
                self.emit_box(tree, &style, rect, scale, clip_id);
                self.emit_tabs(tree, layout, shaper, node, data, &style, rect, clip_id);
                self.emit_highlight(tree, node, rect, scale.dp(style.radius.max(0.0)), clip_id);
            }
            NodeKind::EditBox(data) => {
                self.emit_box(tree, &style, rect, scale, clip_id);
                self.emit_edit_box(tree, layout, shaper, node, data, &style, rect, clip_id);
                self.emit_highlight(tree, node, rect, scale.dp(style.radius.max(0.0)), clip_id);
            }
            NodeKind::ComboBox(data) => {
                self.emit_box(tree, &style, rect, scale, clip_id);
                self.emit_combo_box(tree, layout, shaper, node, data, &style, rect, clip_id);
                self.emit_highlight(tree, node, rect, scale.dp(style.radius.max(0.0)), clip_id);
            }
            NodeKind::ProgressBar(data) => {
                self.emit_box(tree, &style, rect, scale, clip_id);
                self.emit_progress_bar(tree, layout, shaper, node, data, &style, rect, clip_id);
            }
            NodeKind::Modal(data) => {
                // Backdrop (optionally faded via `anim_t`).
                let alpha = if data.animated {
                    node.anim_t.clamp(0.0, 1.0)
                } else {
                    1.0
                };
                let bg = data.backdrop.with_alpha(data.backdrop.a * alpha);
                if bg.a > 0.0 {
                    let slot = self.tex_slot(tree, TexKey::Solid);
                    self.push_tex_quad(
                        clip_id,
                        slot,
                        [rect.x, rect.y],
                        [rect.w, rect.h],
                        [0.0, 0.0],
                        [1.0, 1.0],
                        bg,
                        0.0,
                        MODE_SOLID,
                    );
                }
                self.emit_box(tree, &style, rect, scale, clip_id);
                if !skip_children {
                    self.emit_children(tree, layout, shaper, node, child_clip);
                }
            }
            NodeKind::Tooltip(data) => {
                self.emit_box(tree, &style, rect, scale, clip_id);
                if !data.text.is_empty() {
                    let content = content_rect(rect, &style, scale);
                    let spec = TextSpec {
                        text: &data.text,
                        family: style.family,
                        font_size: style.font_size,
                        weight: style.font_weight,
                        color: style.text_color,
                        align: style.text_align,
                        wrap: style.line_wrap,
                        ellipsis: style.ellipsis,
                        max_lines: style.max_lines,
                    };
                    self.emit_text_spec(layout, shaper, &spec, content, true, clip_id);
                }
                if !skip_children {
                    self.emit_children(tree, layout, shaper, node, child_clip);
                }
            }
        }
    }

    fn emit_children(
        &mut self,
        tree: &UiTree,
        layout: &UiLayout,
        shaper: &mut TextShaper,
        node: &UiNode,
        clip: Option<Rect>,
    ) {
        for &child in &node.children {
            if tree.nodes()[child.index()].kind.is_overlay() {
                continue;
            }
            self.emit_node(tree, layout, shaper, child, clip);
        }
    }

    fn emit_highlight(
        &mut self,
        tree: &UiTree,
        node: &UiNode,
        rect: Rect,
        radius_px: f32,
        clip: u32,
    ) {
        let a = node.anim_t;
        if a <= 0.001 {
            return;
        }
        let base = if matches!(node.state, crate::style::State::Pressed) {
            0.16
        } else {
            0.10
        };
        let color = Color::WHITE.with_alpha(base * a.clamp(0.0, 1.0));
        let slot = self.tex_slot(tree, TexKey::Solid);
        self.push_tex_quad(
            clip,
            slot,
            [rect.x, rect.y],
            [rect.w, rect.h],
            [0.0, 0.0],
            [1.0, 1.0],
            color,
            radius_px,
            MODE_SOLID,
        );
    }

    fn emit_box(
        &mut self,
        tree: &UiTree,
        style: &ResolvedStyle<'_>,
        rect: Rect,
        scale: &UiScale,
        clip: u32,
    ) {
        if let Some(bg) = style.background {
            if !bg.is_transparent() {
                let slot = self.tex_slot(tree, TexKey::Solid);
                self.push_tex_quad(
                    clip,
                    slot,
                    [rect.x, rect.y],
                    [rect.w, rect.h],
                    [0.0, 0.0],
                    [1.0, 1.0],
                    bg,
                    scale.dp(style.radius.max(0.0)),
                    MODE_SOLID,
                );
            }
        }
        if let Some(border) = style.border {
            let bw = scale.dp(border.width.max(0.0));
            if bw > 0.01 && !border.color.is_transparent() && rect.w > 0.0 && rect.h > 0.0 {
                self.push_outline(tree, rect, border.color, bw, clip);
            }
        }
    }

    fn push_outline(
        &mut self,
        tree: &UiTree,
        rect: Rect,
        color: Color,
        bw: f32,
        clip: u32,
    ) {
        if bw <= 0.01 || color.a <= 0.0 || rect.w <= 0.0 || rect.h <= 0.0 {
            return;
        }
        let slot = self.tex_slot(tree, TexKey::Solid);
        let (x, y, w, h) = (rect.x, rect.y, rect.w, rect.h);
        let bh = bw.min(h);
        self.push_tex_quad(clip, slot, [x, y], [w, bh], [0.0, 0.0], [1.0, 1.0], color, 0.0, MODE_SOLID);
        self.push_tex_quad(
            clip,
            slot,
            [x, y + h - bh],
            [w, bh],
            [0.0, 0.0],
            [1.0, 1.0],
            color,
            0.0,
            MODE_SOLID,
        );
        let inner_h = (h - 2.0 * bh).max(0.0);
        if inner_h > 0.0 {
            let bwl = bw.min(w);
            self.push_tex_quad(
                clip,
                slot,
                [x, y + bh],
                [bwl, inner_h],
                [0.0, 0.0],
                [1.0, 1.0],
                color,
                0.0,
                MODE_SOLID,
            );
            self.push_tex_quad(
                clip,
                slot,
                [x + w - bwl, y + bh],
                [bwl, inner_h],
                [0.0, 0.0],
                [1.0, 1.0],
                color,
                0.0,
                MODE_SOLID,
            );
        }
    }

    fn emit_image(
        &mut self,
        tree: &UiTree,
        node_id: NodeId,
        img: &ImageData,
        rect: Rect,
        scale: &UiScale,
        clip: u32,
    ) {
        if img.texture.is_empty() || rect.w <= 0.0 || rect.h <= 0.0 {
            return;
        }
        let color = img.tint.unwrap_or(Color::WHITE);
        if color.is_transparent() {
            return;
        }
        let slot = self.tex_slot(tree, TexKey::Texture(node_id.0));
        let mut buf = [([0.0f32; 2], [0.0f32; 2], [0.0f32; 2], [0.0f32; 2]); 9];
        let n = nine_slice_quads_into(rect, img.texture_size, img.nine_slice, scale, &mut buf);
        for q in buf.iter().take(n) {
            self.push_tex_quad(clip, slot, q.0, q.1, q.2, q.3, color, 0.0, MODE_QUAD);
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn emit_text(
        &mut self,
        layout: &UiLayout,
        shaper: &mut TextShaper,
        node: &UiNode,
        style: &ResolvedStyle<'_>,
        content: Rect,
        center_vertical: bool,
        clip: u32,
    ) {
        let Some(text) = node.text() else { return };
        let spec = TextSpec {
            text,
            family: style.family,
            font_size: style.font_size,
            weight: style.font_weight,
            color: style.text_color,
            align: style.text_align,
            wrap: style.line_wrap,
            ellipsis: style.ellipsis,
            max_lines: style.max_lines,
        };
        if node.runs.is_empty() {
            self.emit_text_spec(layout, shaper, &spec, content, center_vertical, clip);
        } else {
            self.emit_text_runs(
                layout,
                shaper,
                &spec,
                &node.runs,
                content,
                center_vertical,
                clip,
            );
        }
    }

    fn emit_text_spec(
        &mut self,
        layout: &UiLayout,
        shaper: &mut TextShaper,
        spec: &TextSpec<'_>,
        content: Rect,
        center_vertical: bool,
        clip: u32,
    ) {
        if spec.color.a <= 0.0 || content.w <= 0.0 || spec.text.is_empty() {
            return;
        }
        let scale = &layout.scale;
        let px = scale.dp(spec.font_size);
        let wrap = spec.wrap == TextWrap::Wrap;
        let max_width = if wrap || spec.ellipsis {
            Some(content.w).filter(|w| *w > 0.5)
        } else {
            None
        };
        let id = shaper.shape(&ShapeRequest {
            text: spec.text,
            family: spec.family,
            px,
            weight: spec.weight,
            wrap,
            max_width,
            ellipsis: spec.ellipsis,
            max_lines: spec.max_lines,
        });
        self.emit_shaped_glyphs(
            shaper,
            id,
            content,
            spec.align,
            center_vertical,
            spec.color,
            clip,
        );
    }

    /// Emit rich-text runs: shaped as one ranged paragraph, glyph colour from
    /// `ShapedGlyph::color` (falling back to the node's `text_color`).
    #[allow(clippy::too_many_arguments)]
    fn emit_text_runs(
        &mut self,
        layout: &UiLayout,
        shaper: &mut TextShaper,
        spec: &TextSpec<'_>,
        runs: &[TextRun],
        content: Rect,
        center_vertical: bool,
        clip: u32,
    ) {
        if content.w <= 0.0 || spec.text.is_empty() {
            return;
        }
        let scale = &layout.scale;
        let px = scale.dp(spec.font_size);
        let wrap = spec.wrap == TextWrap::Wrap;
        let max_width = if wrap || spec.ellipsis {
            Some(content.w).filter(|w| *w > 0.5)
        } else {
            None
        };
        let id = shaper.shape_runs(
            &ShapeRequest {
                text: spec.text,
                family: spec.family,
                px,
                weight: spec.weight,
                wrap,
                max_width,
                ellipsis: spec.ellipsis,
                max_lines: spec.max_lines,
            },
            runs,
        );
        self.emit_shaped_glyphs(
            shaper,
            id,
            content,
            spec.align,
            center_vertical,
            spec.color,
            clip,
        );
    }

    #[allow(clippy::too_many_arguments)]
    fn emit_shaped_glyphs(
        &mut self,
        shaper: &mut TextShaper,
        id: u32,
        content: Rect,
        align: TextAlign,
        center_vertical: bool,
        base_color: Color,
        clip: u32,
    ) {
        let total_height = shaper.shaped(id).height;
        let glyph_count = shaper.shaped(id).glyphs.len();
        let y_start = content.y
            + if center_vertical {
                ((content.h - total_height) * 0.5).max(0.0)
            } else {
                0.0
            };
        for i in 0..glyph_count {
            let g = shaper.shaped(id).glyphs[i];
            let line_width = shaper
                .shaped(id)
                .lines
                .get(g.line as usize)
                .map(|l| l.width)
                .unwrap_or(0.0);
            let line_x = content.x
                + match align {
                    TextAlign::Left => 0.0,
                    TextAlign::Center => (content.w - line_width) * 0.5,
                    TextAlign::Right => content.w - line_width,
                };
            let info = shaper.glyph_info(g.font_id, g.px_q, g.glyph_id);
            if info.bitmap_size[0] <= 0.0 || info.bitmap_size[1] <= 0.0 {
                continue;
            }
            let pos = [
                line_x + g.x + info.offset[0],
                y_start + g.y + info.offset[1],
            ];
            let color = g.color.unwrap_or(base_color);
            self.push_glyph_quad(
                clip,
                info.page,
                pos,
                info.bitmap_size,
                info.uv_min,
                info.uv_max,
                color,
            );
        }
    }

    fn emit_slider(
        &mut self,
        tree: &UiTree,
        layout: &UiLayout,
        node: &UiNode,
        data: &SliderData,
        rect: Rect,
        clip: u32,
    ) {
        let t = &tree.theme().tokens;
        let scale = &layout.scale;
        let state = node.state;
        let disabled = state == crate::style::State::Disabled;
        let fill_color = match state {
            crate::style::State::Disabled => t.disabled_bg,
            crate::style::State::Pressed => t.primary_pressed,
            crate::style::State::Hover => t.primary_hover,
            _ => t.primary,
        };
        let thumb_color = match state {
            crate::style::State::Disabled => t.disabled_text,
            crate::style::State::Pressed => t.primary_hover,
            crate::style::State::Hover => Color::WHITE,
            _ => t.text,
        };
        let track_h = scale.dp(6.0);
        let thumb_r = scale.dp(9.0);
        if rect.h < thumb_r * 2.0 || rect.w < thumb_r * 4.0 {
            return;
        }
        let cy = rect.y + rect.h * 0.5;
        let x0 = rect.x + thumb_r;
        let x1 = rect.right() - thumb_r;
        let track_y = cy - track_h * 0.5;
        let slot = self.tex_slot(tree, TexKey::Solid);
        let track = if disabled { t.disabled_bg } else { t.border };
        self.push_tex_quad(
            clip,
            slot,
            [x0, track_y],
            [x1 - x0, track_h],
            [0.0, 0.0],
            [1.0, 1.0],
            track,
            track_h * 0.5,
            MODE_SOLID,
        );
        let frac = data.fraction();
        let fw = (x1 - x0) * frac;
        if fw > 0.0 && !disabled {
            self.push_tex_quad(
                clip,
                slot,
                [x0, track_y],
                [fw, track_h],
                [0.0, 0.0],
                [1.0, 1.0],
                fill_color,
                track_h * 0.5,
                MODE_SOLID,
            );
        }
        let cx = x0 + fw;
        self.push_tex_quad(
            clip,
            slot,
            [cx - thumb_r, cy - thumb_r],
            [thumb_r * 2.0, thumb_r * 2.0],
            [0.0, 0.0],
            [1.0, 1.0],
            thumb_color,
            thumb_r,
            MODE_SOLID,
        );
    }

    #[allow(clippy::too_many_arguments)]
    fn emit_checkbox(
        &mut self,
        tree: &UiTree,
        layout: &UiLayout,
        shaper: &mut TextShaper,
        node: &UiNode,
        data: &crate::widgets::CheckboxData,
        style: &ResolvedStyle<'_>,
        rect: Rect,
        clip: u32,
    ) {
        let t = &tree.theme().tokens;
        let scale = &layout.scale;
        let state = node.state;
        let disabled = state == crate::style::State::Disabled;
        let box_sz = scale.dp(18.0);
        let gap = scale.dp(8.0);
        if rect.h < box_sz {
            return;
        }
        let bx = rect.x + scale.dp(2.0);
        let by = rect.y + (rect.h - box_sz) * 0.5;
        let box_rect = Rect::new(bx, by, box_sz, box_sz);
        let slot = self.tex_slot(tree, TexKey::Solid);
        let fill = if data.checked {
            match state {
                crate::style::State::Disabled => t.disabled_bg,
                crate::style::State::Hover => t.primary_hover,
                crate::style::State::Pressed => t.primary_pressed,
                _ => t.primary,
            }
        } else if matches!(state, crate::style::State::Hover) {
            t.surface_alt
        } else {
            t.surface
        };
        self.push_tex_quad(
            clip,
            slot,
            [box_rect.x, box_rect.y],
            [box_rect.w, box_rect.h],
            [0.0, 0.0],
            [1.0, 1.0],
            fill,
            scale.dp(t.radius_small),
            MODE_SOLID,
        );
        let border_color = if disabled {
            t.disabled_bg
        } else if data.checked {
            t.primary_hover
        } else {
            t.border
        };
        self.push_outline(tree, box_rect, border_color, scale.dp(1.0), clip);
        if data.checked {
            let mark = box_rect.inset(
                scale.dp(4.0),
                scale.dp(4.0),
                scale.dp(4.0),
                scale.dp(4.0),
            );
            let mark_color = if disabled { t.disabled_text } else { t.background };
            self.push_tex_quad(
                clip,
                slot,
                [mark.x, mark.y],
                [mark.w, mark.h],
                [0.0, 0.0],
                [1.0, 1.0],
                mark_color,
                scale.dp(2.0),
                MODE_SOLID,
            );
        }
        if !data.label.is_empty() {
            let label_rect = Rect::new(
                bx + box_sz + gap,
                rect.y,
                (rect.right() - (bx + box_sz + gap)).max(0.0),
                rect.h,
            );
            let spec = TextSpec {
                text: &data.label,
                family: style.family,
                font_size: style.font_size,
                weight: style.font_weight,
                color: style.text_color,
                align: TextAlign::Left,
                wrap: TextWrap::NoWrap,
                ellipsis: true,
                max_lines: 0,
            };
            self.emit_text_spec(layout, shaper, &spec, label_rect, true, clip);
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn emit_tabs(
        &mut self,
        tree: &UiTree,
        layout: &UiLayout,
        shaper: &mut TextShaper,
        node: &UiNode,
        data: &crate::widgets::TabsData,
        style: &ResolvedStyle<'_>,
        rect: Rect,
        clip: u32,
    ) {
        let t = &tree.theme().tokens;
        let scale = &layout.scale;
        let n = data.tabs.len();
        if n == 0 || rect.w <= 0.0 || rect.h <= 0.0 {
            return;
        }
        let disabled = node.state == crate::style::State::Disabled;
        let tab_w = rect.w / n as f32;
        let slot = self.tex_slot(tree, TexKey::Solid);
        for i in 0..n {
            let r = Rect::new(rect.x + tab_w * i as f32, rect.y, tab_w, rect.h);
            let active = i as u32 == data.active;
            let hovered = data.hover == Some(i as u32);
            let bg = if active {
                if disabled {
                    t.disabled_bg
                } else if hovered {
                    t.primary_hover
                } else {
                    t.primary
                }
            } else if disabled {
                t.surface
            } else if hovered {
                t.surface
            } else {
                t.surface_alt
            };
            self.push_tex_quad(
                clip,
                slot,
                [r.x, r.y],
                [r.w, r.h],
                [0.0, 0.0],
                [1.0, 1.0],
                bg,
                scale.dp(t.radius_small),
                MODE_SOLID,
            );
            let color = if active {
                t.background
            } else if disabled {
                t.disabled_text
            } else {
                t.text
            };
            let spec = TextSpec {
                text: &data.tabs[i],
                family: style.family,
                font_size: style.font_size,
                weight: style.font_weight,
                color,
                align: TextAlign::Center,
                wrap: TextWrap::NoWrap,
                ellipsis: true,
                max_lines: 0,
            };
            let content = r.inset(scale.dp(4.0), 0.0, scale.dp(4.0), 0.0);
            self.emit_text_spec(layout, shaper, &spec, content, true, clip);
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn emit_virtual_list(
        &mut self,
        tree: &UiTree,
        layout: &UiLayout,
        shaper: &mut TextShaper,
        node: &UiNode,
        data: &VirtualListData,
        style: &ResolvedStyle<'_>,
        rect: Rect,
        outer_clip: u32,
    ) {
        let t = &tree.theme().tokens;
        let scale = layout.scale.scale;
        let m = data.metrics(rect, scale);
        if m.total_rows == 0 || rect.h <= 0.0 || rect.w <= 0.0 {
            return;
        }
        let eff = match self.clip_rect_of(outer_clip) {
            Some(outer) => outer.intersect(&rect),
            None => Some(rect),
        };
        let Some(eff) = eff else { return };
        let row_clip = self.intern_clip(Some(eff));
        let pad = scale * 8.0;
        let disabled = node.state == crate::style::State::Disabled;
        for row in m.first_row..m.last_row {
            let y = rect.y + row as f32 * m.row_height_px - m.offset_px;
            if y + m.row_height_px <= eff.y || y >= eff.bottom() {
                continue;
            }
            let rr = Rect::new(rect.x, y, rect.w, m.row_height_px);
            let is_sel = data.selected == Some(row as u32);
            let is_hover = data.hover == Some(row as u32);
            let bg = if is_sel {
                t.primary_pressed
            } else if is_hover {
                t.surface_alt
            } else if row % 2 == 1 {
                t.surface_alt.with_alpha(0.35)
            } else {
                Color::TRANSPARENT
            };
            if bg.a > 0.0 {
                let slot = self.tex_slot(tree, TexKey::Solid);
                self.push_tex_quad(
                    row_clip,
                    slot,
                    [rr.x, rr.y],
                    [rr.w, rr.h],
                    [0.0, 0.0],
                    [1.0, 1.0],
                    bg,
                    0.0,
                    MODE_SOLID,
                );
            }
            let label = &data.items[row];
            if label.is_empty() {
                continue;
            }
            let color = if is_sel {
                t.background
            } else if disabled {
                t.disabled_text
            } else {
                t.text
            };
            let spec = TextSpec {
                text: label,
                family: style.family,
                font_size: data.font_size,
                weight: 400,
                color,
                align: TextAlign::Left,
                wrap: TextWrap::NoWrap,
                ellipsis: true,
                max_lines: 1,
            };
            let content = Rect::new(rr.x + pad, rr.y, (rr.w - pad * 2.0).max(0.0), rr.h);
            self.emit_text_spec(layout, shaper, &spec, content, true, row_clip);
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn emit_scrollbar(
        &mut self,
        tree: &UiTree,
        layout: &UiLayout,
        data: &crate::widgets::ScrollData,
        _has_border: bool,
        rect: Rect,
        node: &UiNode,
        clip: u32,
    ) {
        if !data.scrollbar {
            return;
        }
        let id = node.id;
        let t = &tree.theme().tokens;
        let scale = &layout.scale;
        let bar = scale.dp(4.0);
        let inset = scale.dp(2.0);
        let thumb_color = if data.dragging {
            t.text
        } else {
            t.text_muted
        };
        let slot = self.tex_slot(tree, TexKey::Solid);
        if data.horizontal {
            let content_w = layout.scroll_content_x(id);
            if content_w <= rect.w + 0.5 || rect.w <= 0.0 {
                return;
            }
            let track = Rect::new(
                rect.x + inset,
                rect.bottom() - bar - inset,
                (rect.w - inset * 2.0).max(0.0),
                bar,
            );
            if track.w <= 0.0 {
                return;
            }
            let frac = (rect.w / content_w).clamp(0.0, 1.0);
            let thumb_w = (track.w * frac).max(scale.dp(12.0)).min(track.w);
            let max_off = (content_w - rect.w).max(0.0);
            let t_off = if max_off > 0.0 {
                (layout.scroll_offset_x(id) / max_off).clamp(0.0, 1.0)
            } else {
                0.0
            };
            let thumb_x = track.x + (track.w - thumb_w) * t_off;
            self.push_tex_quad(
                clip,
                slot,
                [track.x, track.y],
                [track.w, track.h],
                [0.0, 0.0],
                [1.0, 1.0],
                t.border.with_alpha(0.30),
                bar * 0.5,
                MODE_SOLID,
            );
            self.push_tex_quad(
                clip,
                slot,
                [thumb_x, track.y],
                [thumb_w, track.h],
                [0.0, 0.0],
                [1.0, 1.0],
                thumb_color,
                bar * 0.5,
                MODE_SOLID,
            );
            return;
        }
        let content_h = layout.scroll_content(id);
        if content_h <= rect.h + 0.5 || rect.h <= 0.0 {
            return;
        }
        let track = Rect::new(
            rect.right() - bar - inset,
            rect.y + inset,
            bar,
            (rect.h - inset * 2.0).max(0.0),
        );
        if track.h <= 0.0 {
            return;
        }
        let frac = (rect.h / content_h).clamp(0.0, 1.0);
        let thumb_h = (track.h * frac).max(scale.dp(12.0)).min(track.h);
        let max_off = (content_h - rect.h).max(0.0);
        let t_off = if max_off > 0.0 {
            (layout.scroll_offset(id) / max_off).clamp(0.0, 1.0)
        } else {
            0.0
        };
        let thumb_y = track.y + (track.h - thumb_h) * t_off;
        self.push_tex_quad(
            clip,
            slot,
            [track.x, track.y],
            [track.w, track.h],
            [0.0, 0.0],
            [1.0, 1.0],
            t.border.with_alpha(0.30),
            bar * 0.5,
            MODE_SOLID,
        );
        self.push_tex_quad(
            clip,
            slot,
            [track.x, thumb_y],
            [track.w, thumb_h],
            [0.0, 0.0],
            [1.0, 1.0],
            thumb_color,
            bar * 0.5,
            MODE_SOLID,
        );
    }

    fn finish_texture_layer(&mut self, tree: &UiTree) {
        // Group quads by (texture slot, vertex mode) in first-appearance order
        // so each emitted batch has a single texture and a single render mode
        // (plain vs SDF), while batch order still follows emission order.
        let count = self.tex_scratch.len();
        for qi in 0..count {
            let q = self.tex_scratch[qi];
            let group = (q.slot, q.mode);
            if !self.tex_groups.contains(&group) {
                self.tex_groups.push(group);
            }
        }
        let groups = self.tex_groups.len();
        for gi in 0..groups {
            let (slot, mode) = self.tex_groups[gi];
            let key = self.tex_keys[slot as usize];
            let start = self.indices.len() as u32;
            for qi in 0..count {
                let q = self.tex_scratch[qi];
                if q.slot == slot && q.mode == mode {
                    let qstart = self.indices.len() as u32;
                    push_quad(
                        &mut self.vertices,
                        &mut self.indices,
                        q.pos,
                        q.size,
                        q.uv_min,
                        q.uv_max,
                        q.color,
                        q.radius,
                        q.mode,
                    );
                    let qend = self.indices.len() as u32;
                    self.track_clip(q.clip, qstart, qend);
                    self.quad_count += 1;
                }
            }
            let end = self.indices.len() as u32;
            if end > start {
                let name: &str = match key {
                    TexKey::Solid => SOLID_TEXTURE,
                    TexKey::Texture(node_idx) => tree
                        .nodes()
                        .get(node_idx as usize)
                        .and_then(|n| n.image())
                        .map(|img| img.texture.as_str())
                        .unwrap_or(SOLID_TEXTURE),
                };
                let mut s = self.free_textures.pop().unwrap_or_default();
                s.clear();
                s.push_str(name);
                self.texture_batches.push(TextureBatch {
                    texture: s,
                    index_range: start..end,
                });
            }
        }
    }

    fn finish_text_layer(&mut self) {
        let pages = self.page_order.len();
        for pi in 0..pages {
            let page = self.page_order[pi];
            let start = self.indices.len() as u32;
            let count = self.glyph_scratch.len();
            for gi in 0..count {
                let q = self.glyph_scratch[gi];
                if q.page == page {
                    let qstart = self.indices.len() as u32;
                    push_quad(
                        &mut self.vertices,
                        &mut self.indices,
                        q.pos,
                        q.size,
                        q.uv_min,
                        q.uv_max,
                        q.color,
                        0.0,
                        MODE_TEXT,
                    );
                    let qend = self.indices.len() as u32;
                    self.track_clip(q.clip, qstart, qend);
                    self.glyph_quads += 1;
                }
            }
            let end = self.indices.len() as u32;
            if end > start {
                self.text_batches.push(TextBatch {
                    atlas_page: page,
                    index_range: start..end,
                });
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn emit_edit_box(
        &mut self,
        tree: &UiTree,
        layout: &UiLayout,
        shaper: &mut TextShaper,
        node: &UiNode,
        data: &EditBoxData,
        style: &ResolvedStyle<'_>,
        rect: Rect,
        clip: u32,
    ) {
        let t = &tree.theme().tokens;
        let scale = &layout.scale;
        if rect.w <= 0.0 || rect.h <= 0.0 {
            return;
        }
        let disabled = node.state == crate::style::State::Disabled;
        let focused = tree.focused() == Some(node.id) && !disabled;
        let content = content_rect(rect, style, scale);
        if content.w <= 0.0 || content.h <= 0.0 {
            return;
        }
        let px = scale.dp(style.font_size);
        let caret_w = scale.dp(1.5);
        let caret = data.clamped_cursor();
        // Horizontal scroll: keep the caret inside the content box.
        let prefix_w = if caret > 0 {
            let id = shaper.shape(&ShapeRequest {
                text: &data.text[..caret],
                family: style.family,
                px,
                weight: style.font_weight,
                wrap: false,
                max_width: None,
                ellipsis: false,
                max_lines: 0,
            });
            let w = shaper.shaped(id).width;
            if w.is_finite() {
                w.max(0.0)
            } else {
                0.0
            }
        } else {
            0.0
        };
        let scroll = (prefix_w + caret_w - content.w).clamp(0.0, prefix_w);
        let eff = match self.clip_rect_of(clip) {
            Some(outer) => outer.intersect(&content),
            None => Some(content),
        };
        let Some(eff) = eff else { return };
        let inner_clip = self.intern_clip(Some(eff));
        // Text, or the muted placeholder while the text is empty.
        let (text, color) = if data.text.is_empty() {
            (
                data.placeholder.as_str(),
                if disabled {
                    t.disabled_text
                } else {
                    t.text_muted
                },
            )
        } else {
            (data.text.as_str(), style.text_color)
        };
        if !text.is_empty() {
            let spec = TextSpec {
                text,
                family: style.family,
                font_size: style.font_size,
                weight: style.font_weight,
                color,
                align: TextAlign::Left,
                wrap: TextWrap::NoWrap,
                ellipsis: false,
                max_lines: 0,
            };
            let area = Rect::new(content.x - scroll, content.y, content.w + scroll, content.h);
            self.emit_text_spec(layout, shaper, &spec, area, true, inner_clip);
        }
        if focused && data.cursor_visible() {
            let slot = self.tex_slot(tree, TexKey::Solid);
            let x_max = (content.right() - caret_w).max(content.x);
            let x = (content.x + prefix_w - scroll).clamp(content.x, x_max);
            let h = content.h.min(px * 1.2);
            let y = content.y + (content.h - h) * 0.5;
            self.push_tex_quad(
                inner_clip,
                slot,
                [x, y],
                [caret_w, h],
                [0.0, 0.0],
                [1.0, 1.0],
                style.text_color,
                0.0,
                MODE_SOLID,
            );
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn emit_combo_box(
        &mut self,
        tree: &UiTree,
        layout: &UiLayout,
        shaper: &mut TextShaper,
        node: &UiNode,
        data: &ComboBoxData,
        style: &ResolvedStyle<'_>,
        rect: Rect,
        clip: u32,
    ) {
        let t = &tree.theme().tokens;
        let scale = &layout.scale;
        if rect.w <= 0.0 || rect.h <= 0.0 {
            return;
        }
        let disabled = node.state == crate::style::State::Disabled;
        let content = content_rect(rect, style, scale);
        let indicator = scale.dp(9.0);
        let gap = scale.dp(6.0);
        // Closed box: selected label.
        let label_rect = Rect::new(
            content.x,
            content.y,
            (content.w - indicator - gap).max(0.0),
            content.h,
        );
        if let Some(label) = data.selected_text() {
            if !label.is_empty() && label_rect.w > 0.0 {
                let spec = TextSpec {
                    text: label,
                    family: style.family,
                    font_size: style.font_size,
                    weight: style.font_weight,
                    color: style.text_color,
                    align: TextAlign::Left,
                    wrap: TextWrap::NoWrap,
                    ellipsis: true,
                    max_lines: 1,
                };
                self.emit_text_spec(layout, shaper, &spec, label_rect, true, clip);
            }
        }
        // Drop-down chevron: three shrinking bars at the right edge.
        let cx = content.right() - indicator * 0.5;
        let cy = rect.y + rect.h * 0.5;
        let bar_h = scale.dp(2.0);
        let step = bar_h + scale.dp(1.0);
        let ind_color = if disabled {
            t.disabled_text
        } else {
            t.text_muted
        };
        let slot = self.tex_slot(tree, TexKey::Solid);
        for (i, k) in [1.0f32, 0.6, 0.25].iter().enumerate() {
            let w = indicator * *k;
            let y = cy - step * 1.5 + i as f32 * step;
            self.push_tex_quad(
                clip,
                slot,
                [cx - w * 0.5, y],
                [w, bar_h],
                [0.0, 0.0],
                [1.0, 1.0],
                ind_color,
                bar_h * 0.5,
                MODE_SOLID,
            );
        }
        // Popup list below the box (not clipped to the box itself).
        let Some(popup) = data.popup_rect(rect, scale.scale) else {
            return;
        };
        let eff = match self.clip_rect_of(clip) {
            Some(outer) => outer.intersect(&popup),
            None => Some(popup),
        };
        let Some(eff) = eff else { return };
        let popup_clip = self.intern_clip(Some(eff));
        let row_h = data.row_height * scale.scale;
        if row_h <= 0.0 {
            return;
        }
        let slot = self.tex_slot(tree, TexKey::Solid);
        self.push_tex_quad(
            popup_clip,
            slot,
            [popup.x, popup.y],
            [popup.w, popup.h],
            [0.0, 0.0],
            [1.0, 1.0],
            t.surface,
            scale.dp(t.radius_small),
            MODE_SOLID,
        );
        self.push_outline(tree, popup, t.border, scale.dp(1.0), popup_clip);
        let (first, end) = data.visible_range();
        let pad = scale.dp(8.0);
        for index in first..end {
            let Some(label) = data.items.get(index as usize) else {
                continue;
            };
            let y = popup.y + (index - first) as f32 * row_h;
            let row = Rect::new(popup.x, y, popup.w, row_h);
            let is_sel = data.selected == Some(index);
            let is_hover = data.hover == Some(index);
            if is_sel || is_hover {
                self.push_tex_quad(
                    popup_clip,
                    slot,
                    [row.x, row.y],
                    [row.w, row.h],
                    [0.0, 0.0],
                    [1.0, 1.0],
                    if is_sel {
                        t.primary_pressed
                    } else {
                        t.surface_alt
                    },
                    0.0,
                    MODE_SOLID,
                );
            }
            if label.is_empty() {
                continue;
            }
            let spec = TextSpec {
                text: label,
                family: style.family,
                font_size: data.font_size,
                weight: 400,
                color: if is_sel {
                    t.background
                } else if disabled {
                    t.disabled_text
                } else {
                    t.text
                },
                align: TextAlign::Left,
                wrap: TextWrap::NoWrap,
                ellipsis: true,
                max_lines: 1,
            };
            let area = Rect::new(row.x + pad, row.y, (row.w - pad * 2.0).max(0.0), row.h);
            self.emit_text_spec(layout, shaper, &spec, area, true, popup_clip);
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn emit_progress_bar(
        &mut self,
        tree: &UiTree,
        layout: &UiLayout,
        shaper: &mut TextShaper,
        node: &UiNode,
        data: &ProgressBarData,
        style: &ResolvedStyle<'_>,
        rect: Rect,
        clip: u32,
    ) {
        let t = &tree.theme().tokens;
        let scale = &layout.scale;
        if rect.w <= 0.0 || rect.h <= 0.0 {
            return;
        }
        let disabled = node.state == crate::style::State::Disabled;
        let radius = scale.dp(style.radius.max(0.0)).min(rect.h * 0.5);
        let slot = self.tex_slot(tree, TexKey::Solid);
        let track = if disabled {
            t.disabled_bg
        } else {
            t.surface_alt
        };
        self.push_tex_quad(
            clip,
            slot,
            [rect.x, rect.y],
            [rect.w, rect.h],
            [0.0, 0.0],
            [1.0, 1.0],
            track,
            radius,
            MODE_SOLID,
        );
        let fw = rect.w * data.fraction();
        if fw > 0.0 {
            let fill = data.fill.unwrap_or(if disabled {
                t.disabled_text
            } else {
                t.primary
            });
            self.push_tex_quad(
                clip,
                slot,
                [rect.x, rect.y],
                [fw, rect.h],
                [0.0, 0.0],
                [1.0, 1.0],
                fill,
                radius,
                MODE_SOLID,
            );
        }
        if !data.label.is_empty() {
            let spec = TextSpec {
                text: &data.label,
                family: style.family,
                font_size: style.font_size,
                weight: style.font_weight,
                color: style.text_color,
                align: TextAlign::Center,
                wrap: TextWrap::NoWrap,
                ellipsis: true,
                max_lines: 1,
            };
            let area = content_rect(rect, style, scale);
            self.emit_text_spec(layout, shaper, &spec, area, true, clip);
        }
    }
}

fn collect_overlays(tree: &UiTree, root: NodeId, out: &mut Vec<NodeId>) {
    // Modals in opening order (`modal_stack`, bottom -> top) so a modal
    // opened later draws above the earlier one.
    for &id in tree.modal_stack() {
        if let Some(node) = tree.nodes().get(id.index()) {
            if matches!(node.kind, NodeKind::Modal(_)) && !out.contains(&id) {
                out.push(id);
            }
        }
    }
    // Modal nodes not on the stack (opened at build time) in tree order, and
    // tooltips above all modals.
    fn walk(tree: &UiTree, id: NodeId, out: &mut Vec<NodeId>, tooltips: &mut Vec<NodeId>) {
        let node = &tree.nodes()[id.index()];
        match &node.kind {
            NodeKind::Modal(m) if m.open && !out.contains(&id) => out.push(id),
            NodeKind::Tooltip(_) => tooltips.push(id),
            _ => {}
        }
        for &child in &node.children {
            walk(tree, child, out, tooltips);
        }
    }
    let mut tooltips = Vec::new();
    walk(tree, root, out, &mut tooltips);
    out.extend(tooltips);
}

fn content_rect(rect: Rect, style: &ResolvedStyle<'_>, scale: &UiScale) -> Rect {
    let pad = style.padding;
    let border = style
        .border
        .map(|b| scale.dp(b.width.max(0.0)))
        .unwrap_or(0.0);
    let l = scale.dp(pad.left.max(0.0)) + border;
    let t = scale.dp(pad.top.max(0.0)) + border;
    let r = scale.dp(pad.right.max(0.0)) + border;
    let b = scale.dp(pad.bottom.max(0.0)) + border;
    rect.inset(l, t, r, b)
}

fn push_quad(
    vertices: &mut Vec<UiVertex>,
    indices: &mut Vec<u32>,
    pos: [f32; 2],
    size: [f32; 2],
    uv_min: [f32; 2],
    uv_max: [f32; 2],
    color: [f32; 4],
    radius: f32,
    mode: u32,
) {
    if !(size[0] > 0.0 && size[1] > 0.0) {
        return;
    }
    let base = vertices.len() as u32;
    let x1 = pos[0] + size[0];
    let y1 = pos[1] + size[1];
    vertices.push(UiVertex {
        pos: [pos[0], pos[1]],
        uv: [uv_min[0], uv_min[1]],
        color,
        radius,
        mode,
    });
    vertices.push(UiVertex {
        pos: [x1, pos[1]],
        uv: [uv_max[0], uv_min[1]],
        color,
        radius,
        mode,
    });
    vertices.push(UiVertex {
        pos: [x1, y1],
        uv: [uv_max[0], uv_max[1]],
        color,
        radius,
        mode,
    });
    vertices.push(UiVertex {
        pos: [pos[0], y1],
        uv: [uv_min[0], uv_max[1]],
        color,
        radius,
        mode,
    });
    indices.extend_from_slice(&[base, base + 1, base + 2, base, base + 2, base + 3]);
}

/// 9-slice emitter used by image nodes (also exposed for tests).
fn nine_slice_quads_into(
    dst: Rect,
    texture_size: [f32; 2],
    margins_dp: [f32; 4],
    scale: &UiScale,
    out: &mut [([f32; 2], [f32; 2], [f32; 2], [f32; 2]); 9],
) -> usize {
    let px = [
        scale.dp(margins_dp[0].max(0.0)),
        scale.dp(margins_dp[1].max(0.0)),
        scale.dp(margins_dp[2].max(0.0)),
        scale.dp(margins_dp[3].max(0.0)),
    ];
    if px.iter().all(|v| *v <= 0.01) || texture_size[0] <= 0.0 || texture_size[1] <= 0.0 {
        out[0] = ([dst.x, dst.y], [dst.w, dst.h], [0.0, 0.0], [1.0, 1.0]);
        return 1;
    }
    let mut ml = px[0];
    let mut mr = px[2];
    if ml + mr > dst.w && ml + mr > 0.0 {
        let k = dst.w / (ml + mr);
        ml *= k;
        mr *= k;
    }
    let mut mt = px[1];
    let mut mb = px[3];
    if mt + mb > dst.h && mt + mb > 0.0 {
        let k = dst.h / (mt + mb);
        mt *= k;
        mb *= k;
    }
    let uvl = (px[0] / texture_size[0]).clamp(0.0, 0.5);
    let uvr = (px[2] / texture_size[0]).clamp(0.0, 0.5);
    let uvt = (px[1] / texture_size[1]).clamp(0.0, 0.5);
    let uvb = (px[3] / texture_size[1]).clamp(0.0, 0.5);
    let xs = [dst.x, dst.x + ml, dst.right() - mr, dst.right()];
    let ys = [dst.y, dst.y + mt, dst.bottom() - mb, dst.bottom()];
    let us = [0.0, uvl, 1.0 - uvr, 1.0];
    let vs = [0.0, uvt, 1.0 - uvb, 1.0];
    let mut count = 0usize;
    for row in 0..3 {
        for col in 0..3 {
            let x0 = xs[col];
            let x1 = xs[col + 1];
            let y0 = ys[row];
            let y1 = ys[row + 1];
            let w = x1 - x0;
            let h = y1 - y0;
            if w <= 0.0 || h <= 0.0 {
                continue;
            }
            out[count] = (
                [x0, y0],
                [w, h],
                [us[col], vs[row]],
                [us[col + 1], vs[row + 1]],
            );
            count += 1;
        }
    }
    count
}

/// 9-slice geometry helper (also exposed for tests).
pub fn emit_nine_slice_quads(
    dst: Rect,
    texture_size: [f32; 2],
    margins_dp: [f32; 4],
    scale: &UiScale,
    out: &mut Vec<([f32; 2], [f32; 2], [f32; 2], [f32; 2])>,
) {
    out.clear();
    let mut buf = [([0.0f32; 2], [0.0f32; 2], [0.0f32; 2], [0.0f32; 2]); 9];
    let n = nine_slice_quads_into(dst, texture_size, margins_dp, scale, &mut buf);
    for item in buf.iter().take(n) {
        out.push(*item);
    }
}
