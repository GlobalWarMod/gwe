//! POD draw list produced from a laid-out UI document.
//!
//! Everything is plain CPU data (no GPU/wgpu types):
//! * `vertices` / `indices` - one shared vertex/index buffer.
//! * `batches` - texture layer batches (`texture` + index range), emitted first.
//! * `text_batches` - text layer batches (`atlas_page` + index range), appended
//!   after the texture layer in the same buffers.

use std::ops::Range;

use crate::atlas::TextShaper;
use crate::layout::{HAlign, TextItem, UiLayout, VAlign};

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Vertex {
    /// Screen pixels, origin top-left.
    pub pos: [f32; 2],
    /// Normalized texture coordinates (0..=1).
    pub uv: [f32; 2],
    /// Straight RGBA, 0..=1.
    pub color: [f32; 4],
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

#[derive(Clone, Debug, Default)]
pub struct UiDrawList {
    pub vertices: Vec<Vertex>,
    pub indices: Vec<u32>,
    pub batches: Vec<TextureBatch>,
    pub text_batches: Vec<TextBatch>,
    pub warnings: Vec<String>,
    pub glyph_quads: usize,
}

impl UiDrawList {
    pub fn vertex_count(&self) -> usize {
        self.vertices.len()
    }

    pub fn index_count(&self) -> usize {
        self.indices.len()
    }

    pub fn index_triangle_count(&self) -> usize {
        self.indices.len() / 3
    }

    pub fn batch_count(&self) -> usize {
        self.batches.len()
    }

    pub fn text_batch_count(&self) -> usize {
        self.text_batches.len()
    }

    pub fn total_batch_count(&self) -> usize {
        self.batches.len() + self.text_batches.len()
    }
}

impl UiLayout {
    /// Shape text and build the POD draw list.  Texture quads are emitted
    /// first (grouped into runs of consecutive textures), then text glyph
    /// quads into the same vertex/index buffers with per-atlas-page batches.
    pub fn draw_list(&self, shaper: &mut TextShaper) -> UiDrawList {
        let mut out = UiDrawList::default();

        // ---- texture layer ----
        let mut cur_tex: Option<String> = None;
        let mut batch_start = 0u32;
        for quad in &self.quads {
            if cur_tex.as_deref() != Some(quad.texture.as_str()) {
                if let Some(tex) = cur_tex.take() {
                    out.batches.push(TextureBatch {
                        texture: tex,
                        index_range: batch_start..out.indices.len() as u32,
                    });
                }
                cur_tex = Some(quad.texture.clone());
                batch_start = out.indices.len() as u32;
            }
            push_quad(
                &mut out,
                quad.pos,
                quad.size,
                quad.uv_min,
                quad.uv_max,
                quad.color,
            );
        }
        if let Some(tex) = cur_tex.take() {
            out.batches.push(TextureBatch {
                texture: tex,
                index_range: batch_start..out.indices.len() as u32,
            });
        }

        // ---- text layer ----
        let mut emitter = TextEmitter {
            out: &mut out,
            cur_page: None,
            start: 0,
        };
        for item in &self.texts {
            shape_text_item(&mut emitter, shaper, item);
        }
        emitter.finish();

        out.warnings.extend(shaper.warnings.iter().cloned());
        out
    }
}

fn push_quad(
    out: &mut UiDrawList,
    pos: [f32; 2],
    size: [f32; 2],
    uv_min: [f32; 2],
    uv_max: [f32; 2],
    color: [f32; 4],
) {
    if !(size[0] > 0.0 && size[1] > 0.0) {
        return;
    }
    let base = out.vertices.len() as u32;
    let x1 = pos[0] + size[0];
    let y1 = pos[1] + size[1];
    out.vertices.push(Vertex {
        pos: [pos[0], pos[1]],
        uv: [uv_min[0], uv_min[1]],
        color,
    });
    out.vertices.push(Vertex {
        pos: [x1, pos[1]],
        uv: [uv_max[0], uv_min[1]],
        color,
    });
    out.vertices.push(Vertex {
        pos: [x1, y1],
        uv: [uv_max[0], uv_max[1]],
        color,
    });
    out.vertices.push(Vertex {
        pos: [pos[0], y1],
        uv: [uv_min[0], uv_max[1]],
        color,
    });
    out.indices
        .extend_from_slice(&[base, base + 1, base + 2, base, base + 2, base + 3]);
}

struct TextEmitter<'a> {
    out: &'a mut UiDrawList,
    cur_page: Option<u32>,
    start: u32,
}

impl TextEmitter<'_> {
    fn emit_glyph(
        &mut self,
        pos: [f32; 2],
        size: [f32; 2],
        uv_min: [f32; 2],
        uv_max: [f32; 2],
        color: [f32; 4],
        page: u32,
    ) {
        if self.cur_page != Some(page) {
            if let Some(p) = self.cur_page.take() {
                self.out.text_batches.push(TextBatch {
                    atlas_page: p,
                    index_range: self.start..self.out.indices.len() as u32,
                });
            }
            self.cur_page = Some(page);
            self.start = self.out.indices.len() as u32;
        }
        let vertices_before = self.out.vertices.len();
        let indices_before = self.out.indices.len();
        push_quad(self.out, pos, size, uv_min, uv_max, color);
        if self.out.vertices.len() > vertices_before && self.out.indices.len() > indices_before {
            self.out.glyph_quads += 1;
        }
    }

    fn finish(self) {
        if let Some(p) = self.cur_page {
            self.out.text_batches.push(TextBatch {
                atlas_page: p,
                index_range: self.start..self.out.indices.len() as u32,
            });
        }
    }
}

fn char_advance(shaper: &mut TextShaper, family: &str, px: f32, ch: char, spacing: f32) -> f32 {
    shaper
        .glyph(family, px, ch)
        .map(|g| g.advance)
        .unwrap_or(px * 0.5)
        + spacing
}

type StyledChar = (char, [f32; 4]);

fn shape_text_item(emitter: &mut TextEmitter<'_>, shaper: &mut TextShaper, item: &TextItem) {
    let Some(metrics) = shaper.metrics(&item.font_family, item.px) else {
        return;
    };
    let px = TextShaper::quantize_px(item.px);
    let spacing = item.letter_spacing;

    // Split runs into logical lines (real newlines and literal "\n" sequences).
    let mut logical_lines: Vec<Vec<StyledChar>> = vec![Vec::new()];
    for run in &item.runs {
        let chars: Vec<char> = run.text.chars().collect();
        let mut i = 0usize;
        while i < chars.len() {
            let ch = chars[i];
            if ch == '\r' {
                if i + 1 < chars.len() && chars[i + 1] == '\n' {
                    i += 1;
                }
                logical_lines.push(Vec::new());
                i += 1;
                continue;
            }
            if ch == '\n' {
                logical_lines.push(Vec::new());
                i += 1;
                continue;
            }
            if ch == '\\' && i + 1 < chars.len() && chars[i + 1] == 'n' {
                logical_lines.push(Vec::new());
                i += 2;
                continue;
            }
            let c = if ch == '\t' { ' ' } else { ch };
            if let Some(last) = logical_lines.last_mut() {
                last.push((c, run.color));
            }
            i += 1;
        }
    }

    // Word wrap when complex_mode=1 and a positive box width is known.
    let mut visual_lines: Vec<Vec<StyledChar>> = Vec::new();
    let max_width = item.box_size[0];
    if item.wrap && max_width > 0.0 {
        for line in logical_lines {
            visual_lines.extend(wrap_logical_line(
                shaper,
                &item.font_family,
                px,
                spacing,
                max_width,
                line,
            ));
        }
    } else {
        visual_lines = logical_lines;
    }
    if visual_lines.is_empty() {
        visual_lines.push(Vec::new());
    }

    let line_height = metrics.line_height.max(1.0);
    let total_height = visual_lines.len() as f32 * line_height;
    let top_y = match item.valign {
        VAlign::Top => item.pos[1],
        VAlign::Center => item.pos[1] + (item.box_size[1] - total_height) * 0.5,
        VAlign::Bottom => item.pos[1] + item.box_size[1] - total_height,
    };
    let ascent = metrics.ascent;

    for (line_index, line) in visual_lines.iter().enumerate() {
        let line_width = if line.is_empty() {
            0.0
        } else {
            let mut w = 0.0f32;
            for &(ch, _) in line {
                w += char_advance(shaper, &item.font_family, px, ch, spacing);
            }
            w - spacing
        };
        let line_x = match item.align {
            HAlign::Left => item.pos[0],
            HAlign::Center => item.pos[0] + (item.box_size[0] - line_width) * 0.5,
            HAlign::Right => item.pos[0] + item.box_size[0] - line_width,
        };
        let baseline_y = top_y + line_index as f32 * line_height + ascent;
        let mut pen_x = line_x;
        for &(ch, color) in line {
            let Some(info) = shaper.glyph(&item.font_family, px, ch) else {
                break;
            };
            if info.bitmap_size[0] > 0.0 && info.bitmap_size[1] > 0.0 && color[3] > 0.0 {
                let gx = pen_x + info.offset[0];
                let gy = baseline_y + info.offset[1];
                emitter.emit_glyph(
                    [gx, gy],
                    info.bitmap_size,
                    info.uv_min,
                    info.uv_max,
                    color,
                    info.page,
                );
            }
            pen_x += info.advance + spacing;
        }
    }
}

fn wrap_logical_line(
    shaper: &mut TextShaper,
    family: &str,
    px: f32,
    spacing: f32,
    max_width: f32,
    line: Vec<StyledChar>,
) -> Vec<Vec<StyledChar>> {
    let mut result: Vec<Vec<StyledChar>> = Vec::new();
    if line.is_empty() {
        result.push(Vec::new());
        return result;
    }
    let mut start = 0usize;
    let mut last_break: Option<usize> = None;
    let mut width = 0.0f32;
    let mut i = 0usize;
    while i < line.len() {
        let ch = line[i].0;
        width += char_advance(shaper, family, px, ch, spacing);
        if ch == ' ' {
            last_break = Some(i + 1);
        }
        if width > max_width && i > start {
            let break_at = match last_break {
                Some(b) if b > start && b <= i => b,
                _ => i,
            };
            result.push(line[start..break_at].to_vec());
            start = break_at;
            let mut w2 = 0.0f32;
            for (offset, item) in line[start..=i].iter().enumerate() {
                w2 += char_advance(shaper, family, px, item.0, spacing);
                if item.0 == ' ' {
                    last_break = Some(start + offset + 1);
                }
            }
            width = w2;
        }
        i += 1;
    }
    if start < line.len() || result.is_empty() {
        result.push(line[start..].to_vec());
    }
    result
}
