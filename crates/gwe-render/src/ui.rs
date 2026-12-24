//! CPU-side payload of the UI pass (plain POD types, no dependency on
//! `gwe-ui`): the app builds a [`UiFrame`] of pixel-space quads/indices,
//! groups them into texture batches (and optional scissor clip regions) and
//! hands it to [`crate::Renderer::set_ui_frame`].
//!
//! Coordinates are physical pixels of the Primary view with the origin in the
//! top-left corner and +Y going down; the shader maps them to clip space with
//! the target size uniform. Colors are straight (non-premultiplied) RGBA in
//! `0..=1`; the pipeline blends source-over (`src.rgb * src.a + dst * (1-a)`).

use std::ops::Range;

/// Size in bytes of one packed UI vertex: `pos(2 f32) uv(2 f32) color(4 f32)
/// radius(1 f32) mode(1 u32)`.
pub const UI_VERTEX_STRIDE: u32 = 40;
/// Floats per UI vertex (= 40 bytes).
pub const UI_VERTEX_FLOATS: usize = 10;

/// `UiVertex::mode` value of the SDF rounded-rectangle branch (matches
/// `gwe_ui::draw::MODE_SDF`): the quad is drawn as an analytic rounded box
/// with corner radius [`UiVertex::radius`] in pixels, antialiased over one
/// pixel. All other modes sample the texture as a plain quad.
pub const UI_MODE_SDF: u32 = 3;

/// One UI vertex in target pixel coordinates.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct UiVertex {
    /// Position in physical pixels, origin top-left, +Y down.
    pub pos: [f32; 2],
    /// Texture coordinates (normalized `0..=1`).
    pub uv: [f32; 2],
    /// Straight RGBA color in `0..=1` multiplied with the sampled texel.
    pub color: [f32; 4],
    /// Corner radius in physical pixels (`0` = square). Used when `mode` is
    /// [`UI_MODE_SDF`].
    pub radius: f32,
    /// Draw mode (`0` quad, `1` solid, `2` text, `3` = SDF rounded rectangle).
    pub mode: u32,
}

impl UiVertex {
    /// `true` when this vertex is drawn by the SDF rounded-rectangle branch.
    pub fn is_sdf(&self) -> bool {
        self.mode == UI_MODE_SDF
    }
}

/// A contiguous index range drawn with a single UI texture.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UiBatch {
    /// Index range into [`UiFrame::indices`] (a multiple of 3, triangle list).
    pub index_range: Range<u32>,
    /// Index into the texture list passed to
    /// [`crate::Renderer::set_ui_textures`].
    pub texture: u32,
}

/// Optional scissor region: all indices in `index_range` are clipped to
/// `rect` (pixels, `x, y, w, h`, top-left origin).
///
/// Clip ranges must be ascending, non-overlapping and aligned to triangles;
/// every index range listed here is clipped to `rect`, while indices outside
/// all clip ranges are drawn unscissored. A batch that spans both clipped and
/// unclipped indices is split into one draw per piece (a clip whose scissor
/// rectangle falls outside the target draws nothing).
#[derive(Clone, Debug, PartialEq)]
pub struct UiClip {
    pub rect: [f32; 4],
    pub index_range: Range<u32>,
}

/// One UI frame: shared vertex/index buffers plus draw order batches and
/// optional scissor groups.
#[derive(Clone, Debug, Default)]
pub struct UiFrame {
    pub vertices: Vec<UiVertex>,
    pub indices: Vec<u32>,
    pub batches: Vec<UiBatch>,
    pub clips: Vec<UiClip>,
}

/// One resolved draw command of a [`UiFrame`] (built once in
/// [`crate::Renderer::set_ui_frame`]; the hot frame loop only replays it).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct UiDrawCmd {
    pub index_start: u32,
    pub index_count: u32,
    pub texture: u32,
    /// Clamped scissor rectangle `[x, y, w, h]`; `None` = full target.
    pub scissor: Option<[u32; 4]>,
}

impl UiFrame {
    pub fn is_empty(&self) -> bool {
        self.vertices.is_empty() || self.indices.len() < 3 || self.batches.is_empty()
    }

    pub fn triangle_count(&self) -> usize {
        self.indices.len() / 3
    }

    /// Checks every range, index, vertex value and clip against the vertex
    /// buffer and against `texture_count` uploaded UI textures.
    pub fn validate(&self, texture_count: usize) -> Result<(), String> {
        if self.indices.len() % 3 != 0 {
            return Err(format!(
                "ui frame index count {} is not a multiple of 3",
                self.indices.len()
            ));
        }
        let vcount = self.vertices.len();
        if let Some((i, &bad)) = self
            .indices
            .iter()
            .enumerate()
            .find(|(_, &idx)| idx as usize >= vcount)
        {
            return Err(format!(
                "ui frame index {bad} at {i} is out of range ({vcount} vertices)"
            ));
        }
        for (vi, v) in self.vertices.iter().enumerate() {
            if !(v.pos.iter().all(|c| c.is_finite())
                && v.uv.iter().all(|c| c.is_finite())
                && v.color.iter().all(|c| c.is_finite())
                && v.radius.is_finite())
            {
                return Err(format!("ui frame vertex {vi} has non-finite data"));
            }
        }
        if self.batches.is_empty() {
            if !self.indices.is_empty() {
                return Err("ui frame has indices but no batches".to_string());
            }
            return Ok(());
        }
        let ilen = self.indices.len();
        for (bi, b) in self.batches.iter().enumerate() {
            check_range("batch", bi, &b.index_range, ilen)?;
            if b.texture as usize >= texture_count {
                return Err(format!(
                    "ui batch {bi} references texture {} of {texture_count}",
                    b.texture
                ));
            }
        }
        let mut prev_end: Option<u32> = None;
        for (ci, c) in self.clips.iter().enumerate() {
            check_range("clip", ci, &c.index_range, ilen)?;
            if !c.rect.iter().all(|v| v.is_finite()) {
                return Err(format!("ui clip {ci} has non-finite rect"));
            }
            if let Some(prev) = prev_end {
                if c.index_range.start < prev {
                    return Err(format!(
                        "ui clip {ci} starts at {} before the previous clip ends at {prev}",
                        c.index_range.start
                    ));
                }
            }
            prev_end = Some(c.index_range.end);
        }
        Ok(())
    }

    /// Resolves batches (and clips, if any) into the ordered list of draw
    /// commands for a target of `target_width` x `target_height` pixels.
    /// Pieces with an empty scissor rectangle are dropped.
    pub fn plan_draws(&self, target_width: u32, target_height: u32) -> Vec<UiDrawCmd> {
        let mut out = Vec::new();
        if self.batches.is_empty() || self.indices.len() < 3 {
            return out;
        }
        if self.clips.is_empty() {
            out.reserve(self.batches.len());
            for b in &self.batches {
                out.push(UiDrawCmd {
                    index_start: b.index_range.start,
                    index_count: b.index_range.end - b.index_range.start,
                    texture: b.texture,
                    scissor: None,
                });
            }
            return out;
        }
        out.reserve(self.batches.len() + self.clips.len() * 2);
        for b in &self.batches {
            let bstart = b.index_range.start;
            let bend = b.index_range.end;
            let mut cursor = bstart;
            for c in &self.clips {
                let cs = c.index_range.start.max(bstart);
                let ce = c.index_range.end.min(bend);
                if ce <= cursor || cs >= bend {
                    continue;
                }
                let start = cs.max(cursor);
                if start > cursor {
                    // Indices between clips are drawn unscissored.
                    out.push(UiDrawCmd {
                        index_start: cursor,
                        index_count: start - cursor,
                        texture: b.texture,
                        scissor: None,
                    });
                }
                if ce > start {
                    if let Some(scissor) = clip_scissor(c.rect, target_width, target_height) {
                        out.push(UiDrawCmd {
                            index_start: start,
                            index_count: ce - start,
                            texture: b.texture,
                            scissor: Some(scissor),
                        });
                    }
                }
                cursor = cursor.max(ce);
                if cursor >= bend {
                    break;
                }
            }
            if cursor < bend {
                out.push(UiDrawCmd {
                    index_start: cursor,
                    index_count: bend - cursor,
                    texture: b.texture,
                    scissor: None,
                });
            }
        }
        out
    }
}

/// Converts a pixel clip rect to a clamped integer scissor rectangle, or
/// `None` when it is degenerate / completely outside the target.
pub fn clip_scissor(rect: [f32; 4], target_width: u32, target_height: u32) -> Option<[u32; 4]> {
    if !rect.iter().all(|v| v.is_finite()) {
        return None;
    }
    if rect[2] <= 0.0 || rect[3] <= 0.0 || target_width == 0 || target_height == 0 {
        return None;
    }
    let x0 = rect[0].floor().clamp(0.0, target_width as f32) as u32;
    let y0 = rect[1].floor().clamp(0.0, target_height as f32) as u32;
    let x1 = (rect[0] + rect[2]).ceil().clamp(0.0, target_width as f32) as u32;
    let y1 = (rect[1] + rect[3]).ceil().clamp(0.0, target_height as f32) as u32;
    if x1 <= x0 || y1 <= y0 {
        return None;
    }
    Some([x0, y0, x1 - x0, y1 - y0])
}

fn check_range(kind: &str, idx: usize, range: &Range<u32>, index_len: usize) -> Result<(), String> {
    if range.start >= range.end {
        return Err(format!("ui {kind} {idx} has an empty index range"));
    }
    if range.end as usize > index_len {
        return Err(format!(
            "ui {kind} {idx} range {}..{} exceeds {index_len} indices",
            range.start, range.end
        ));
    }
    if range.start % 3 != 0 || (range.end - range.start) % 3 != 0 {
        return Err(format!(
            "ui {kind} {idx} range {}..{} is not triangle aligned",
            range.start, range.end
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn quad_vertices() -> Vec<UiVertex> {
        vec![
            UiVertex {
                pos: [0.0, 0.0],
                uv: [0.0, 0.0],
                color: [1.0, 0.0, 0.0, 1.0],
                radius: 0.0,
                mode: 0,
            },
            UiVertex {
                pos: [10.0, 0.0],
                uv: [1.0, 0.0],
                color: [1.0, 0.0, 0.0, 1.0],
                radius: 0.0,
                mode: 0,
            },
            UiVertex {
                pos: [10.0, 10.0],
                uv: [1.0, 1.0],
                color: [1.0, 0.0, 0.0, 1.0],
                radius: 0.0,
                mode: 0,
            },
            UiVertex {
                pos: [0.0, 10.0],
                uv: [0.0, 1.0],
                color: [1.0, 0.0, 0.0, 1.0],
                radius: 0.0,
                mode: 0,
            },
        ]
    }

    fn frame_two_batches() -> UiFrame {
        UiFrame {
            vertices: quad_vertices(),
            indices: vec![0, 1, 2, 0, 2, 3, 0, 1, 2, 0, 2, 3],
            batches: vec![
                UiBatch {
                    index_range: 0..6,
                    texture: 0,
                },
                UiBatch {
                    index_range: 6..12,
                    texture: 1,
                },
            ],
            clips: Vec::new(),
        }
    }

    #[test]
    fn validate_accepts_good_frame_and_rejects_bad_ranges() {
        let f = frame_two_batches();
        assert!(f.validate(2).is_ok());
        assert_eq!(f.triangle_count(), 4);
        assert!(!f.is_empty());

        let mut bad_tex = frame_two_batches();
        bad_tex.batches[1].texture = 2;
        assert!(bad_tex.validate(2).is_err());

        let mut bad_range = frame_two_batches();
        bad_range.batches[1].index_range = 6..15;
        assert!(bad_range.validate(2).is_err());

        let mut bad_align = frame_two_batches();
        bad_align.batches[0].index_range = 4..6;
        assert!(bad_align.validate(2).is_err());
        assert!(bad_align.validate(2).is_err());

        let mut bad_index = frame_two_batches();
        bad_index.indices[4] = 99;
        assert!(bad_index.validate(2).is_err());

        let mut bad_vertex = frame_two_batches();
        bad_vertex.vertices[2].pos[0] = f32::NAN;
        assert!(bad_vertex.validate(2).is_err());

        let mut no_batches = frame_two_batches();
        no_batches.batches.clear();
        assert!(no_batches.validate(2).is_err());
    }

    #[test]
    fn plans_one_draw_per_batch_in_given_order() {
        let f = frame_two_batches();
        let cmds = f.plan_draws(1280, 720);
        assert_eq!(cmds.len(), 2);
        assert_eq!(
            cmds[0],
            UiDrawCmd {
                index_start: 0,
                index_count: 6,
                texture: 0,
                scissor: None
            }
        );
        assert_eq!(
            cmds[1],
            UiDrawCmd {
                index_start: 6,
                index_count: 6,
                texture: 1,
                scissor: None
            }
        );
    }

    #[test]
    fn clips_validate_and_split_batches_with_clamped_scissors() {
        let mut f = frame_two_batches();
        f.clips = vec![
            UiClip {
                rect: [-5.0, -5.0, 15.0, 15.0],
                index_range: 0..3,
            },
            UiClip {
                rect: [100.0, 100.0, 50.0, 50.0],
                index_range: 3..12,
            },
        ];
        assert!(f.validate(2).is_ok());
        let cmds = f.plan_draws(1280, 720);
        // Batch 0 (0..6) is split into clip 0 (0..3) and clip 1 (3..6);
        // batch 1 (6..12) is covered by clip 1 only.
        assert_eq!(cmds.len(), 3);
        assert_eq!(cmds[0].index_start, 0);
        assert_eq!(cmds[0].index_count, 3);
        assert_eq!(cmds[0].texture, 0);
        // Clip rect [-5,-5,15,15] clamped to [0,0,10,10].
        assert_eq!(cmds[0].scissor, Some([0, 0, 10, 10]));
        assert_eq!(cmds[1].index_start, 3);
        assert_eq!(cmds[1].index_count, 3);
        assert_eq!(cmds[1].texture, 0);
        assert_eq!(cmds[1].scissor, Some([100, 100, 50, 50]));
        assert_eq!(cmds[2].index_start, 6);
        assert_eq!(cmds[2].index_count, 6);
        assert_eq!(cmds[2].texture, 1);
        assert_eq!(cmds[2].scissor, Some([100, 100, 50, 50]));

        // Clip completely outside the target yields no draw.
        let mut outside = frame_two_batches();
        outside.clips = vec![UiClip {
            rect: [5000.0, 5000.0, 10.0, 10.0],
            index_range: 0..12,
        }];
        assert!(outside.validate(2).is_ok());
        assert!(outside.plan_draws(1280, 720).is_empty());

        // Overlapping / unsorted clips are rejected.
        let mut overlap = frame_two_batches();
        overlap.clips = vec![
            UiClip {
                rect: [0.0; 4],
                index_range: 3..9,
            },
            UiClip {
                rect: [0.0; 4],
                index_range: 6..12,
            },
        ];
        assert!(overlap.validate(2).is_err());
    }


    #[test]
    fn partial_clips_leave_unclipped_pieces_unscissored() {
        let mut f = frame_two_batches();
        f.clips = vec![UiClip {
            rect: [10.0, 10.0, 20.0, 20.0],
            index_range: 3..6,
        }];
        assert!(f.validate(2).is_ok());
        let cmds = f.plan_draws(1280, 720);
        // Batch 0 (0..6) -> unclipped 0..3, clipped 3..6; batch 1 (6..12)
        // does not intersect the clip and stays one unscissored draw.
        assert_eq!(cmds.len(), 3);
        assert_eq!((cmds[0].index_start, cmds[0].index_count), (0, 3));
        assert_eq!(cmds[0].scissor, None);
        assert_eq!((cmds[1].index_start, cmds[1].index_count), (3, 3));
        assert_eq!(cmds[1].scissor, Some([10, 10, 20, 20]));
        assert_eq!((cmds[2].index_start, cmds[2].index_count), (6, 6));
        assert_eq!(cmds[2].scissor, None);
    }
    #[test]
    fn clip_scissor_rounds_outward_and_clamps() {
        assert_eq!(clip_scissor([0.5, 0.5, 10.0, 10.0], 1280, 720), Some([0, 0, 11, 11]));
        assert_eq!(
            clip_scissor([1270.0, 710.0, 100.0, 100.0], 1280, 720),
            Some([1270, 710, 10, 10])
        );
        assert_eq!(clip_scissor([10.0, 10.0, 0.0, 5.0], 1280, 720), None);
        assert_eq!(clip_scissor([-50.0, -50.0, 10.0, 10.0], 1280, 720), None);
        assert_eq!(clip_scissor([f32::NAN, 0.0, 10.0, 10.0], 1280, 720), None);
    }

    #[test]
    fn sdf_vertices_carry_radius_and_mode() {
        assert_eq!(UI_VERTEX_STRIDE, 40);
        assert_eq!(UI_VERTEX_FLOATS, 10);
        assert_eq!(UI_VERTEX_FLOATS as u32 * 4, UI_VERTEX_STRIDE);
        let plain = UiVertex::default();
        assert_eq!((plain.radius, plain.mode), (0.0, 0));
        assert!(!plain.is_sdf(), "default vertex stays on the plain textured path");
        let sdf = UiVertex {
            pos: [0.0, 0.0],
            uv: [0.0, 0.0],
            color: [1.0, 1.0, 1.0, 1.0],
            radius: 12.0,
            mode: UI_MODE_SDF,
        };
        assert!(sdf.is_sdf());
        assert_eq!(sdf.mode, 3, "matches gwe_ui::draw::MODE_SDF");
        // Frame validation checks radius finiteness too.
        let mut f = frame_two_batches();
        f.vertices[0].radius = 4.0;
        f.vertices[0].mode = UI_MODE_SDF;
        assert!(f.validate(2).is_ok());
        f.vertices[0].radius = f32::NAN;
        assert!(f.validate(2).is_err());
    }
}
