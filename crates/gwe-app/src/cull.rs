//! Per-view frustum + far distance culling of the level visual table (`R-1`).
//!
//! `LevelAssets::visuals` maps every `level` visual to one contiguous index
//! range of the merged world index buffer; `LevelAssets::bounds` carries the
//! world-space AABB / bounding sphere of every visual (OGF header box — the
//! same `vis.box` X-Ray's `FBasicVisual` culls against).
//!
//! Per active view this module:
//! 1. builds the view frustum from the view camera (`Camera::view_proj` with
//!    the view's target aspect — the exact matrix the renderer uploads),
//! 2. frustum-culls the visuals (`gwe_assets_xray::cull_visuals`, AABB vs the
//!    six planes; the far plane is the distance limit, so `camera.far` /
//!    `--view-far` cuts everything beyond it),
//! 3. groups the visible visuals' index ranges per material batch, sorts
//!    them by start, merges adjacent/overlapping ranges (one draw call per
//!    merged run), orders the batches by texture (as the renderer does) and
//!    hands the resulting draw list to the renderer for that view
//!    (`Renderer::set_world_view_ranges`).
//!
//! Zero allocations per frame: the visible-id list, per-batch range lists,
//! merged draw list and camera key live in per-view reusable buffers. A view
//! whose `view_proj` did not change since its last cull (static cameras,
//! `--play` standing still) reuses its cached draw list without running the
//! cull again, and views not due this frame (`frame_interval > 1`) are not
//! re-culled at all.
//!
//! Scope: frustum + far distance only. No sector/portal/occlusion culling, no
//! LOD; tree visuals are tested with their OGF header box (already world
//! space, see `BoundsSource`), no vertex scan.

use std::time::Instant;

use gwe_assets_xray::{cull_visuals, CullStats, Frustum, VisualBounds};
use gwe_render::{Camera, Renderer, RenderView, WorldDrawRange};

use crate::level::{LevelAssets, VisualDrawRef};

/// Far plane used for the "distance-unlimited" companion frustum of the
/// detailed stats split (far-culled vs frustum-culled).
const INFINITE_FAR: f32 = 1.0e7;

/// Draw-call budget of one view: at most `factor * visible_batches` merged
/// draw ranges (never more than the unculled batch count). When the exact
/// visible runs exceed the budget the smallest gaps between runs are drawn
/// through (merged) until the budget fits: the gap triangles lie outside the
/// frustum and are clipped by the GPU, they only cost vertex work. `0` keeps
/// every exact run (unlimited draw calls, minimum triangles). Measured on
/// factory play mode (`--sim` 1000/64): `2` keeps draw calls below the
/// unculled path (372 vs 440 per frame) while drawing 68% / 36% / 48% of the
/// mesh triangles for Primary / ScopeLens / RearView (GPU Scene -42% total);
/// `0` keeps every disjoint visible run (thousands of draw calls). See
/// [`merge_ranges`].
pub const DEFAULT_RANGE_BUDGET_FACTOR: u32 = 2;


/// CPU data of the world needed to cull it (frustum bounds + visual ranges +
/// batch texturing), independent of the GPU side.
struct CullWorld {
    bounds: Vec<VisualBounds>,
    /// Indexed by visual id: the merged-IB range of the visual (or `None`
    /// for visuals without emitted triangles).
    draw_by_visual: Vec<Option<VisualDrawRef>>,
    batch_texture: Vec<u32>,
    /// Batch indices sorted by `(texture, batch)` — the order the draw list
    /// is emitted in so the material bind group changes as rarely as
    /// possible.
    batch_order: Vec<usize>,
    total_triangles: u64,
    /// Mapped visuals whose geometry is local space (trees): kept always
    /// visible because their world header box does not describe the rendered
    /// (untransformed) geometry.
    local_space_visuals: u32,
}

impl CullWorld {
    fn from_assets(assets: &LevelAssets) -> Option<Self> {
        if assets.visuals.is_empty() || assets.bounds.visuals.is_empty() || assets.batches.is_empty()
        {
            return None;
        }
        let mut draw_by_visual = vec![None; assets.bounds.visuals.len()];
        for d in &assets.visuals {
            if let Some(slot) = draw_by_visual.get_mut(d.visual as usize) {
                *slot = Some(*d);
            }
        }
        let batch_texture: Vec<u32> = assets.batches.iter().map(|b| b.texture).collect();
        let mut batch_order: Vec<usize> = (0..assets.batches.len()).collect();
        batch_order.sort_by_key(|&bi| (batch_texture[bi], bi));
        // Full triangle count of the merged index buffer (the bounds table
        // also counts duplicate-range visuals that emit no indices).
        let total_triangles = assets.mesh.triangle_count() as u64;
        // Tree visuals (`MT_TREE_ST`/`MT_TREE_PM`) keep their vertices in
        // local space and are placed by the `OGF_TREEDEF2` transform, which
        // the app does not apply yet (the raw level.geom vertices are drawn):
        // the world-space OGF header box does not describe what is actually
        // rendered for them, so culling by it would drop visible geometry.
        // They are kept always visible (huge box) to match the unculled image.
        let mut bounds = assets.bounds.visuals.clone();
        let mut local_space_visuals = 0u32;
        for d in &assets.visuals {
            let Some(b) = bounds.get_mut(d.visual as usize) else {
                continue;
            };
            if b.vtype == gwe_assets_xray::ogf::mt_type::MT_TREE_ST
                || b.vtype == gwe_assets_xray::ogf::mt_type::MT_TREE_PM
            {
                b.min = [-1.0e9; 3];
                b.max = [1.0e9; 3];
                b.center = [0.0; 3];
                b.radius = 1.0e9;
                local_space_visuals += 1;
            }
        }
        Some(Self {
            bounds,
            draw_by_visual,
            batch_texture,
            batch_order,
            total_triangles,
            local_space_visuals,
        })
    }

    fn batch_count(&self) -> usize {
        self.batch_texture.len()
    }
}

/// Per-view reusable cull buffers + cached draw list.
struct ViewCache {
    /// Whether `key`/`ranges` hold a valid cull result.
    valid: bool,
    /// `view_proj` of the cached result (16 floats, column major) — a change
    /// means the camera moved and the view has to be culled again.
    key: [f32; 16],
    /// Culled draw list of the view (also handed to the renderer).
    ranges: Vec<WorldDrawRange>,
    /// Visible visual ids (scratch, reused).
    visible: Vec<u32>,
    /// Visible visual ids of the infinite-far companion frustum (detailed
    /// stats only, reused).
    visible_inf: Vec<u32>,
    /// Per-batch `(start, end)` index ranges (scratch, reused).
    batch_ranges: Vec<Vec<(u32, u32)>>,
    /// Renderer currently holds these ranges for the view.
    applied: bool,
    /// Merged-range budget per visible batch (`0` = unlimited exact ranges).
    range_budget: u32,
    /// Gaps between runs of all batches (scratch, reused).
    gaps: Vec<u32>,
}

impl ViewCache {
    fn new(batch_count: usize) -> Self {
        Self {
            valid: false,
            key: [f32::NAN; 16],
            ranges: Vec::new(),
            visible: Vec::new(),
            visible_inf: Vec::new(),
            batch_ranges: vec![Vec::new(); batch_count],
            applied: false,
            range_budget: 1,
            gaps: Vec::new(),
        }
    }
}

/// Per-view cumulative stats since the context was created.
#[derive(Default)]
struct ViewAcc {
    /// Cull passes that ran (due views with a changed camera).
    passes: u64,
    /// Due frames that reused the cached draw list (camera unchanged).
    cache_hits: u64,
    /// Due frames skipped because the view is not rendered this frame
    /// (`frame_interval > 1`).
    skipped: u64,
    cull_ms_sum: f64,
    visible_visuals_sum: u64,
    culled_frustum_sum: u64,
    culled_far_sum: u64,
    visible_triangles_sum: u64,
    drawn_triangles_sum: u64,
    visible_batches_sum: u64,
    ranges_sum: u64,
    /// Whether the most recent due frame reused the cached draw list.
    last_cached: bool,
}

impl ViewAcc {
    /// Average cull pass duration (ms) over the passes that actually ran.
    fn avg_cull_ms(&self) -> f64 {
        if self.passes > 0 {
            self.cull_ms_sum / self.passes as f64
        } else {
            0.0
        }
    }
    fn avg(&self, sum: u64) -> f64 {
        if self.passes > 0 {
            sum as f64 / self.passes as f64
        } else {
            0.0
        }
    }
}

/// Per-view world culling context of the app (zero-alloc per frame once
/// warmed up). Owns a copy of the visual bounds / draw map of the loaded
/// level, so it outlives the CPU `LevelAssets` dropped after GPU upload.
pub struct CullContext {
    world: CullWorld,
    detailed: bool,
    views: Vec<ViewCache>,
    acc: Vec<ViewAcc>,
    names: Vec<String>,
}

impl CullContext {
    /// Builds the context from a loaded level and the renderer's views.
    /// Returns `None` when the level has no visual draw map (fallback VB/IB
    /// pairing path) — culling is then disabled and every view draws the
    /// full material batches.
    pub fn new(
        assets: &LevelAssets,
        views: &[RenderView],
        detailed: bool,
        range_budget: u32,
    ) -> Option<Self> {
        let world = CullWorld::from_assets(assets)?;
        let batch_count = world.batch_count();
        Some(Self {
            world,
            detailed,
            views: (0..views.len())
                .map(|_| {
                    let mut c = ViewCache::new(batch_count);
                    c.range_budget = range_budget;
                    c
                })
                .collect(),
            acc: (0..views.len()).map(|_| ViewAcc::default()).collect(),
            names: views.iter().map(|v| v.name.clone()).collect(),
        })
    }

    /// Number of visuals in the level bounds table.
    pub fn total_visuals(&self) -> usize {
        self.world.bounds.len()
    }

    /// Number of material batches of the world mesh.
    pub fn total_batches(&self) -> usize {
        self.world.batch_count()
    }

    /// Mapped local-space visuals (trees) kept always visible because their
    /// OGF header box does not describe the untransformed geometry the app
    /// currently draws for them.
    pub fn uncullable_visuals(&self) -> u32 {
        self.world.local_space_visuals
    }

    /// Updates the per-view visible draw lists and hands them to the
    /// renderer (`Renderer::set_world_view_ranges`). Call once per frame,
    /// after the view cameras of the frame have been placed and before
    /// `Renderer::frame`.
    pub fn update(&mut self, renderer: &mut Renderer) {
        let _z = gwe_profiler::zone!("render/world_cull");
        let primary = renderer.primary_size();
        let frame_index = renderer.frame_index();
        let n = renderer.views().len().min(self.views.len());
        for vi in 0..n {
            // Snapshot what we need from the view (ends the immutable borrow
            // of the renderer before the draw list is handed over).
            let (camera, aspect, due) = {
                let view = &renderer.views()[vi];
                let (w, h) = view.render_size(primary);
                let aspect = w as f32 / h.max(1) as f32;
                (view.camera, aspect, view.is_due(frame_index))
            };
            let acc = &mut self.acc[vi];
            if !due {
                acc.skipped += 1;
                continue;
            }
            let vp = camera.view_proj(aspect);
            let key = vp.to_cols_array();
            let cache = &mut self.views[vi];
            if cache.valid && cache.key == key {
                acc.cache_hits += 1;
                acc.last_cached = true;
                if !cache.applied {
                    cache.applied = renderer.set_world_view_ranges(vi, &cache.ranges).is_ok();
                }
                continue;
            }
            let t0 = Instant::now();
            let outcome = cull_view(&self.world, &camera, aspect, self.detailed, cache);
            let cull_ms = t0.elapsed().as_secs_f64() * 1000.0;
            cache.key = key;
            cache.valid = true;
            cache.applied = match renderer.set_world_view_ranges(vi, &cache.ranges) {
                Ok(()) => true,
                Err(e) => {
                    log::warn!(
                        "world culling: view {} draw list rejected ({e}); drawing full batches",
                        self.names.get(vi).map(String::as_str).unwrap_or("?")
                    );
                    false
                }
            };
            cache.valid = cache.applied;
            acc.passes += 1;
            acc.cull_ms_sum += cull_ms;
            acc.visible_visuals_sum += outcome.visible_visuals as u64;
            acc.culled_frustum_sum += outcome.culled_frustum as u64;
            acc.culled_far_sum += outcome.culled_far as u64;
            acc.visible_triangles_sum += outcome.visible_triangles;
            acc.drawn_triangles_sum += outcome.drawn_triangles;
            acc.visible_batches_sum += outcome.visible_batches as u64;
            acc.ranges_sum += outcome.ranges as u64;
            acc.last_cached = false;
        }
    }

    /// Human readable per-view reporting lines (`--cull-stats` and the final
    /// summary). Empty before the first cull pass.
    pub fn report_lines(&self) -> Vec<String> {
        let mut out = Vec::with_capacity(self.views.len());
        for (vi, acc) in self.acc.iter().enumerate() {
            if acc.passes == 0 && acc.cache_hits == 0 {
                continue;
            }
            let name = self.names.get(vi).map(String::as_str).unwrap_or("?");
            let total_v = self.world.bounds.len().max(1) as f64;
            let total_b = self.world.batch_count().max(1) as f64;
            let avg_vis = acc.avg(acc.visible_visuals_sum);
            let avg_culled = acc.avg(acc.culled_frustum_sum);
            let avg_far = acc.avg(acc.culled_far_sum);
            let avg_batches = acc.avg(acc.visible_batches_sum);
            let avg_ranges = acc.avg(acc.ranges_sum);
            let avg_tri = acc.avg(acc.visible_triangles_sum);
            let avg_drawn = acc.avg(acc.drawn_triangles_sum);
            let total_tri = self.world.total_triangles.max(1) as f64;
            let cached = if acc.passes + acc.cache_hits > 0 {
                acc.cache_hits as f64 / (acc.passes + acc.cache_hits) as f64
            } else {
                0.0
            };
            out.push(format!(
                "cull {name:<9} avg visible {:.0}/{total_v} visuals ({:.1}%) | {:.0}/{total_b} batches ({:.1}%) | {:.0} ranges | tris visible {:.1}% drawn {:.1}% | culled frustum {:.0} + far {:.0} | cull {:.4} ms/pass | passes {} cache hits {} skipped {} ({:.0}% cached, last cached {})",
                avg_vis,
                100.0 * avg_vis / total_v,
                avg_batches,
                100.0 * avg_batches / total_b,
                avg_ranges,
                100.0 * avg_tri / total_tri,
                100.0 * avg_drawn / total_tri,
                avg_culled,
                avg_far,
                acc.avg_cull_ms(),
                acc.passes,
                acc.cache_hits,
                acc.skipped,
                100.0 * cached,
                acc.last_cached
            ));
        }
        out
    }
}

/// Outcome of one cull pass (`cull_view`).
#[allow(dead_code)] // `empty_visuals`/`unbounded_visuals` are asserted by tests
struct CullOutcome {
    visible_visuals: u32,
    culled_frustum: u32,
    culled_far: u32,
    empty_visuals: u32,
    unbounded_visuals: u32,
    visible_triangles: u64,
    drawn_triangles: u64,
    visible_batches: u32,
    ranges: u32,
}

/// Sorts `ranges` by start and merges ranges whose gap is at most `max_gap`
/// indices (`0` = merge touching/overlapping ranges only). Merged gaps are
/// drawn as well (harmless visually: the gap geometry was culled by the
/// frustum and is clipped, it just costs GPU time), which bounds the number
/// of draw calls per batch.
fn merge_ranges(ranges: &mut Vec<(u32, u32)>, max_gap: u32) {
    ranges.sort_unstable();
    if ranges.len() < 2 {
        return;
    }
    let mut write = 0usize;
    for read in 1..ranges.len() {
        let (s, e) = ranges[read];
        if s <= ranges[write].1.saturating_add(max_gap) {
            if e > ranges[write].1 {
                ranges[write].1 = e;
            }
        } else {
            write += 1;
            ranges[write] = (s, e);
        }
    }
    ranges.truncate(write + 1);
}

/// Frustum-culls the world for one camera and fills `cache.ranges` with the
/// visible draw ranges grouped by texture (reusing all scratch buffers).
fn cull_view(
    world: &CullWorld,
    camera: &Camera,
    aspect: f32,
    detailed: bool,
    cache: &mut ViewCache,
) -> CullOutcome {
    let _z = gwe_profiler::zone!("render/world_cull_view");
    // Frustum from the same `view_proj` the renderer uploads for this view.
    let vp = camera.view_proj(aspect);
    let cols = vp.to_cols_array();
    let rows = [
        [cols[0], cols[4], cols[8], cols[12]],
        [cols[1], cols[5], cols[9], cols[13]],
        [cols[2], cols[6], cols[10], cols[14]],
        [cols[3], cols[7], cols[11], cols[15]],
    ];
    let frustum = Frustum::from_view_proj(rows);
    let st: CullStats = cull_visuals(&world.bounds, &frustum, &mut cache.visible);
    // Split the rejections into far-plane vs rest (detailed stats only: a
    // second cull against the same camera with an effectively infinite far
    // plane; everything it keeps that the real frustum dropped lies beyond
    // `camera.far`).
    let mut far_culled = 0u32;
    if detailed {
        let dir = camera.target - camera.position;
        let inf = Frustum::from_camera(
            camera.position.to_array(),
            dir.to_array(),
            camera.up.to_array(),
            camera.fov_y_deg,
            aspect,
            camera.near,
            INFINITE_FAR,
        );
        let st_inf = cull_visuals(&world.bounds, &inf, &mut cache.visible_inf);
        far_culled = st_inf.visible.saturating_sub(st.visible);
    }

    // Group the visible visuals' index ranges per material batch; only
    // mapped visuals (with emitted indices) count towards the triangles.
    for br in cache.batch_ranges.iter_mut() {
        br.clear();
    }
    let mut visible_triangles: u64 = 0;
    for &vid in &cache.visible {
        let Some(Some(d)) = world.draw_by_visual.get(vid as usize) else {
            continue;
        };
        visible_triangles += d.index_count as u64 / 3;
        if let Some(br) = cache.batch_ranges.get_mut(d.batch as usize) {
            br.push((d.index_start, d.index_end()));
        }
    }
    // Exact visible runs per batch: sort, merge touching/overlapping runs.
    let mut exact_ranges = 0u32;
    let mut visible_batches = 0u32;
    for br in cache.batch_ranges.iter_mut() {
        if br.is_empty() {
            continue;
        }
        visible_batches += 1;
        merge_ranges(br, 0);
        exact_ranges += br.len() as u32;
    }
    // Draw-call budget: at most `range_budget * visible_batches` ranges, and
    // never more than the unculled batch count. Over budget, merge the
    // smallest gaps first (drawn but clipped) until the ranges fit.
    let target = if cache.range_budget == 0 {
        u32::MAX
    } else {
        visible_batches
            .saturating_mul(cache.range_budget)
            .min(world.batch_count() as u32)
    };
    if exact_ranges > target {
        let need = (exact_ranges - target) as usize;
        cache.gaps.clear();
        for br in cache.batch_ranges.iter() {
            for w in br.windows(2) {
                cache.gaps.push(w[1].0 - w[0].1);
            }
        }
        cache.gaps.sort_unstable();
        let threshold = cache
            .gaps
            .get(need.saturating_sub(1).min(cache.gaps.len().saturating_sub(1)))
            .copied()
            .unwrap_or(0);
        for br in cache.batch_ranges.iter_mut() {
            if br.len() > 1 {
                merge_ranges(br, threshold);
            }
        }
    }
    // Emit the draw list in texture order.
    cache.ranges.clear();
    let mut drawn_indices: u64 = 0;
    for &bi in &world.batch_order {
        let Some(br) = cache.batch_ranges.get_mut(bi) else {
            continue;
        };
        if br.is_empty() {
            continue;
        }
        let texture = world.batch_texture[bi];
        for &(s, e) in br.iter() {
            drawn_indices += (e - s) as u64;
            cache.ranges.push(WorldDrawRange {
                index_start: s,
                index_count: e - s,
                texture,
            });
        }
    }
    CullOutcome {
        visible_visuals: st.visible,
        culled_frustum: st.culled.saturating_sub(far_culled),
        culled_far: far_culled,
        empty_visuals: st.empty,
        unbounded_visuals: st.unbounded,
        visible_triangles,
        drawn_triangles: drawn_indices / 3,
        visible_batches,
        ranges: cache.ranges.len() as u32,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gwe_assets_xray::BoundsSource;

    fn visual_bounds(
        visual: u32,
        min: [f32; 3],
        max: [f32; 3],
        index_count: u32,
    ) -> VisualBounds {
        let center = [
            (min[0] + max[0]) * 0.5,
            (min[1] + max[1]) * 0.5,
            (min[2] + max[2]) * 0.5,
        ];
        let d = [max[0] - min[0], max[1] - min[1], max[2] - min[2]];
        let radius = 0.5 * (d[0] * d[0] + d[1] * d[1] + d[2] * d[2]).sqrt();
        VisualBounds {
            visual,
            vtype: 1,
            shader_id: 0,
            min,
            max,
            center,
            radius,
            sector: Some(0),
            batch: None,
            index_count,
            source: BoundsSource::OgfHeader,
        }
    }

    fn draw(visual: u32, batch: u16, start: u32, count: u32) -> VisualDrawRef {
        VisualDrawRef {
            visual,
            batch,
            index_start: start,
            index_count: count,
        }
    }

    /// Two batches: batch 0 uses texture 5, batch 1 uses texture 2 (so the
    /// draw order must put batch 1 first).
    fn test_world(bounds: Vec<VisualBounds>, draws: &[VisualDrawRef]) -> CullWorld {
        let mut draw_by_visual = vec![None; bounds.len()];
        for d in draws {
            draw_by_visual[d.visual as usize] = Some(*d);
        }
        let batch_texture = vec![5u32, 2u32];
        let mut batch_order: Vec<usize> = (0..batch_texture.len()).collect();
        batch_order.sort_by_key(|&bi| (batch_texture[bi], bi));
        let total_triangles = bounds
            .iter()
            .filter(|v| v.index_count >= 3)
            .map(|v| v.triangles() as u64)
            .sum();
        CullWorld {
            bounds,
            draw_by_visual,
            batch_texture,
            batch_order,
            total_triangles,
            local_space_visuals: 0,
        }
    }

    fn camera(eye: [f32; 3], target: [f32; 3], near: f32, far: f32) -> Camera {
        let mut c = Camera::look_at(
            glam::Vec3::from_array(eye),
            glam::Vec3::from_array(target),
            60.0,
        );
        c.near = near;
        c.far = far;
        c
    }

    #[test]
    fn merge_ranges_sorts_and_merges_adjacent_and_overlapping() {
        let mut r = vec![(12, 18), (0, 6), (6, 12), (24, 30), (40, 46), (43, 50)];
        merge_ranges(&mut r, 0);
        assert_eq!(r, vec![(0, 18), (24, 30), (40, 50)]);
        // Gaps up to `max_gap` are drawn through as well.
        let mut gap = vec![(0, 6), (12, 18), (30, 36)];
        merge_ranges(&mut gap, 6);
        assert_eq!(gap, vec![(0, 18), (30, 36)]);
        let mut one = vec![(3, 9)];
        merge_ranges(&mut one, 0);
        assert_eq!(one, vec![(3, 9)]);
        let mut empty: Vec<(u32, u32)> = Vec::new();
        merge_ranges(&mut empty, 0);
        assert!(empty.is_empty());
    }

    #[test]
    fn cull_keeps_visible_merges_adjacent_and_orders_by_texture() {
        let bounds = vec![
            // 0, 1: in front of the camera, adjacent ranges of batch 0.
            visual_bounds(0, [-1.0, -1.0, -1.0], [1.0, 1.0, 1.0], 6),
            visual_bounds(1, [-1.0, -1.0, -1.0], [1.0, 1.0, 1.0], 6),
            // 2: behind the camera (z = +50).
            visual_bounds(2, [-1.0, -1.0, 50.0], [1.0, 1.0, 52.0], 6),
            // 3: far beyond camera.far along -Z.
            visual_bounds(3, [-1.0, -1.0, -1000.0], [1.0, 1.0, -998.0], 6),
            // 4: in front, batch 1 (texture 2 must come first).
            visual_bounds(4, [-1.0, -1.0, -1.0], [1.0, 1.0, 1.0], 6),
            // 5: empty visual (no geometry).
            visual_bounds(5, [-1.0, -1.0, -1.0], [1.0, 1.0, 1.0], 0),
        ];
        let draws = [
            draw(0, 0, 0, 6),
            draw(1, 0, 6, 6),
            draw(2, 1, 12, 6),
            draw(3, 0, 18, 6),
            draw(4, 1, 24, 6),
        ];
        let world = test_world(bounds, &draws);
        let cam = camera([0.0, 0.0, 5.0], [0.0, 0.0, 0.0], 0.1, 100.0);
        let mut cache = ViewCache::new(world.batch_count());
        let out = cull_view(&world, &cam, 16.0 / 9.0, true, &mut cache);
        assert_eq!(out.visible_visuals, 3, "visuals 0, 1 and 4 are visible");
        assert_eq!(out.empty_visuals, 1, "visual 5 is empty");
        assert_eq!(out.unbounded_visuals, 0);
        assert_eq!(out.culled_far, 1, "visual 3 is beyond the far plane");
        assert_eq!(out.culled_frustum, 1, "visual 2 is behind the camera");
        // Adjacent ranges of batch 0 merged (0..12), batch 1 first (texture 2).
        assert_eq!(out.visible_batches, 2);
        assert_eq!(out.ranges, 2);
        assert_eq!(
            cache.ranges,
            vec![
                WorldDrawRange {
                    index_start: 24,
                    index_count: 6,
                    texture: 2,
                },
                WorldDrawRange {
                    index_start: 0,
                    index_count: 12,
                    texture: 5,
                },
            ]
        );
        // Without the detailed split the far-culled visual counts as frustum.
        let mut cache2 = ViewCache::new(world.batch_count());
        let out2 = cull_view(&world, &cam, 16.0 / 9.0, false, &mut cache2);
        assert_eq!(out2.culled_far, 0);
        assert_eq!(out2.culled_frustum, 2);
        assert_eq!(cache2.ranges, cache.ranges);

        // Turn around: only the visual behind (2) is in front of the camera.
        let cam_back = camera([0.0, 0.0, 5.0], [0.0, 0.0, 10.0], 0.1, 100.0);
        let out3 = cull_view(&world, &cam_back, 16.0 / 9.0, false, &mut cache);
        assert_eq!(out3.visible_visuals, 1);
        assert_eq!(cache.ranges.len(), 1);
        assert_eq!(cache.ranges[0].index_start, 12);
        assert_eq!(cache.ranges[0].texture, 2);
    }

    #[test]
    fn far_distance_cuts_visible_geometry() {
        // Visual 10..12 m in front of the camera along -Z.
        let bounds = vec![visual_bounds(
            0,
            [-2.0, -2.0, -12.0],
            [2.0, 2.0, -10.0],
            6,
        )];
        let world = test_world(bounds, &[draw(0, 0, 0, 6)]);
        let mut cache = ViewCache::new(world.batch_count());
        // far = 100 m: visible.
        let cam = camera([0.0, 0.0, 0.0], [0.0, 0.0, -1.0], 0.1, 100.0);
        let out = cull_view(&world, &cam, 16.0 / 9.0, true, &mut cache);
        assert_eq!(out.visible_visuals, 1);
        assert_eq!(cache.ranges.len(), 1);
        // far = 5 m: the near face at z = -10 is beyond the far plane.
        let cam_near = camera([0.0, 0.0, 0.0], [0.0, 0.0, -1.0], 0.1, 5.0);
        let out = cull_view(&world, &cam_near, 16.0 / 9.0, true, &mut cache);
        assert_eq!(out.visible_visuals, 0);
        assert_eq!(out.culled_far, 1);
        assert!(cache.ranges.is_empty());
        // A box straddling the far plane is kept (conservative).
        let cam_mid = camera([0.0, 0.0, 0.0], [0.0, 0.0, -1.0], 0.1, 12.0);
        let out = cull_view(&world, &cam_mid, 16.0 / 9.0, true, &mut cache);
        assert_eq!(out.visible_visuals, 1);
        assert_eq!(out.culled_far, 0);
    }

    #[test]
    fn non_adjacent_ranges_of_one_batch_stay_separate() {
        let bounds = vec![
            visual_bounds(0, [-1.0, -1.0, -1.0], [1.0, 1.0, 1.0], 6),
            visual_bounds(1, [-1.0, -1.0, -1.0], [1.0, 1.0, 1.0], 6),
        ];
        let world = test_world(bounds, &[draw(0, 1, 0, 6), draw(1, 1, 12, 6)]);
        let cam = camera([0.0, 0.0, 5.0], [0.0, 0.0, 0.0], 0.1, 100.0);
        let mut cache = ViewCache::new(world.batch_count());
        // Unlimited range budget (`0`): exact runs stay separate.
        cache.range_budget = 0;
        let out = cull_view(&world, &cam, 16.0 / 9.0, true, &mut cache);
        assert_eq!(out.visible_visuals, 2);
        assert_eq!(out.visible_batches, 1);
        assert_eq!(out.visible_triangles, 4);
        assert_eq!(out.drawn_triangles, 4);
        assert_eq!(out.ranges, 2, "a gap keeps the two ranges separate");
        assert_eq!(
            cache.ranges,
            vec![
                WorldDrawRange {
                    index_start: 0,
                    index_count: 6,
                    texture: 2,
                },
                WorldDrawRange {
                    index_start: 12,
                    index_count: 6,
                    texture: 2,
                },
            ]
        );
        // Budget `1 * visible_batches`: the gap is drawn through as well, one
        // draw call instead of two (the 6 gap indices are clipped by the GPU).
        cache.range_budget = 1;
        let out = cull_view(&world, &cam, 16.0 / 9.0, true, &mut cache);
        assert_eq!(out.ranges, 1, "budget merges the gap into one draw");
        assert_eq!(out.visible_triangles, 4);
        assert_eq!(out.drawn_triangles, 6);
        assert_eq!(
            cache.ranges,
            vec![WorldDrawRange {
                index_start: 0,
                index_count: 18,
                texture: 2,
            }]
        );
    }

    #[test]
    fn visual_without_emitted_indices_is_culled_or_ignored() {
        // A visible visual whose id has no emitted range contributes nothing.
        let bounds = vec![visual_bounds(0, [-1.0, -1.0, -1.0], [1.0, 1.0, 1.0], 6)];
        let world = test_world(bounds, &[]);
        let cam = camera([0.0, 0.0, 5.0], [0.0, 0.0, 0.0], 0.1, 100.0);
        let mut cache = ViewCache::new(world.batch_count());
        let out = cull_view(&world, &cam, 16.0 / 9.0, true, &mut cache);
        assert_eq!(out.visible_visuals, 1);
        assert_eq!(out.visible_batches, 0);
        assert_eq!(out.ranges, 0);
        assert!(cache.ranges.is_empty());
    }

    #[test]
    fn camera_key_is_stable_for_equal_cameras() {
        let a = camera([0.0, 0.0, 5.0], [0.0, 0.0, 0.0], 0.1, 100.0);
        let b = camera([0.0, 0.0, 5.0], [0.0, 0.0, 0.0], 0.1, 100.0);
        let c = camera([0.1, 0.0, 5.0], [0.0, 0.0, 0.0], 0.1, 100.0);
        assert_eq!(
            a.view_proj(16.0 / 9.0).to_cols_array(),
            b.view_proj(16.0 / 9.0).to_cols_array()
        );
        assert_ne!(
            a.view_proj(16.0 / 9.0).to_cols_array(),
            c.view_proj(16.0 / 9.0).to_cols_array()
        );
    }

    /// Real-level cull check: a camera at the level centre sees a fraction of
    /// the visuals/batches, a smaller far distance sees no more, and every
    /// visible range stays inside the world index buffer. Skipped without
    /// game data.
    #[test]
    fn real_level_cull_reduces_visible_visuals_and_batches() {
        const ROOT: &str = r"D:\Games\GlobalWarRust";
        if !std::path::Path::new(ROOT).exists() {
            eprintln!("skip: {ROOT} is not present");
            return;
        }
        for name in ["labx8", "factory"] {
            if !std::path::Path::new(ROOT)
                .join("levels")
                .join(name)
                .join("level")
                .exists()
            {
                continue;
            }
            let a = crate::level::load(ROOT, Some(name))
                .unwrap_or_else(|e| panic!("load {name}: {e}"));
            let world = CullWorld::from_assets(&a)
                .unwrap_or_else(|| panic!("{name}: no cullable world (no visual draw map)"));
            let index_len = a.mesh.indices.len() as u32;
            let mut cache = ViewCache::new(world.batch_count());
            // Stand in the middle of the level at eye height looking along +X,
            // far 600 m (the play-mode distance).
            let (umin, umax) = a.bounds.union_aabb().expect("bounds");
            let eye = [
                (umin[0] + umax[0]) * 0.5,
                umin[1] + 1.7,
                (umin[2] + umax[2]) * 0.5,
            ];
            let cam = camera(eye, [eye[0] + 100.0, eye[1], eye[2]], 0.1, 600.0);
            let near_out = cull_view(&world, &cam, 16.0 / 9.0, true, &mut cache);
            assert!(
                near_out.visible_visuals > 0 && near_out.visible_visuals < world.bounds.len() as u32,
                "{name}: visible {} of {}",
                near_out.visible_visuals,
                world.bounds.len()
            );
            assert!(
                near_out.visible_batches < world.batch_count() as u32,
                "{name}: visible batches {} of {}",
                near_out.visible_batches,
                world.batch_count()
            );
            assert!(
                near_out.visible_triangles < world.total_triangles,
                "{name}: visible triangles {} of {}",
                near_out.visible_triangles,
                world.total_triangles
            );
            assert_eq!(
                near_out.visible_visuals + near_out.culled_frustum + near_out.culled_far,
                world.bounds.len() as u32 - near_out.empty_visuals
            );
            let mut covered = 0u64;
            for r in &cache.ranges {
                assert!(r.index_count > 0 && r.index_count % 3 == 0);
                assert!(r.index_start % 3 == 0);
                assert!(r.index_start + r.index_count <= index_len);
                covered += r.index_count as u64;
            }
            assert_eq!(
                covered,
                near_out.drawn_triangles * 3,
                "{name}: merged ranges must cover exactly the drawn triangles"
            );
            assert!(
                near_out.visible_triangles <= near_out.drawn_triangles,
                "{name}: drawn {} >= visible {}",
                near_out.drawn_triangles,
                near_out.visible_triangles
            );
            // Ranges are non-overlapping and ordered by texture.
            let mut sorted = cache.ranges.clone();
            sorted.sort_unstable_by_key(|r| (r.texture, r.index_start));
            assert_eq!(sorted, cache.ranges, "{name}: ranges grouped by texture");
            for w in cache.ranges.windows(2) {
                if w[0].texture == w[1].texture {
                    assert!(
                        w[0].index_start + w[0].index_count < w[1].index_start,
                        "{name}: ranges of one texture must not touch or overlap"
                    );
                }
            }
            // A shorter far distance never sees more and cuts something.
            let cam_near = camera(eye, [eye[0] + 100.0, eye[1], eye[2]], 0.1, 120.0);
            let mut cache2 = ViewCache::new(world.batch_count());
            let far_near = cull_view(&world, &cam_near, 16.0 / 9.0, true, &mut cache2);
            assert!(
                far_near.visible_visuals <= near_out.visible_visuals,
                "{name}: far 120 sees {} vs far 600 sees {}",
                far_near.visible_visuals,
                near_out.visible_visuals
            );
            assert!(
                far_near.culled_far > 0,
                "{name}: far 120 must cut something (got {})",
                far_near.culled_far
            );
        }
    }

    /// Real-level GPU check of the range draw path and the culler cache:
    /// drawing every visual range reproduces the full-batch image pixel for
    /// pixel, and a static camera reuses the cached draw list (view not due /
    /// unchanged `view_proj`). Skipped without game data or a GPU device.
    #[test]
    fn real_level_visual_ranges_match_full_batch_render() {
        use gwe_rhi::{DeviceDesc, RhiInstance};
        use gwe_render::{Renderer, RendererConfig, WorldDrawRange};

        const ROOT: &str = r"D:\Games\GlobalWarRust";
        if !std::path::Path::new(ROOT).exists() {
            eprintln!("skip: {ROOT} is not present");
            return;
        }
        let a = crate::level::load(ROOT, Some("labx8")).unwrap();
        let Ok(inst) = gwe_rhi_wgpu::WgpuInstance::new() else {
            return;
        };
        let Ok(dev) = inst.open_device(None, &DeviceDesc::default()) else {
            return;
        };
        let device: std::sync::Arc<dyn gwe_rhi::Device> = std::sync::Arc::from(dev);
        let mut r = Renderer::new(
            device.clone(),
            RendererConfig {
                width: 320,
                height: 180,
                surface_format: None,
            },
        )
        .unwrap();
        r.set_world_batches(&a.mesh, &a.textures, &a.batches)
            .unwrap();
        let capture = |r: &mut Renderer| -> Vec<u8> {
            device.poll(true);
            device.read_texture(r.primary_texture()).unwrap().data
        };
        // Full batches, captured on an even frame once the Primary composite
        // reads secondary targets of the same configuration.
        for _ in 0..5 {
            r.frame(None).unwrap();
        }
        let full = capture(&mut r);
        // Every visual as its own draw range, grouped by texture.
        let mut ranges: Vec<WorldDrawRange> = a
            .visuals
            .iter()
            .map(|d| WorldDrawRange {
                index_start: d.index_start,
                index_count: d.index_count,
                texture: a.batches[d.batch as usize].texture,
            })
            .collect();
        ranges.sort_unstable_by_key(|x| (x.texture, x.index_start));
        for vi in 0..3 {
            r.set_world_view_ranges(vi, &ranges).unwrap();
        }
        for _ in 0..4 {
            r.frame(None).unwrap();
        }
        let ranged = capture(&mut r);
        assert_eq!(full.len(), ranged.len());
        let diff = full
            .iter()
            .zip(ranged.iter())
            .filter(|(x, y)| x != y)
            .count();
        assert_eq!(
            diff, 0,
            "all-visual ranges must reproduce the full-batch image ({diff} bytes differ)"
        );
        // Culler cache: frame 9 (odd) renders Primary + ScopeLens only, frame
        // 10 (even) renders all three views; the static cameras make the
        // second cull of Primary/ScopeLens a cache hit.
        let mut ctx = CullContext::new(&a, r.views(), false, DEFAULT_RANGE_BUDGET_FACTOR)
            .expect("labx8 has a visual draw map");
        assert!(ctx.uncullable_visuals() <= ctx.total_visuals() as u32);
        assert_eq!(r.frame_index() % 2, 1);
        ctx.update(&mut r);
        assert_eq!((ctx.acc[0].passes, ctx.acc[1].passes, ctx.acc[2].passes), (1, 1, 0));
        r.frame(None).unwrap();
        ctx.update(&mut r);
        assert_eq!(ctx.acc[0].cache_hits, 1);
        assert_eq!(ctx.acc[1].cache_hits, 1);
        assert_eq!(ctx.acc[2].passes, 1);
        r.frame(None).unwrap();
        ctx.update(&mut r);
        assert_eq!(ctx.acc[0].cache_hits, 2);
        assert_eq!(ctx.acc[2].skipped, 2);
        assert!(!ctx.report_lines().is_empty());
    }
}

