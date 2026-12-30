//! Count the actual CPU draw stream at the RHI boundary. All GWE graphics
//! pipelines currently use TriangleList. No readback or GPU queries here.
use super::*;
use std::ops::Range;

#[derive(Clone, Copy, Default, Debug, PartialEq, Eq)]
pub struct SubmittedGeometry {
    pub calls: u64,
    pub instances: u64,
    /// Index references after instancing. Vertex shader invocations depend
    /// on the GPU's post-transform cache and cannot be inferred from this.
    pub indices: u64,
    /// Non-indexed vertex references after instancing.
    pub vertices: u64,
    pub triangles: u64,
}

impl SubmittedGeometry {
    fn record(&mut self, count: usize, instances: usize, indexed: bool) {
        let submitted = count as u64 * instances as u64;
        self.calls += 1;
        self.instances += instances as u64;
        if indexed {
            self.indices += submitted;
        } else {
            self.vertices += submitted;
        }
        self.triangles += count as u64 / 3 * instances as u64;
    }
}

/// Uploaded mesh payload and allocated pose/instance streams, counted once
/// per resource. These are logical bytes excluding driver padding and staging.
#[derive(Clone, Copy, Default, Debug, PartialEq, Eq)]
pub struct ResidentGeometry {
    pub vertices: u64,
    pub indices: u64,
    pub geometry_bytes: u64,
    pub texture_bytes: u64,
}

impl Renderer {
    pub fn resident_geometry(&self) -> [ResidentGeometry; 5] {
        let mut out = [ResidentGeometry::default(); 5];
        if let Some(w) = &self.world {
            out[0] = ResidentGeometry {
                vertices: w.vertex_count as u64,
                indices: w.index_count as u64,
                geometry_bytes: w.vertex_count as u64 * WORLD_VERTEX_STRIDE as u64
                    + w.index_count as u64 * 4,
                texture_bytes: w.texture_bytes,
            };
            self.snow_mesh.account(&mut out[0]);
            if let Some(surface) = w.water_mesh.gpu() {
                out[0].vertices += surface.vertices as u64;
                out[0].indices += surface.indices as u64;
                out[0].geometry_bytes += surface.vertices as u64 * WORLD_VERTEX_STRIDE as u64
                    + surface.indices as u64 * 4;
            }
        }
        for (i, s) in self.skinned.iter().chain(&self.skin_parts).enumerate() {
            let item = &mut out[if i == 0 { 1 } else { 2 }];
            item.vertices += s.vertex_count as u64;
            item.indices += s.geometry.index_bytes / 4;
            item.geometry_bytes += s.vertex_count as u64 * SKIN_VERTEX_STRIDE as u64
                + s.geometry.index_bytes
                + s.batch_instances_cap
                + s.batch_palettes_cap
                + s.visibility_cap
                + s.palettes.len() as u64 * s.bones as u64 * SKIN_MATRIX_BYTES as u64;
            item.texture_bytes += s.geometry.texture_bytes;
        }
        out[3] = self.hud_skinned.resident();
        out[4] = self.details.resident();
        out
    }
}

#[derive(Debug)]
pub struct PassGeometry {
    pub pass: ViewPass,
    pub groups: [SubmittedGeometry; 6],
}

impl PassGeometry {
    pub const GROUPS: [&'static str; 6] = ["world", "npc", "parts", "hud", "details", "other"];

    pub(super) fn new(pass: &ViewPass) -> Self {
        Self {
            pass: pass.clone(),
            groups: Default::default(),
        }
    }

    fn category(renderer: &Renderer, buffer: &Buffer) -> usize {
        if renderer
            .world
            .as_ref()
            .is_some_and(|w| {
                std::ptr::eq(&w.ib, buffer)
                    || renderer.snow_mesh.owns(buffer)
                    || w.water_mesh.gpu().is_some_and(|s| std::ptr::eq(&s.ib, buffer))
            })
        {
            0
        } else if renderer
            .skinned
            .as_ref()
            .is_some_and(|s| std::ptr::eq(&s.ib, buffer))
        {
            1
        } else if renderer
            .skin_parts
            .iter()
            .any(|s| std::ptr::eq(&s.ib, buffer))
        {
            2
        } else if renderer.hud_skinned.owns_indices(buffer) {
            3
        } else if renderer.details.owns_indices(buffer) {
            4
        } else {
            5
        }
    }

    pub(super) fn accumulate(&self, counts: &mut ViewDrawCounts) {
        for group in self.groups {
            counts.total = counts.total.saturating_add(group.calls as u32);
            if matches!(self.pass, ViewPass::Shadow { .. }) {
                counts.shadow_draw_calls += group.calls as u32;
                counts.shadow_triangles += group.triangles;
            }
        }
    }
}

pub(super) struct MeasuredPass<'a> {
    pub renderer: &'a Renderer,
    pub inner: &'a mut dyn RenderPassEncoder,
    pub stats: &'a mut PassGeometry,
    pub category: usize,
}

impl RenderPassEncoder for MeasuredPass<'_> {
    fn set_pipeline(&mut self, pipeline: &Pipeline) {
        self.inner.set_pipeline(pipeline);
    }
    fn set_bind_group(&mut self, index: u32, group: &BindGroup, offsets: &[u32]) {
        self.inner.set_bind_group(index, group, offsets);
    }
    fn set_vertex_buffer(&mut self, slot: u32, buffer: &Buffer, offset: u64) {
        self.inner.set_vertex_buffer(slot, buffer, offset);
    }
    fn set_index_buffer(&mut self, buffer: &Buffer, format: IndexFormat, offset: u64) {
        self.category = PassGeometry::category(self.renderer, buffer);
        self.inner.set_index_buffer(buffer, format, offset);
    }
    fn set_viewport(&mut self, x: f32, y: f32, width: f32, height: f32) {
        self.inner.set_viewport(x, y, width, height);
    }
    fn set_scissor_rect(&mut self, x: u32, y: u32, width: u32, height: u32) {
        self.inner.set_scissor_rect(x, y, width, height);
    }
    fn draw(&mut self, vertices: Range<u32>, instances: Range<u32>) {
        self.stats.groups[5].record(vertices.len(), instances.len(), false);
        self.inner.draw(vertices, instances);
    }
    fn draw_indexed(&mut self, indices: Range<u32>, base: i32, instances: Range<u32>) {
        self.stats.groups[self.category].record(indices.len(), instances.len(), true);
        self.inner.draw_indexed(indices, base, instances);
    }
    fn draw_indexed_indirect(&mut self, args: &Buffer, offset: u64) -> Result<(), RhiError> {
        self.inner.draw_indexed_indirect(args, offset)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn submitted_totals_include_instancing_and_skipped_categories() {
        let mut pass = PassGeometry::new(&ViewPass::Shadow {
            view_index: 2,
            cascade: 3,
        });
        pass.groups[0].record(12, 1, true);
        pass.groups[1].record(3_000_000, 10_000, true);
        pass.groups[2].record(90, 20, true);
        let mut totals = ViewDrawCounts::default();
        pass.accumulate(&mut totals);
        assert_eq!(totals.total, 3);
        assert_eq!(totals.shadow_draw_calls, totals.total);
        assert_eq!(totals.shadow_triangles, 10_000_000_604);
        assert_eq!(pass.groups[1].indices, 30_000_000_000);
        assert_eq!(pass.groups[2].instances, 20);
        assert_eq!(pass.groups[3], SubmittedGeometry::default());
    }
}
