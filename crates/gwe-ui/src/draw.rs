//! POD draw list built from a laid-out [`UiTree`].
//!
//! Everything is plain CPU data (no GPU/wgpu types):
//! * `vertices` / `indices` - one shared vertex/index buffer; `UiVertex`
//!   carries `pos`, `uv`, `color`, `radius` and `mode`.
//! * `texture_batches` - texture layer (`texture` + index range), emitted
//!   first, grouped by texture in first-appearance order.
//! * `text_batches` - text layer (`atlas_page` + index range), emitted after
//!   the texture layer in the same buffers.
//!
//! Drawing order: nodes are walked in tree pre-order; all texture quads are
//! grouped by texture key (solid quads share the special `__white` texture),
//! then all glyph quads are grouped by atlas page. `build_into` reuses the
//! vertex/index/batch/scratch buffers, so repeated rebuilds perform no heap
//! allocations once warm.

use std::ops::Range;

use crate::layout::{resolved_style, UiLayout};
use crate::style::{Color, ResolvedStyle, TextAlign, TextWrap};
use crate::text::{ShapeRequest, TextShaper};
use crate::tree::{ImageData, NodeId, NodeKind, UiNode, UiTree};
use crate::units::{Rect, UiScale};

/// Plain textured/9-slice quad (radius may be non-zero for the SDF SDF path).
pub const MODE_QUAD: u32 = 0;
/// Solid-colour quad using the 1x1 white texture (`__white`).
pub const MODE_SOLID: u32 = 1;
/// Glyph quad from the text atlas page.
pub const MODE_TEXT: u32 = 2;
/// Texture key used by solid-colour quads.
pub const SOLID_TEXTURE: &str = "__white";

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

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum TexKey {
    Solid,
    Texture(u32),
}

#[derive(Clone, Copy, Debug)]
struct TexQuad {
    slot: u32,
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
    pos: [f32; 2],
    size: [f32; 2],
    uv_min: [f32; 2],
    uv_max: [f32; 2],
    color: [f32; 4],
}

#[derive(Clone, Debug, Default)]
pub struct UiDrawList {
    pub vertices: Vec<UiVertex>,
    pub indices: Vec<u32>,
    pub texture_batches: Vec<TextureBatch>,
    pub text_batches: Vec<TextBatch>,
    pub warnings: Vec<String>,
    /// Number of emitted glyph quads.
    pub glyph_quads: usize,
    /// Number of emitted texture/solid/9-slice quads (excluding glyphs).
    pub quad_count: usize,
    // Reusable scratch/pool storage (not part of the public contract).
    free_textures: Vec<String>,
    tex_keys: Vec<TexKey>,
    tex_scratch: Vec<TexQuad>,
    glyph_scratch: Vec<GlyphQuad>,
    page_order: Vec<u32>,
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
        if self.tex_scratch.capacity() == 0 {
            let n = tree.len();
            self.tex_scratch.reserve(n);
            self.glyph_scratch.reserve(n * 8);
            self.vertices.reserve(n * 16);
            self.indices.reserve(n * 24);
            self.free_textures.reserve(64);
            self.texture_batches.reserve(64);
            self.text_batches.reserve(64);
        }
        let root = tree.root();
        self.emit_node(tree, layout, shaper, root);
        self.finish_texture_layer(tree);
        self.finish_text_layer();
        if !shaper.warnings.is_empty() {
            self.warnings.extend(shaper.warnings.iter().cloned());
        }
    }

    /// Clear all emitted data while retaining buffer capacities and the batch
    /// string pool.
    pub fn reset(&mut self) {
        self.vertices.clear();
        self.indices.clear();
        self.warnings.clear();
        self.glyph_quads = 0;
        self.quad_count = 0;
        self.text_batches.clear();
        self.tex_scratch.clear();
        self.tex_keys.clear();
        self.glyph_scratch.clear();
        self.page_order.clear();
        self.free_textures.extend(
            self.texture_batches
                .drain(..)
                .map(|b| b.texture),
        );
        // The pool is LIFO: reverse so pop() hands the strings back in batch
        // order (same texture names, no capacity growth on rebuilds).
        self.free_textures.reverse();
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

    fn push_tex_quad(
        &mut self,
        slot: u32,
        pos: [f32; 2],
        size: [f32; 2],
        uv_min: [f32; 2],
        uv_max: [f32; 2],
        color: Color,
        radius: f32,
        mode: u32,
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
        self.tex_scratch.push(TexQuad {
            slot,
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
        self.glyph_scratch.push(GlyphQuad {
            page,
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

    fn emit_node(&mut self, tree: &UiTree, layout: &UiLayout, shaper: &mut TextShaper, id: NodeId) {
        if !layout.is_visible(id) {
            return;
        }
        let node = &tree.nodes()[id.index()];
        let style = resolved_style(tree, node, layout);
        let rect = layout.rect(id);
        let scale = &layout.scale;

        match &node.kind {
            NodeKind::View | NodeKind::Button(_) => {
                self.emit_box(tree, &style, rect, scale);
                for &child in &node.children {
                    self.emit_node(tree, layout, shaper, child);
                }
                if let NodeKind::Button(label) = &node.kind {
                    if !label.is_empty() {
                        let content = content_rect(rect, &style, scale);
                        self.emit_text(layout, shaper, node, &style, content, true);
                    }
                }
            }
            NodeKind::Text(text) => {
                if !text.is_empty() {
                    let content = content_rect(rect, &style, scale);
                    self.emit_text(layout, shaper, node, &style, content, false);
                }
                for &child in &node.children {
                    self.emit_node(tree, layout, shaper, child);
                }
            }
            NodeKind::Image(img) => {
                self.emit_image(tree, id, img, rect, scale);
                for &child in &node.children {
                    self.emit_node(tree, layout, shaper, child);
                }
            }
            NodeKind::Spacer => {
                for &child in &node.children {
                    self.emit_node(tree, layout, shaper, child);
                }
            }
        }
    }

    fn emit_box(
        &mut self,
        tree: &UiTree,
        style: &ResolvedStyle<'_>,
        rect: Rect,
        scale: &UiScale,
    ) {
        if let Some(bg) = style.background {
            if !bg.is_transparent() {
                let slot = self.tex_slot(tree, TexKey::Solid);
                self.push_tex_quad(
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
                let slot = self.tex_slot(tree, TexKey::Solid);
                let (x, y, w, h) = (rect.x, rect.y, rect.w, rect.h);
                // top, bottom, left, right
                self.push_tex_quad(slot, [x, y], [w, bw.min(h)], [0.0, 0.0], [1.0, 1.0], border.color, 0.0, MODE_SOLID);
                self.push_tex_quad(
                    slot,
                    [x, y + h - bw.min(h)],
                    [w, bw.min(h)],
                    [0.0, 0.0],
                    [1.0, 1.0],
                    border.color,
                    0.0,
                    MODE_SOLID,
                );
                let inner_h = (h - 2.0 * bw).max(0.0);
                if inner_h > 0.0 {
                    self.push_tex_quad(slot, [x, y + bw], [bw.min(w), inner_h], [0.0, 0.0], [1.0, 1.0], border.color, 0.0, MODE_SOLID);
                    self.push_tex_quad(
                        slot,
                        [x + w - bw.min(w), y + bw],
                        [bw.min(w), inner_h],
                        [0.0, 0.0],
                        [1.0, 1.0],
                        border.color,
                        0.0,
                        MODE_SOLID,
                    );
                }
            }
        }
    }

    fn emit_image(
        &mut self,
        tree: &UiTree,
        node_id: NodeId,
        img: &ImageData,
        rect: Rect,
        scale: &UiScale,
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
            self.push_tex_quad(slot, q.0, q.1, q.2, q.3, color, 0.0, MODE_QUAD);
        }
    }

    fn emit_text(
        &mut self,
        layout: &UiLayout,
        shaper: &mut TextShaper,
        node: &UiNode,
        style: &ResolvedStyle<'_>,
        content: Rect,
        center_vertical: bool,
    ) {
        if style.text_color.a <= 0.0 || content.w <= 0.0 {
            return;
        }
        let Some(text) = node.text() else { return };
        if text.is_empty() {
            return;
        }
        let scale = &layout.scale;
        let px = scale.dp(style.font_size);
        let wrap = style.line_wrap == TextWrap::Wrap;
        let max_width = if wrap || style.ellipsis {
            Some(content.w).filter(|w| *w > 0.5)
        } else {
            None
        };
        let id = shaper.shape(&ShapeRequest {
            text,
            family: style.family,
            px,
            weight: style.font_weight,
            wrap,
            max_width,
            ellipsis: style.ellipsis,
            max_lines: style.max_lines,
        });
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
                + match style.text_align {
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
            self.push_glyph_quad(
                info.page,
                pos,
                info.bitmap_size,
                info.uv_min,
                info.uv_max,
                style.text_color,
            );
        }
    }

    fn finish_texture_layer(&mut self, tree: &UiTree) {
        // Need mapping key->name from tree: TexKey::Texture(node_idx).
        let order_len = self.tex_keys.len();
        for slot in 0..order_len {
            let key = self.tex_keys[slot];
            let start = self.indices.len() as u32;
            let count = self.tex_scratch.len();
            for qi in 0..count {
                let q = self.tex_scratch[qi];
                if q.slot == slot as u32 {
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
