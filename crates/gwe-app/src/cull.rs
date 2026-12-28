//! Mandatory world visibility (items and forbidden ranges), followed by
//! optional per-view spatial culling (sector graph, frustum, far distance).
//!
//! `LevelAssets::visuals` maps every `level` visual to one contiguous index
//! range of the merged world index buffer; `LevelAssets::bounds` carries the
//! world-space AABB / bounding sphere of every visual (OGF header box — the
//! same `vis.box` X-Ray's `FBasicVisual` culls against) and its sector.
//!
//! Per active view this module:
//! 1. builds the view frustum from the view camera (`Camera::view_proj` with
//!    the view's target aspect — the exact matrix the renderer uploads),
//! 2. portal-culls: the sector/portal graph of the level
//!    (`gwe_assets_xray::SectorGraph`) is traversed from the sector the eye
//!    is in (`PortalCuller::visible_sectors`, conservative beam/portal-clip
//!    traversal) and every visual of a sector outside the visible set is
//!    dropped — checked against the visible-sector generation marks
//!    (`ViewCache::sector_visible`), sectorless visuals stay visible,
//! 3. frustum-culls the remaining visuals (AABB vs the six planes; the far
//!    plane is the distance limit, so `camera.far` / `--view-far` cuts
//!    everything beyond it),
//! 4. groups the visible visuals' index ranges per material batch, sorts
//!    them by start, merges adjacent/overlapping ranges (one draw call per
//!    merged run), orders the batches by texture (as the renderer does) and
//!    hands the resulting draw list to the renderer for that view
//!    (`Renderer::set_world_view_ranges`).
//!
//! Zero allocations per frame: the visible-id list, per-batch range lists,
//! merged draw list, sector marks and camera key live in per-view reusable
//! buffers. A view whose `view_proj` did not change since its last cull
//! (static cameras, `--play` standing still) reuses its cached draw list
//! without running the cull again, and views not due this frame
//! (`frame_interval > 1`) are not re-culled at all. `--no-portal-cull`
//! disables step 2 (frustum/far only, the `R-1` baseline).
//!
//! Scope: sector/portal + frustum + far distance. No occlusion culling, no
//! LOD; tree visuals are tested with their OGF header box (already world
//! space, see `BoundsSource`), no vertex scan.

use std::time::Instant;
use std::sync::Arc;

use gwe_assets_xray::{Frustum, PortalCamera, PortalCuller, SectorGraph, VisualBounds};
use gwe_render::{
    compute_shadow_cascades, Camera, Renderer, RenderView, ShadowCascades, WorldBatchRange,
    MAX_SHADOW_CASCADES,
};

use crate::level::{LevelAssets, VisualDrawRef};
use crate::items_app::ItemsApp;

#[cfg(test)]
#[path = "visibility_tests.rs"]
mod visibility_tests;

#[path = "cull_spatial.rs"]
mod cull_spatial;
use cull_spatial::{ShadowBvh, ShadowQueryStats};

/// Maximum number of extra (merged-through) indices a budgeted draw list may
/// add per pass, as a fraction of its visible indices (`visible / 2`).
pub const MERGE_EXTRA_INDEX_DIV: u64 = 2;
/// Absolute cap on the extra merged indices of one draw list, independent of
/// the relative limit above (very large visible sets still stop merging).
pub const MERGE_EXTRA_INDEX_ABS_CAP: u64 = 1 << 18;

/// Extra merged indices allowed for a draw list of `visible_indices` visible
/// indices (plan 92 R1): `min(visible / 2, abs cap)`. The budget merge stops
/// once the next (cheapest remaining) gap would exceed this price, even if the
/// draw-call target is not reached.
pub fn merge_extra_index_cap(visible_indices: u64) -> u64 {
    (visible_indices / MERGE_EXTRA_INDEX_DIV).min(MERGE_EXTRA_INDEX_ABS_CAP)
}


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
    /// Triangles of the merged world index buffer (unique geometry).
    total_triangles: u64,
    /// Triangles summed over the bounds table entries (`b.triangles()`:
    /// counts duplicate-range visuals too, so it matches the per-visual
    /// sector-pass statistics).
    bounds_triangles: u64,
    /// Mapped visuals with geometry baked in local space that the app draws
    /// without a placement transform. Always `0` now: tree instances
    /// (`MT_TREE_ST` / `MT_TREE_PM`) are baked into world space with their
    /// `OGF_TREEDEF2` transform and culled by their real world bounds.
    local_space_visuals: u32,
    /// Camera-independent state shared by all views and shadow cascades.
    visibility: VisibilitySnapshot,
    /// Explicitly forbidden index intervals (plan 92 R1): alternative LOD
    /// variants, unloaded pages, replaced HLOD children. A budget merge gap
    /// overlapping one is never bridged, exactly like a hidden visual range.
    forbidden: Vec<(u32, u32)>,
    /// Bumped whenever [`CullWorld::forbidden`] changes (part of the cull /
    /// shadow cache decision keys).
    forbidden_revision: u64,
    /// Sector / portal graph of the level (portal culling). `None` when the
    /// level has no `level` sector table (fallback geometry): the cull then
    /// stays frustum + far only.
    /// behind an `Arc` so its address is stable: the cached `PortalCuller`
    /// of `CullContext` borrows it (see `CullContext::ensure_portal_culler`).
    graph: Option<Arc<SectorGraph>>,
    /// Static BVH over the visual bounds: all cascades of a view are answered
    /// in one traversal with a cascade intersection mask (plan 92 R3).
    bvh: ShadowBvh,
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
        let bounds_triangles: u64 = assets
            .bounds
            .visuals
            .iter()
            .filter(|b| b.index_count >= 3)
            .map(|b| b.triangles() as u64)
            .sum();
        // Tree visuals (`MT_TREE_ST`/`MT_TREE_PM`) are baked into world space
        // with their `OGF_TREEDEF2` transform (level.rs), so their world
        // bounds — the `OGF_HEADER` box X-Ray's `vis.box` uses — describe the
        // drawn geometry exactly and need no always-visible inflation: they
        // go through the same sector / frustum / far culling as everything
        // else.
        let visibility = VisibilitySnapshot::new(&draw_by_visual, &batch_texture);
        Some(Self {
            bounds: assets.bounds.visuals.clone(),
            draw_by_visual,
            batch_texture,
            batch_order,
            total_triangles,
            bounds_triangles,
            local_space_visuals: 0,
            visibility,
            forbidden: Vec::new(),
            forbidden_revision: 0,
            graph: if assets.sectors.sectors.is_empty() {
                None
            } else {
                Some(Arc::new(assets.sectors.clone()))
            },
            bvh: ShadowBvh::build(&assets.bounds.visuals),
        })
    }

    fn batch_count(&self) -> usize {
        self.batch_texture.len()
    }

    fn refresh_visibility(&mut self) {
        self.visibility.rebuild(&self.draw_by_visual, &self.batch_texture, &self.forbidden);
    }
}

/// One level-local snapshot. Saves supply stable spawn keys through ItemsApp;
/// the render thread only sees the visual IDs of the current level layout.
/// The complete allowed list is independent of bounds, portals, BVH and
/// range budgeting. Rebuild only on publication or an actual mask change.
#[derive(Default)]
struct VisibilitySnapshot {
    hidden: Vec<bool>,
    revision: u64,
    allowed: Vec<u32>,
    ranges: Vec<WorldBatchRange>,
    excluded: Vec<(u32, u32)>,
}

impl VisibilitySnapshot {
    fn new(draws: &[Option<VisualDrawRef>], textures: &[u32]) -> Self {
        let mut snapshot = Self::default();
        snapshot.rebuild(draws, textures, &[]);
        snapshot
    }

    fn rebuild(&mut self, draws: &[Option<VisualDrawRef>], textures: &[u32], forbidden: &[(u32, u32)]) {
        self.excluded.clear();
        self.excluded.extend_from_slice(forbidden);
        for (visual, &hidden) in self.hidden.iter().enumerate() {
            if hidden {
                if let Some(draw) = &draws[visual] {
                    self.excluded.push((draw.index_start, draw.index_end()));
                }
            }
        }
        merge_ranges(&mut self.excluded, 0, &[]);
        self.allowed.clear();
        self.allowed.extend(draws.iter().flatten().filter_map(|d| {
            (d.index_count > 0 && !gap_has_forbidden(d.index_start, d.index_end(), &self.excluded))
                .then_some(d.visual)
        }));
        self.allowed.sort_unstable_by_key(|&id| {
            let d = draws[id as usize].unwrap();
            (textures[d.batch as usize], d.batch, d.index_start)
        });
        self.ranges.clear();
        for &id in &self.allowed {
            let d = draws[id as usize].unwrap();
            let batch = u32::from(d.batch);
            if let Some(last) = self.ranges.last_mut() {
                if last.batch == batch && last.index_start + last.index_count == d.index_start {
                    last.index_count += d.index_count;
                    continue;
                }
            }
            self.ranges.push(WorldBatchRange {
                batch,
                index_start: d.index_start,
                index_count: d.index_count,
            });
        }
    }
}

/// Everything the per-cascade shadow caster lists depend on: the **real light
/// matrices** of the cascades (texel snapping and depth margin included, so a
/// camera motion that does not change the snapped light boxes keeps the cached
/// lists) plus the hidden / forbidden revision of the world (plan 92 R3).
#[derive(Clone, PartialEq)]
struct ShadowKey {
    count: u32,
    matrices: [[f32; 16]; MAX_SHADOW_CASCADES as usize],
    hidden_revision: u64,
    forbidden_revision: u64,
}

impl ShadowKey {
    fn new(cascades: &ShadowCascades, hidden_revision: u64, forbidden_revision: u64) -> Self {
        let count = cascades.count.min(MAX_SHADOW_CASCADES);
        let mut matrices = [[0.0f32; 16]; MAX_SHADOW_CASCADES as usize];
        for c in 0..count as usize {
            matrices[c] = cascades.cascades[c].view_proj.to_cols_array();
        }
        Self {
            count,
            matrices,
            hidden_revision,
            forbidden_revision,
        }
    }
}

/// One merge candidate gap of the range-budget pass (plan 92 R1): price
/// (`gap`), owning batch number and the start of the right run (deterministic
/// tie-break by batch and position, so equal prices never overshoot).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct GapCandidate {
    gap: u32,
    batch: u32,
    left_end: u32,
    right_start: u32,
}

/// Per-view reusable cull buffers + cached draw list.
struct ViewCache {
    /// Whether `key`/`ranges` hold a valid cull result.
    valid: bool,
    /// `view_proj` of the cached result (16 floats, column major) — a change
    /// means the camera moved and the view has to be culled again.
    key: [f32; 16],
    /// Hidden / forbidden revisions the cached view draw list was built with.
    view_hidden_revision: u64,
    view_forbidden_revision: u64,
    /// Shadow decision key of the cached cascade lists (`None` = none built).
    shadow_key: Option<ShadowKey>,
    /// Culled draw list of the view (also handed to the renderer).
    ranges: Vec<WorldBatchRange>,
    /// Visible visual ids (scratch, reused).
    visible: Vec<u32>,
    /// Per-batch `(start, end)` index ranges (scratch, reused).
    batch_ranges: Vec<Vec<(u32, u32)>>,
    /// Renderer currently holds these ranges for the view.
    applied: bool,
    /// Merged-range budget per visible batch (`0` = unlimited exact ranges).
    range_budget: u32,
    /// Merge candidate gaps of all batches (scratch, reused).
    gap_candidates: Vec<GapCandidate>,
    /// Chosen `(batch, right_start)` gap boundaries to merge (scratch, reused).
    chosen_gaps: Vec<(u32, u32)>,
    /// Visible-sector generation marks of the last portal pass
    /// (`sector_visible[s] == sector_gen` = sector `s` is visible); length
    /// grows to the sector count of the graph once and is reused.
    sector_visible: Vec<u32>,
    /// Generation stamp of the last portal pass (`0` = none yet).
    sector_gen: u32,
    /// Per-cascade shadow caster visual ids from the BVH query (scratch,
    /// reused; length == MAX_SHADOW_CASCADES).
    shadow_caster_lists: Vec<Vec<u32>>,
    /// Last BVH query statistics (nodes / visuals tested).
    shadow_query: ShadowQueryStats,
    /// Per-cascade shadow caster draw lists (index == cascade) handed to the
    /// renderer (`Renderer::set_world_shadow_cascades`).
    shadow_ranges: Vec<Vec<WorldBatchRange>>,
    /// Number of cascades in `shadow_ranges` (`0` = shadows off / none).
    shadow_cascades: u32,
    /// Renderer currently holds these shadow caster lists for the view.
    shadow_applied: bool,
    /// The last shadow install failed: the renderer holds no list (degraded
    /// conservative caster set) and the install is retried on the next due
    /// frame; a success clears this and counts a recovery (plan 92 R3).
    shadow_failed: bool,
}

impl ViewCache {
    fn new(batch_count: usize) -> Self {
        Self {
            valid: false,
            key: [f32::NAN; 16],
            view_hidden_revision: 0,
            view_forbidden_revision: 0,
            shadow_key: None,
            ranges: Vec::new(),
            visible: Vec::new(),
            batch_ranges: vec![Vec::new(); batch_count],
            applied: false,
            range_budget: 1,
            gap_candidates: Vec::new(),
            chosen_gaps: Vec::new(),
            sector_visible: Vec::new(),
            sector_gen: 0,
            shadow_caster_lists: (0..MAX_SHADOW_CASCADES as usize)
                .map(|_| Vec::new())
                .collect(),
            shadow_query: ShadowQueryStats::default(),
            shadow_ranges: (0..MAX_SHADOW_CASCADES as usize)
                .map(|_| Vec::new())
                .collect(),
            shadow_cascades: 0,
            shadow_applied: false,
            shadow_failed: false,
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
    /// Due frames whose view list was cached but whose shadow cascade lists
    /// were rebuilt (shadow settings / sun / hidden mask changed while the
    /// camera stood still; plan 52 §4.5).
    shadow_rebuilds: u64,
    /// Due frames skipped because the view is not rendered this frame
    /// (`frame_interval > 1`).
    skipped: u64,
    cull_ms_sum: f64,
    visible_visuals_sum: u64,
    culled_frustum_sum: u64,
    culled_far_sum: u64,
    /// Portal pass: sectors visible per pass (sum) and visuals dropped by
    /// the sector test.
    sectors_visible_sum: u64,
    sector_culled_sum: u64,
    /// Visuals / triangles left after the sector pass (before the frustum).
    after_sector_visuals_sum: u64,
    after_sector_triangles_sum: u64,
    visible_triangles_sum: u64,
    drawn_triangles_sum: u64,
    visible_batches_sum: u64,
    ranges_sum: u64,
    /// Range-budget diagnostics (plan 92 R1): exact runs before the budget,
    /// candidate gaps, merges applied, gaps refused by a forbidden interval,
    /// extra drawn indices added by merging, material switches of the emitted
    /// draw list.
    exact_ranges_sum: u64,
    gap_candidates_sum: u64,
    merges_sum: u64,
    forbidden_skips_sum: u64,
    added_indices_sum: u64,
    material_switches_sum: u64,
    /// Shadow install degradations (atomic cascade set rejected, renderer
    /// fell back to the conservative caster set) and recoveries on a later
    /// successful frame (plan 92 R3).
    shadow_degraded: u64,
    shadow_recoveries: u64,
    /// BVH query work of the shadow rebuilds: nodes visited / visuals tested.
    shadow_nodes_sum: u64,
    shadow_tested_sum: u64,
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

/// A rejected list leaves the previous frame installed. Replace it with
/// the complete allowed set, never with unmasked batches from the GPU.
fn install_view(
    renderer: &mut Renderer,
    view: usize,
    cache: &ViewCache,
    snapshot: &VisibilitySnapshot,
) -> bool {
    if let Err(e) = renderer.set_world_view_batches(view, &cache.ranges) {
        log::warn!("world culling: view {view} rejected ({e}), drawing all allowed geometry");
        if let Err(e) = renderer.set_world_view_batches(view, &snapshot.ranges) {
            log::error!("world culling: invalid fallback for view {view} ({e})");
            let _ = renderer.set_world_view_batches(view, &[]);
        }
        return false;
    }
    true
}

/// Atomically installs the prepared per-cascade shadow lists of one view in
/// the renderer (plan 92 R3). On rejection use all allowed casters, then
/// the install is retried on the next due frame and the first success counts
/// a recovery.
fn install_shadow_lists(
    renderer: &mut Renderer,
    view: usize,
    cache: &mut ViewCache,
    acc: &mut ViewAcc,
    name: &str,
    snapshot: &VisibilitySnapshot,
) {
    if cache.shadow_cascades == 0 {
        cache.shadow_applied = false;
        return;
    }
    let count = cache.shadow_cascades.min(MAX_SHADOW_CASCADES) as usize;
    let lists = &cache.shadow_ranges[..count];
    match renderer.set_world_shadow_cascades(view, lists) {
        Ok(()) => {
            if cache.shadow_failed {
                acc.shadow_recoveries += 1;
                log::info!(
                    "world culling: view {name} shadow caster lists restored after degradation"
                );
            }
            cache.shadow_applied = true;
            cache.shadow_failed = false;
        }
        Err(e) => {
            log::warn!(
                "world culling: view {name} shadow caster lists rejected ({e}); using the conservative world caster set"
            );
            let fallback = vec![snapshot.ranges.clone(); count];
            if let Err(e) = renderer.set_world_shadow_cascades(view, &fallback) {
                log::error!("world culling: invalid shadow fallback for view {view} ({e})");
                let _ = renderer.set_world_shadow_cascades(view, &vec![Vec::new(); count]);
            }
            cache.shadow_applied = false;
            if !cache.shadow_failed {
                acc.shadow_degraded += 1;
            }
            cache.shadow_failed = true;
        }
    }
}

/// Per-view world culling context of the app (zero-alloc per frame once
/// warmed up). Owns a copy of the visual bounds / draw map / sector graph of
/// the loaded level, so it outlives the CPU `LevelAssets` dropped after GPU
/// upload.
pub struct CullContext {
    /// Cached portal traversal culler: its scratch buffers are sized from the
    /// sector graph held by `world.graph` (behind an `Arc`, stable address).
    /// `None` until the first portal cull / when the level has no sector
    /// graph. Declared before `world` so it is dropped before the graph it
    /// borrows (see `ensure_portal_culler`).
    portal_culler: Option<PortalCuller<'static>>,
    /// Identity of the graph the cached culler was built for: `(ptr,
    /// sectors, portals)`. A different graph (re)builds the culler.
    portal_graph_key: Option<(usize, usize, usize)>,
    world: CullWorld,
    detailed: bool,
    /// False for the diagnostic full draw. Item state is always enforced.
    spatial: bool,
    /// Portal (sector graph) culling on top of the frustum pass
    /// (`--no-portal-cull` clears it).
    portal: bool,
    views: Vec<ViewCache>,
    acc: Vec<ViewAcc>,
    names: Vec<String>,
    /// Visible visuals / batches of the most recent [`CullContext::update`]
    /// (max over the views processed that frame; statistics overlay).
    last_visible_visuals: u32,
    last_visible_batches: u32,
}

impl CullContext {
    /// Builds the context from a loaded level and the renderer's views.
    /// Returns `None` when the level has no visual draw map (fallback VB/IB
    /// pairing path) — culling is then disabled and every view draws the
    /// full material batches. Portal culling (when the level carries a
    /// sector graph) is enabled; see [`CullContext::with_portal_culling`].
    pub fn new(
        assets: &LevelAssets,
        views: &[RenderView],
        detailed: bool,
        range_budget: u32,
    ) -> Option<Self> {
        let world = CullWorld::from_assets(assets)?;
        let batch_count = world.batch_count();
        Some(Self {
            portal_culler: None,
            portal_graph_key: None,
            world,
            detailed,
            spatial: true,
            portal: true,
            views: (0..views.len())
                .map(|_| {
                    let mut c = ViewCache::new(batch_count);
                    c.range_budget = range_budget;
                    c
                })
                .collect(),
            acc: (0..views.len()).map(|_| ViewAcc::default()).collect(),
            names: views.iter().map(|v| v.name.clone()).collect(),
            last_visible_visuals: 0,
            last_visible_batches: 0,
        })
    }

    /// Common startup boundary for windowed and headless rendering. A load
    /// may have completed before either the GPU or this context existed.
    pub fn from_scene(
        assets: Option<&LevelAssets>,
        views: &[RenderView],
        items: Option<&ItemsApp>,
        cfg: &crate::Config,
    ) -> Option<Self> {
        let mut ctx = Self::new(assets?, views, cfg.cull_stats, cfg.cull_budget)?
            .with_portal_culling(!cfg.no_portal_cull);
        ctx.spatial = !cfg.no_cull;
        if let Some(items) = items {
            ctx.restore_items(items);
        }
        Some(ctx)
    }

    /// Enables / disables portal (sector graph) culling on top of the
    /// frustum pass (`--no-portal-cull`). Enabled by default; a level
    /// without a sector graph keeps frustum-only culling either way.
    pub fn with_portal_culling(mut self, enabled: bool) -> Self {
        self.portal = enabled;
        self
    }
    /// Switches portal (sector graph) culling at runtime (`r_portal_cull`):
    /// cancels the cached draw lists so the next update re-culls.
    pub fn set_portal_culling(&mut self, enabled: bool) {
        if self.portal != enabled {
            self.portal = enabled;
            for cache in self.views.iter_mut() {
                cache.valid = false;
            }
        }
    }

    /// Visible visuals / batches of the most recent [`CullContext::update`]
    /// (max over the views processed that frame).
    pub fn last_frame_stats(&self) -> (u32, u32) {
        (self.last_visible_visuals, self.last_visible_batches)
    }

    /// `true` when a sector graph is loaded and portal culling is on.
    pub fn portal_culling(&self) -> bool {
        self.spatial && self.portal && self.world.graph.is_some()
    }

    /// Number of sectors in the loaded sector graph (`0` = none).
    pub fn sector_count(&self) -> usize {
        self.world.graph.as_ref().map_or(0, |g| g.sectors.len())
    }

    /// Number of portals in the loaded sector graph (`0` = none).
    pub fn portal_count(&self) -> usize {
        self.world.graph.as_ref().map_or(0, |g| g.portals.len())
    }

    /// Number of visuals in the level bounds table.
    pub fn total_visuals(&self) -> usize {
        self.world.bounds.len()
    }

    /// Number of material batches of the world mesh.
    pub fn total_batches(&self) -> usize {
        self.world.batch_count()
    }

    /// Mapped local-space visuals kept always visible (see
    /// `CullWorld::local_space_visuals`). Always `0`: tree instances are
    /// baked into world space and culled by their real bounds.
    pub fn uncullable_visuals(&self) -> u32 {
        self.world.local_space_visuals
    }

    /// Hides the given level visual ids from every view and shadow pass
    /// (picked-up world items). Returns the number of newly hidden visuals;
    /// cached draw lists are invalidated so the next
    /// [`CullContext::update`] re-culls without them.
    fn hide_visuals(&mut self, visuals: impl IntoIterator<Item = u32>) -> usize {
        let hidden = &mut self.world.visibility.hidden;
        hidden.resize(self.world.draw_by_visual.len(), false);
        let mut newly = 0usize;
        for visual in visuals {
            if let Some(slot) = hidden.get_mut(visual as usize) {
                if !*slot {
                    *slot = true;
                    newly += 1;
                }
            }
        }
        if newly > 0 {
            self.items_changed();
        }
        newly
    }

    /// Replace the previous world's state in one publication, including
    /// restoring items when going back to an earlier save.
    pub fn restore_items(&mut self, items: &ItemsApp) {
        let hidden = &mut self.world.visibility.hidden;
        if hidden.is_empty() && items.hidden_visuals().is_empty() {
            return;
        }
        let mut replacement = vec![false; self.world.draw_by_visual.len()];
        for &id in items.hidden_visuals() {
            if let Some(slot) = replacement.get_mut(id as usize) {
                *slot = true;
            }
        }
        if replacement != *hidden {
            *hidden = replacement;
            self.items_changed();
        }
    }

    fn items_changed(&mut self) {
        let snapshot = &mut self.world.visibility;
        snapshot.revision = snapshot.revision.wrapping_add(1);
        self.world.refresh_visibility();
    }

    /// Apply both local and authoritative pickup deltas before view planning.
    pub fn picked(cull: Option<&mut Self>, ids: &[u32]) {
        if let Some(ctx) = cull.filter(|_| !ids.is_empty()) {
            let count = ctx.hide_visuals(ids.iter().copied());
            log::info!("pickup: {count} visual(s) hidden ({} total)", ctx.hidden_visuals());
        }
    }

    /// Sets explicit forbidden index intervals of the merged world index
    /// buffer (plan 92 R1: alternative LOD variants, unloaded pages, replaced
    /// HLOD children). A budget merge gap overlapping any of them — or any
    /// hidden visual range — is never bridged, so neither view nor shadow draw
    /// lists can draw the forbidden geometry. Cached lists are invalidated so
    /// the next update re-culls.
    #[allow(dead_code)]
    pub fn set_forbidden_ranges(&mut self, ranges: &[(u32, u32)]) {
        let mut normalized: Vec<(u32, u32)> = ranges
            .iter()
            .copied()
            .filter(|&(start, end)| end > start)
            .collect();
        normalized.sort_unstable();
        if normalized != self.world.forbidden {
            self.world.forbidden = normalized;
            self.world.refresh_visibility();
            self.world.forbidden_revision = self.world.forbidden_revision.wrapping_add(1);
            for cache in self.views.iter_mut() {
                cache.valid = false;
                cache.shadow_key = None;
            }
        }
    }

    /// Number of explicit forbidden index intervals (see
    /// [`CullContext::set_forbidden_ranges`]).
    #[allow(dead_code)]
    pub fn forbidden_range_count(&self) -> usize {
        self.world.forbidden.len()
    }

    /// Shadow install degradations / recoveries over all views: a rejected
    /// atomic cascade install falls back to the renderer's conservative caster
    /// set (degradation), a later successful install restores the culled lists
    /// (recovery); plan 92 R3.
    #[allow(dead_code)]
    pub fn shadow_degradation(&self) -> (u64, u64) {
        self.acc
            .iter()
            .fold((0, 0), |(d, r), a| (d + a.shadow_degraded, r + a.shadow_recoveries))
    }

    /// Number of currently hidden visuals.
    pub fn hidden_visuals(&self) -> usize {
        self.world.visibility.hidden.iter().filter(|h| **h).count()
    }

    /// Whether a level visual id is currently hidden.
    #[allow(dead_code)]
    pub fn is_visual_hidden(&self, visual: u32) -> bool {
        self.world
            .visibility
            .hidden
            .get(visual as usize)
            .copied()
            .unwrap_or(false)
    }

    /// Builds (or rebuilds after a graph change) the cached portal culler.
    ///
    /// The culler borrows the `SectorGraph` owned by `self.world.graph`
    /// through an `Arc`: the graph lives at a stable heap address for the
    /// whole lifetime of this context and is never replaced underneath the
    /// culler (a new level builds a new `CullContext`). The culler field is
    /// declared before `world` so it is dropped first; it never dereferences
    /// the graph from `Drop`. Classic self-referential cache pattern.
    fn ensure_portal_culler(&mut self) {
        let Some(graph) = self.world.graph.as_ref() else {
            self.portal_culler = None;
            self.portal_graph_key = None;
            return;
        };
        let key = (
            Arc::as_ptr(graph) as usize,
            graph.sectors.len(),
            graph.portals.len(),
        );
        if self.portal_graph_key == Some(key) && self.portal_culler.is_some() {
            return;
        }
        // SAFETY: the pointee is kept alive by `self.world.graph` (an `Arc`
        // at a stable heap address) for the whole lifetime of `self`, the
        // reference never escapes this context, the field order drops the
        // culler before the `Arc`, and the key check above rebuilds the
        // culler whenever the graph differs.
        let graph_static: &'static SectorGraph = unsafe { &*Arc::as_ptr(graph) };
        self.portal_culler = Some(PortalCuller::new(graph_static));
        self.portal_graph_key = Some(key);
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
        // One portal traversal scratch shared by the views: the passes run
        // sequentially (0.34 us per query on labx8 — one shared culler is
        // cheaper than per-view copies). The culler is cached in this context
        // and its scratch buffers are rebuilt only when the sector graph
        // changes, so a cull pass allocates nothing for it.
        let portal_on = self.portal_culling();
        if portal_on {
            self.ensure_portal_culler();
        }
        // Shadow settings + sun direction for the per-cascade caster culling
        // (`compute_shadow_cascades` uses the exact inputs of the renderer's
        // own cascade matrices).
        let shadow_cfg = renderer.shadows();
        let sun_dir = renderer.environment().sun_dir;
        let shadow_on = shadow_cfg.enabled && shadow_cfg.cascades > 0;
        let hidden_revision = self.world.visibility.revision;
        let forbidden_revision = self.world.forbidden_revision;
        // Cached frames (no view re-culled) keep the last counted values: the
        // statistics overlay reads them every frame.
        let mut frame_visible = 0u32;
        let mut frame_batches = 0u32;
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
            // A skipped inset normally reuses its last image. On an item
            // change refresh it this frame too, including its caster maps.
            if !due && self.views[vi].view_hidden_revision == hidden_revision
                && self.views[vi].view_forbidden_revision == forbidden_revision
            {
                acc.skipped += 1;
                continue;
            }
            let name = self.names.get(vi).map(String::as_str).unwrap_or("?");
            let vp = camera.view_proj(aspect);
            let key = vp.to_cols_array();
            // Real light matrices of the cascades: the key of the shadow
            // caster lists (not the camera `view_proj`), so a camera motion
            // that leaves the snapped light boxes unchanged reuses them
            // (plan 92 R3).
            let cascades = if shadow_on {
                Some(compute_shadow_cascades(
                    &camera,
                    aspect,
                    glam::Vec3::from_array(sun_dir),
                    shadow_cfg,
                ))
            } else {
                None
            };
            let shadow_key = cascades
                .as_ref()
                .map(|c| ShadowKey::new(c, hidden_revision, forbidden_revision));
            let cache = &mut self.views[vi];
            let view_same = cache.valid
                && cache.key == key
                && cache.view_hidden_revision == hidden_revision
                && cache.view_forbidden_revision == forbidden_revision;
            let shadow_same = cache.shadow_key == shadow_key;
            if view_same && shadow_same {
                acc.cache_hits += 1;
                acc.last_cached = true;
                if !cache.applied {
                    cache.applied = install_view(renderer, vi, cache, &self.world.visibility);
                    cache.valid = cache.applied;
                }
                if cache.applied && shadow_on && !cache.shadow_applied && cache.shadow_cascades > 0 {
                    // Retry the atomic install (e.g. after a degraded frame);
                    // the first success restores the normal shadow mode.
                    install_shadow_lists(renderer, vi, cache, acc, name, &self.world.visibility);
                }
                continue;
            }
            // Camera unchanged (`view_same`) but the shadow decision key moved
            // (real light matrices / hidden mask / forbidden intervals): keep
            // the visible draw list and rebuild only the cascade caster lists.
            // Otherwise the camera changed: full cull of the view.
            let (outcome, cull_ms) = if view_same {
                (None, 0.0)
            } else {
                let t0 = Instant::now();
                let portal = if portal_on {
                    self.portal_culler.as_mut()
                } else {
                    None
                };
                let outcome = if self.spatial {
                    cull_view(&self.world, &camera, aspect, self.detailed, portal, cache)
                } else {
                    full_view(&self.world.visibility, cache)
                };
                (Some(outcome), t0.elapsed().as_secs_f64() * 1000.0)
            };
            if outcome.is_some() {
                cache.key = key;
                cache.view_hidden_revision = hidden_revision;
                cache.view_forbidden_revision = forbidden_revision;
                cache.applied = install_view(renderer, vi, cache, &self.world.visibility);
                cache.valid = cache.applied;
            }
            if shadow_on {
                if !shadow_same {
                    if let Some(cascades) = cascades.as_ref() {
                        let count = if self.spatial {
                            shadow_cascade_ranges(&self.world, cascades, cache)
                        } else {
                            full_cascades(&self.world.visibility, cascades.count, cache)
                        };
                        cache.shadow_cascades = count;
                        cache.shadow_key = shadow_key.clone();
                        cache.shadow_applied = false;
                        cache.shadow_failed = false;
                        if count > 0 {
                            let q = cache.shadow_query;
                            acc.shadow_nodes_sum += q.nodes_visited as u64;
                            acc.shadow_tested_sum += q.visuals_tested as u64;
                        }
                    }
                }
                if cache.shadow_cascades > 0 && (!cache.shadow_applied || cache.shadow_failed) {
                    install_shadow_lists(renderer, vi, cache, acc, name, &self.world.visibility);
                }
            } else {
                cache.shadow_key = None;
                cache.shadow_cascades = 0;
                cache.shadow_applied = false;
                cache.shadow_failed = false;
            }
            match outcome {
                Some(outcome) => {
                    acc.passes += 1;
                    acc.cull_ms_sum += cull_ms;
                    acc.sectors_visible_sum += outcome.sectors_visible as u64;
                    acc.sector_culled_sum += outcome.sector_culled as u64;
                    acc.after_sector_visuals_sum += outcome.after_sector_visuals as u64;
                    acc.after_sector_triangles_sum += outcome.after_sector_triangles;
                    acc.visible_visuals_sum += outcome.visible_visuals as u64;
                    acc.culled_frustum_sum += outcome.culled_frustum as u64;
                    acc.culled_far_sum += outcome.culled_far as u64;
                    acc.visible_triangles_sum += outcome.visible_triangles;
                    acc.drawn_triangles_sum += outcome.drawn_triangles;
                    acc.visible_batches_sum += outcome.visible_batches as u64;
                    acc.ranges_sum += outcome.ranges as u64;
                    acc.exact_ranges_sum += outcome.exact_ranges as u64;
                    acc.gap_candidates_sum += outcome.gap_candidates as u64;
                    acc.merges_sum += outcome.merges as u64;
                    acc.forbidden_skips_sum += outcome.forbidden_skips as u64;
                    acc.added_indices_sum += outcome.added_indices;
                    acc.material_switches_sum += outcome.material_switches as u64;
                    acc.last_cached = false;
                    frame_visible = frame_visible.max(outcome.visible_visuals);
                    frame_batches = frame_batches.max(outcome.visible_batches);
                }
                None => {
                    // Static camera, shadow cascade lists rebuilt only.
                    acc.shadow_rebuilds += 1;
                    acc.last_cached = false;
                }
            }
        }
        if frame_visible > 0 {
            self.last_visible_visuals = frame_visible;
            self.last_visible_batches = frame_batches;
        }
    }

    /// Human readable per-view reporting lines (`--cull-stats` and the final
    /// summary). Empty before the first cull pass.
    pub fn report_lines(&self) -> Vec<String> {
        let mut out = Vec::with_capacity(self.views.len());
        let portal_on = self.portal_culling();
        let total_s = self.sector_count().max(1) as f64;
        for (vi, acc) in self.acc.iter().enumerate() {
            if acc.passes == 0 && acc.cache_hits == 0 {
                continue;
            }
            let name = self.names.get(vi).map(String::as_str).unwrap_or("?");
            let total_v = self.world.bounds.len().max(1) as f64;
            let total_b = self.world.batch_count().max(1) as f64;
            let avg_sectors = acc.avg(acc.sectors_visible_sum);
            let avg_sector_culled = acc.avg(acc.sector_culled_sum);
            let avg_after_v = acc.avg(acc.after_sector_visuals_sum);
            let avg_after_tri = acc.avg(acc.after_sector_triangles_sum);
            let avg_vis = acc.avg(acc.visible_visuals_sum);
            let avg_culled = acc.avg(acc.culled_frustum_sum);
            let avg_far = acc.avg(acc.culled_far_sum);
            let avg_batches = acc.avg(acc.visible_batches_sum);
            let avg_ranges = acc.avg(acc.ranges_sum);
            let avg_tri = acc.avg(acc.visible_triangles_sum);
            let avg_drawn = acc.avg(acc.drawn_triangles_sum);
            let total_tri = self.world.total_triangles.max(1) as f64;
            let total_after = self.world.bounds_triangles.max(1) as f64;
            let cached = if acc.passes + acc.cache_hits > 0 {
                acc.cache_hits as f64 / (acc.passes + acc.cache_hits) as f64
            } else {
                0.0
            };
            let portal_part = if portal_on {
                format!(
                    "portal on | sectors {:.1}/{:.0} visible | after portals {:.0} visuals {:.1}% tris | sector-culled {:.0} visuals",
                    avg_sectors,
                    total_s,
                    avg_after_v,
                    100.0 * avg_after_tri / total_after,
                    avg_sector_culled
                )
            } else {
                "portal off".to_string()
            };
            out.push(format!(
                "cull {name:<9} {portal_part} | visible {:.0}/{total_v} visuals ({:.1}%) | {:.0}/{total_b} batches ({:.1}%) | {:.0} ranges | tris visible {:.1}% drawn {:.1}% | culled frustum {:.0} + far {:.0} | cull {:.4} ms/pass | passes {} cache hits {} skipped {} ({:.0}% cached, last cached {})",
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
            out.push(format!(
                "  budget {name:<9} exact {:.0} candidates {:.0} merges {:.0} forbidden {:.0} added indices {:.0} switches {:.0} | shadow degraded {} recovered {} bvh nodes {:.0} tested {:.0}",
                acc.avg(acc.exact_ranges_sum),
                acc.avg(acc.gap_candidates_sum),
                acc.avg(acc.merges_sum),
                acc.avg(acc.forbidden_skips_sum),
                acc.avg(acc.added_indices_sum),
                acc.avg(acc.material_switches_sum),
                acc.shadow_degraded,
                acc.shadow_recoveries,
                acc.avg(acc.shadow_nodes_sum),
                acc.avg(acc.shadow_tested_sum),
            ));
        }
        out
    }
}

/// Outcome of one cull pass (`cull_view`).
#[derive(Default)]
#[allow(dead_code)] // `empty_visuals`/`unbounded_visuals` are asserted by tests
struct CullOutcome {
    /// Sectors visible in the portal pass (`0` when portal culling is off).
    sectors_visible: u32,
    /// Visuals dropped by the sector test (portal pass).
    sector_culled: u32,
    /// Visuals / triangles left after the sector test, before the frustum.
    after_sector_visuals: u32,
    after_sector_triangles: u64,
    visible_visuals: u32,
    culled_frustum: u32,
    culled_far: u32,
    empty_visuals: u32,
    unbounded_visuals: u32,
    visible_triangles: u64,
    drawn_triangles: u64,
    visible_batches: u32,
    ranges: u32,
    /// Exact visible runs per batch before the draw-call budget merge.
    exact_ranges: u32,
    /// Merge candidate gaps considered by the budget pass (plan 92 R1).
    gap_candidates: u32,
    /// Gaps actually merged through by the budget pass.
    merges: u32,
    /// Gaps refused because a hidden visual range or an explicit forbidden
    /// interval lies inside them.
    forbidden_skips: u32,
    /// Extra indices drawn by the merged gaps (`drawn - visible`).
    added_indices: u64,
    /// Material (batch) switches between consecutive emitted ranges.
    material_switches: u32,
}

/// Sorts `ranges` by start and merges ranges whose gap is at most `max_gap`
/// indices (`0` = merge touching/overlapping ranges only). Merged gaps are
/// drawn as well (harmless visually: the gap geometry was culled by the
/// frustum and is clipped, it just costs GPU time), which bounds the number
/// of draw calls per batch.
///
/// A gap overlapping a forbidden index range (`forbidden`, sorted `(start, end)`
/// ranges: hidden visuals plus explicit forbidden intervals such as alternative
/// LOD variants / unloaded pages / replaced HLOD children) is **never**
/// bridged, even on a tight budget: the forbidden geometry is inside the view
/// and would be drawn (plan 52 §4.5, plan 92 R1). Blocks are merged only across
/// allowed frustum-culled gaps.
fn merge_ranges(ranges: &mut Vec<(u32, u32)>, max_gap: u32, forbidden: &[(u32, u32)]) {
    ranges.sort_unstable();
    if ranges.len() < 2 {
        return;
    }
    let mut write = 0usize;
    for read in 1..ranges.len() {
        let (s, e) = ranges[read];
        let cur_end = ranges[write].1;
        // Touching / overlapping runs always merge; a positive gap merges
        // within the budget unless a forbidden range lies inside it.
        let bridge = s <= cur_end
            || (max_gap > 0
                && s - cur_end <= max_gap
                && !gap_has_forbidden(cur_end, s, forbidden));
        if bridge {
            if e > cur_end {
                ranges[write].1 = e;
            }
        } else {
            write += 1;
            ranges[write] = (s, e);
        }
    }
    ranges.truncate(write + 1);
}

/// Whether any forbidden index range overlaps the open gap `(start, end)`.
/// The snapshot stores sorted disjoint intervals. Only the first interval
/// ending past the gap start can determine the answer.
fn gap_has_forbidden(start: u32, end: u32, forbidden: &[(u32, u32)]) -> bool {
    let i = forbidden.partition_point(|&(_, e)| e <= start);
    forbidden.get(i).is_some_and(|&(s, _)| s < end)
}

fn full_view(snapshot: &VisibilitySnapshot, cache: &mut ViewCache) -> CullOutcome {
    cache.visible.clone_from(&snapshot.allowed);
    cache.ranges.clone_from(&snapshot.ranges);
    let triangles = cache.ranges.iter().map(|r| u64::from(r.index_count / 3)).sum();
    let batches = cache.ranges.chunk_by(|a, b| a.batch == b.batch).count() as u32;
    CullOutcome {
        visible_visuals: cache.visible.len() as u32,
        after_sector_visuals: cache.visible.len() as u32,
        visible_batches: batches,
        material_switches: batches.saturating_sub(1),
        after_sector_triangles: triangles,
        visible_triangles: triangles,
        drawn_triangles: triangles,
        ranges: cache.ranges.len() as u32,
        exact_ranges: cache.ranges.len() as u32,
        ..Default::default()
    }
}

fn full_cascades(snapshot: &VisibilitySnapshot, count: u32, cache: &mut ViewCache) -> u32 {
    let count = count.min(MAX_SHADOW_CASCADES);
    for ranges in &mut cache.shadow_ranges[..count as usize] {
        ranges.clone_from(&snapshot.ranges);
    }
    count
}

/// Portal + frustum-culls the world for one camera and fills `cache.ranges`
/// with the visible draw ranges grouped by texture (reusing all scratch
/// buffers).
///
/// `portal` is the shared portal culler (`None` = portal culling off or no
/// sector graph in the level): its visible sectors are copied into the
/// per-view generation marks ([`ViewCache::sector_visible`]) and every visual
/// of a sector outside the set is skipped before the AABB frustum test
/// (sectorless visuals and invalid bounds are kept conservatively, as the
/// sector graph traversal does).
fn cull_view(
    world: &CullWorld,
    camera: &Camera,
    aspect: f32,
    detailed: bool,
    portal: Option<&mut PortalCuller>,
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

    // --- portal pass: visible sectors of the camera -> generation marks ----
    let mut sectors_visible = 0u32;
    let mut sector_filter: Option<(usize, u32)> = None;
    if let Some(culler) = portal {
        let dir = camera.target - camera.position;
        let pcam = PortalCamera {
            position: camera.position.to_array(),
            forward: dir.to_array(),
            up: camera.up.to_array(),
            fov_y_deg: camera.fov_y_deg,
            aspect,
            near: camera.near,
            far: camera.far,
        };
        let visible = culler.visible_sectors(&pcam);
        let n = world.graph.as_ref().map_or(0, |g| g.sectors.len());
        sectors_visible = visible.len() as u32;
        if n > 0 {
            if cache.sector_visible.len() < n {
                cache.sector_visible.resize(n, 0);
            }
            cache.sector_gen = cache.sector_gen.wrapping_add(1);
            if cache.sector_gen == 0 {
                cache.sector_visible.fill(0);
                cache.sector_gen = 1;
            }
            let gen = cache.sector_gen;
            for &s in visible {
                if let Some(slot) = cache.sector_visible.get_mut(s as usize) {
                    *slot = gen;
                }
            }
            sector_filter = Some((n, gen));
        }
    }

    // --- visual filter: sector marks + frustum AABB (one pass over bounds) -
    cache.visible.clear();
    let mut empty = 0u32;
    let mut unbounded = 0u32;
    let mut sector_culled = 0u32;
    let mut frustum_culled = 0u32;
    let mut far_culled = 0u32;
    let mut after_sector_visuals = 0u32;
    let mut after_sector_triangles = 0u64;
    // Built lazily on the first frustum rejection of the detailed split: the
    // same camera with an effectively infinite far plane; a visual the real
    // frustum drops but this one keeps lies beyond `camera.far`.
    let mut inf_frustum: Option<Frustum> = None;
    for b in &world.bounds {
        if b.index_count < 3 {
            empty += 1;
            continue;
        }
        if world.visibility.hidden.get(b.visual as usize).copied().unwrap_or(false) {
            continue;
        }
        if let Some((n, gen)) = sector_filter {
            if let Some(s) = b.sector {
                if (s as usize) < n && cache.sector_visible[s as usize] != gen {
                    sector_culled += 1;
                    continue;
                }
            }
        }
        after_sector_visuals += 1;
        after_sector_triangles += b.triangles() as u64;
        let in_frustum = if b.is_valid() {
            frustum.intersects_aabb(b.min, b.max)
        } else {
            unbounded += 1;
            true
        };
        if !in_frustum {
            if detailed {
                let inf = inf_frustum.get_or_insert_with(|| {
                    let dir = camera.target - camera.position;
                    Frustum::from_camera(
                        camera.position.to_array(),
                        dir.to_array(),
                        camera.up.to_array(),
                        camera.fov_y_deg,
                        aspect,
                        camera.near,
                        INFINITE_FAR,
                    )
                });
                if inf.intersects_aabb(b.min, b.max) {
                    far_culled += 1;
                } else {
                    frustum_culled += 1;
                }
            } else {
                frustum_culled += 1;
            }
            continue;
        }
        cache.visible.push(b.visual);
    }
    let visible_visuals = cache.visible.len() as u32;

    // Group the visible visuals' index ranges per material batch, merge and
    // emit the draw list in texture order.
    let stats = build_draw_list(
        world,
        &cache.visible,
        cache.range_budget,
        &mut cache.batch_ranges,
        &mut cache.gap_candidates,
        &mut cache.chosen_gaps,
        &mut cache.ranges,
    );
    CullOutcome {
        sectors_visible,
        sector_culled,
        after_sector_visuals,
        after_sector_triangles,
        visible_visuals,
        culled_frustum: frustum_culled,
        culled_far: far_culled,
        empty_visuals: empty,
        unbounded_visuals: unbounded,
        visible_triangles: stats.visible_triangles,
        drawn_triangles: stats.drawn_indices / 3,
        visible_batches: stats.visible_batches,
        ranges: cache.ranges.len() as u32,
        exact_ranges: stats.exact_ranges,
        gap_candidates: stats.gap_candidates,
        merges: stats.merges,
        forbidden_skips: stats.forbidden_skips,
        added_indices: stats.added_indices,
        material_switches: stats.material_switches,
    }
}

/// Outcome statistics of one [`build_draw_list`] call (also stored in
/// [`CullOutcome`] for the view statistics; the shadow pass only needs the
/// per-cascade ranges).
#[derive(Default)]
struct DrawListStats {
    visible_triangles: u64,
    visible_batches: u32,
    drawn_indices: u64,
    exact_ranges: u32,
    gap_candidates: u32,
    merges: u32,
    forbidden_skips: u32,
    added_indices: u64,
    material_switches: u32,
}

/// Builds the draw list of `visuals` into `out` (cleared first):
///
/// 1. groups the visuals' index ranges per material batch (only mapped
///    visuals with emitted indices count towards `visible_triangles`),
/// 2. sorts and merges touching/overlapping runs per batch,
/// 3. applies the draw-call budget (`range_budget * visible_batches` ranges,
///    never more than the unculled batch count): over budget the **needed
///    number** of cheapest allowed gaps is merged (stable order by
///    `(gap, batch, position)` — equal prices never overshoot), and the merge
///    stops as soon as the extra drawn indices would exceed
///    [`merge_extra_index_cap`] even if the draw-call target is not reached
///    (plan 92 R1). Gaps covering a hidden visual or an explicit forbidden
///    interval are never candidates (`merge_ranges`, `gap_has_forbidden`),
/// 4. emits the ranges in texture order (`world.batch_order`) as
///    [`WorldBatchRange`] values addressed by batch number (plan 92 R2).
///
/// All scratch buffers are reused (`zero-alloc`).
#[allow(clippy::too_many_arguments)]
fn build_draw_list(
    world: &CullWorld,
    visuals: &[u32],
    range_budget: u32,
    batch_ranges: &mut Vec<Vec<(u32, u32)>>,
    gap_candidates: &mut Vec<GapCandidate>,
    chosen_gaps: &mut Vec<(u32, u32)>,
    out: &mut Vec<WorldBatchRange>,
) -> DrawListStats {
    let forbidden_ranges = &world.visibility.excluded;
    for br in batch_ranges.iter_mut() {
        br.clear();
    }
    let mut visible_triangles: u64 = 0;
    for &vid in visuals {
        let Some(Some(d)) = world.draw_by_visual.get(vid as usize) else {
            continue;
        };
        if !forbidden_ranges.is_empty()
            && gap_has_forbidden(d.index_start, d.index_end(), forbidden_ranges)
        {
            continue;
        }
        visible_triangles += d.index_count as u64 / 3;
        if let Some(br) = batch_ranges.get_mut(d.batch as usize) {
            br.push((d.index_start, d.index_end()));
        }
    }
    // Exact visible runs per batch: sort, merge touching/overlapping runs.
    let mut exact_ranges = 0u32;
    let mut visible_batches = 0u32;
    for br in batch_ranges.iter_mut() {
        if br.is_empty() {
            continue;
        }
        visible_batches += 1;
        merge_ranges(br, 0, forbidden_ranges);
        exact_ranges += br.len() as u32;
    }
    let target = if range_budget == 0 {
        u32::MAX
    } else {
        visible_batches
            .saturating_mul(range_budget)
            .min(world.batch_count() as u32)
    };
    gap_candidates.clear();
    chosen_gaps.clear();
    let mut merges = 0u32;
    let mut forbidden_skips = 0u32;
    let mut added_indices = 0u64;
    if exact_ranges > target {
        let need = (exact_ranges - target) as usize;
        let mut visible_indices = 0u64;
        for br in batch_ranges.iter() {
            for &(s, e) in br.iter() {
                visible_indices += (e - s) as u64;
            }
        }
        let extra_cap = merge_extra_index_cap(visible_indices);
        for (bi, br) in batch_ranges.iter().enumerate() {
            for w in br.windows(2) {
                let (gap_start, gap_end) = (w[0].1, w[1].0);
                if gap_end <= gap_start {
                    continue; // touching runs already merged in the exact pass
                }
                // Gaps covering a hidden visual or a forbidden interval are
                // never candidate merges.
                if gap_has_forbidden(gap_start, gap_end, forbidden_ranges) {
                    forbidden_skips += 1;
                    continue;
                }
                gap_candidates.push(GapCandidate {
                    gap: gap_end - gap_start,
                    batch: bi as u32,
                    left_end: gap_start,
                    right_start: gap_end,
                });
            }
        }
        // Stable selection of exactly `need` cheapest gaps: equal prices are
        // resolved by batch number and position so the target is met without
        // overshooting. The extra-indices cap stops the merge even when the
        // draw-call target is not reached.
        gap_candidates.sort_unstable_by_key(|c| (c.gap, c.batch, c.left_end));
        for c in gap_candidates.iter() {
            if chosen_gaps.len() >= need {
                break;
            }
            if added_indices + c.gap as u64 > extra_cap {
                break;
            }
            added_indices += c.gap as u64;
            chosen_gaps.push((c.batch, c.right_start));
        }
        merges = chosen_gaps.len() as u32;
        if !chosen_gaps.is_empty() {
            chosen_gaps.sort_unstable();
            for (bi, br) in batch_ranges.iter_mut().enumerate() {
                if br.len() < 2 {
                    continue;
                }
                let mut ci = chosen_gaps.partition_point(|&(b, _)| b < bi as u32);
                let mut write = 0usize;
                for read in 1..br.len() {
                    let (s, e) = br[read];
                    let cur_end = br[write].1;
                    let touches = s <= cur_end;
                    let chosen = chosen_gaps
                        .get(ci)
                        .is_some_and(|&(b, start)| b == bi as u32 && start == s);
                    if touches || chosen {
                        if chosen {
                            ci += 1;
                        }
                        if e > cur_end {
                            br[write].1 = e;
                        }
                    } else {
                        write += 1;
                        br[write] = (s, e);
                    }
                }
                br.truncate(write + 1);
            }
        }
    }
    // Emit the draw list in texture order, addressed by batch number.
    out.clear();
    let mut drawn_indices: u64 = 0;
    let mut material_switches = 0u32;
    let mut last_batch: Option<u32> = None;
    for &bi in &world.batch_order {
        let Some(br) = batch_ranges.get(bi) else {
            continue;
        };
        for &(s, e) in br.iter() {
            drawn_indices += (e - s) as u64;
            if last_batch.is_some_and(|prev| prev != bi as u32) {
                material_switches += 1;
            }
            last_batch = Some(bi as u32);
            out.push(WorldBatchRange {
                index_start: s,
                index_count: e - s,
                batch: bi as u32,
            });
        }
    }
    DrawListStats {
        visible_triangles,
        visible_batches,
        drawn_indices,
        exact_ranges,
        gap_candidates: gap_candidates.len() as u32,
        merges,
        forbidden_skips,
        added_indices,
        material_switches,
    }
}

/// Per-cascade shadow caster culling (plan 92 R3): all cascades of the view
/// are queried from the static BVH in one traversal with a cascade
/// intersection mask (`ShadowBvh::casters`), then each cascade's caster draw
/// list is built into `cache.shadow_ranges[c]` (reusing the batch-range / gap
/// scratch of the view). Returns the number of cascades filled.
///
/// The light frustum is built from the exact `cascade.view_proj` the renderer
/// uploads into that cascade's depth pass: everything outside it is clipped
/// by the GPU anyway, so dropping it on the CPU leaves the shadow map
/// unchanged. Casters come from the whole world, not only the camera's
/// visible visuals: geometry outside the camera frustum (or behind a portal)
/// still casts its shadow into the view as long as it is inside the cascade's
/// light box. Hidden visuals and forbidden intervals are excluded exactly as
/// in the view list (`build_draw_list`).
fn shadow_cascade_ranges(
    world: &CullWorld,
    cascades: &ShadowCascades,
    cache: &mut ViewCache,
) -> u32 {
    let _z = gwe_profiler::zone!("render/world_cull_shadow");
    let count = cascades.count.min(MAX_SHADOW_CASCADES);
    if count == 0 {
        cache.shadow_query = ShadowQueryStats::default();
        return 0;
    }
    let mut frustums: Vec<Frustum> = Vec::with_capacity(count as usize);
    for c in 0..count as usize {
        let Some(cascade) = cascades.cascades.get(c) else {
            break;
        };
        let cols = cascade.view_proj.to_cols_array();
        let rows = [
            [cols[0], cols[4], cols[8], cols[12]],
            [cols[1], cols[5], cols[9], cols[13]],
            [cols[2], cols[6], cols[10], cols[14]],
            [cols[3], cols[7], cols[11], cols[15]],
        ];
        frustums.push(Frustum::from_view_proj(rows));
    }
    let count = frustums.len();
    if count == 0 {
        cache.shadow_query = ShadowQueryStats::default();
        return 0;
    }
    let mut query = ShadowQueryStats::default();
    world.bvh.casters(
        &world.bounds,
        &frustums,
        &world.visibility.hidden,
        &mut cache.shadow_caster_lists[..count],
        &mut query,
    );
    cache.shadow_query = query;
    let ViewCache {
        shadow_caster_lists,
        shadow_ranges,
        batch_ranges,
        gap_candidates,
        chosen_gaps,
        range_budget,
        ..
    } = cache;
    for c in 0..count {
        let Some(out) = shadow_ranges.get_mut(c) else {
            break;
        };
        build_draw_list(
            world,
            &shadow_caster_lists[c],
            *range_budget,
            batch_ranges,
            gap_candidates,
            chosen_gaps,
            out,
        );
    }
    count as u32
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
        visual_bounds_in(visual, min, max, index_count, Some(0))
    }

    fn visual_bounds_in(
        visual: u32,
        min: [f32; 3],
        max: [f32; 3],
        index_count: u32,
        sector: Option<u32>,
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
            sector,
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
        let bvh = ShadowBvh::build(&bounds);
        let visibility = VisibilitySnapshot::new(&draw_by_visual, &batch_texture);
        CullWorld {
            bounds,
            draw_by_visual,
            batch_texture,
            batch_order,
            total_triangles,
            bounds_triangles: total_triangles,
            local_space_visuals: 0,
            visibility,
            forbidden: Vec::new(),
            forbidden_revision: 0,
            graph: None,
            bvh,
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
        merge_ranges(&mut r, 0, &[]);
        assert_eq!(r, vec![(0, 18), (24, 30), (40, 50)]);
        // Gaps up to `max_gap` are drawn through as well.
        let mut gap = vec![(0, 6), (12, 18), (30, 36)];
        merge_ranges(&mut gap, 6, &[]);
        assert_eq!(gap, vec![(0, 18), (30, 36)]);
        let mut one = vec![(3, 9)];
        merge_ranges(&mut one, 0, &[]);
        assert_eq!(one, vec![(3, 9)]);
        let mut empty: Vec<(u32, u32)> = Vec::new();
        merge_ranges(&mut empty, 0, &[]);
        assert!(empty.is_empty());
        // A gap covering a hidden visual range is never bridged, even when
        // the budget allows it (plan 52 §4.5): [0,6) and [12,18) stay apart
        // while the hidden [6,12) sits between them.
        let mut hidden_mid = vec![(0, 6), (12, 18)];
        merge_ranges(&mut hidden_mid, 6, &[(6, 12)]);
        assert_eq!(hidden_mid, vec![(0, 6), (12, 18)]);
        // A hidden range outside the gap does not block an ordinary merge.
        let mut hidden_outside = vec![(0, 6), (12, 18), (30, 36)];
        merge_ranges(&mut hidden_outside, 6, &[(20, 30)]);
        assert_eq!(hidden_outside, vec![(0, 18), (30, 36)]);
        // A hidden range shared with a visible range does not block the
        // following gap either (adjacent, not inside).
        let mut shared = vec![(0, 6), (12, 18)];
        merge_ranges(&mut shared, 6, &[(0, 6)]);
        assert_eq!(shared, vec![(0, 18)]);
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
        let out = cull_view(&world, &cam, 16.0 / 9.0, true, None, &mut cache);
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
                WorldBatchRange {
                    index_start: 24,
                    index_count: 6,
                    batch: 1,
                },
                WorldBatchRange {
                    index_start: 0,
                    index_count: 12,
                    batch: 0,
                },
            ]
        );
        // Without the detailed split the far-culled visual counts as frustum.
        let mut cache2 = ViewCache::new(world.batch_count());
        let out2 = cull_view(&world, &cam, 16.0 / 9.0, false, None, &mut cache2);
        assert_eq!(out2.culled_far, 0);
        assert_eq!(out2.culled_frustum, 2);
        assert_eq!(cache2.ranges, cache.ranges);

        // Turn around: only the visual behind (2) is in front of the camera.
        let cam_back = camera([0.0, 0.0, 5.0], [0.0, 0.0, 10.0], 0.1, 100.0);
        let out3 = cull_view(&world, &cam_back, 16.0 / 9.0, false, None, &mut cache);
        assert_eq!(out3.visible_visuals, 1);
        assert_eq!(cache.ranges.len(), 1);
        assert_eq!(cache.ranges[0].index_start, 12);
        assert_eq!(cache.ranges[0].batch, 1);
    }

    #[test]
    fn hidden_visuals_are_excluded_from_the_draw_list() {
        let bounds = vec![
            visual_bounds(0, [-1.0, -1.0, -1.0], [1.0, 1.0, 1.0], 6),
            visual_bounds(1, [-1.0, -1.0, -1.0], [1.0, 1.0, 1.0], 6),
        ];
        let draws = [draw(0, 0, 0, 6), draw(1, 0, 6, 6)];
        let mut world = test_world(bounds, &draws);
        let cam = camera([0.0, 0.0, 5.0], [0.0, 0.0, 0.0], 0.1, 100.0);
        let mut cache = ViewCache::new(world.batch_count());
        let out = cull_view(&world, &cam, 16.0 / 9.0, false, None, &mut cache);
        assert_eq!(out.visible_visuals, 2);
        world.visibility.hidden = vec![false, true];
        world.refresh_visibility();
        let out = cull_view(&world, &cam, 16.0 / 9.0, false, None, &mut cache);
        assert_eq!(out.visible_visuals, 1, "hidden visual 1 skipped");
        assert_eq!(out.visible_triangles, 2);
        assert_eq!(cache.ranges.len(), 1);
        assert_eq!(cache.ranges[0].index_count, 6);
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
        let out = cull_view(&world, &cam, 16.0 / 9.0, true, None, &mut cache);
        assert_eq!(out.visible_visuals, 1);
        assert_eq!(cache.ranges.len(), 1);
        // far = 5 m: the near face at z = -10 is beyond the far plane.
        let cam_near = camera([0.0, 0.0, 0.0], [0.0, 0.0, -1.0], 0.1, 5.0);
        let out = cull_view(&world, &cam_near, 16.0 / 9.0, true, None, &mut cache);
        assert_eq!(out.visible_visuals, 0);
        assert_eq!(out.culled_far, 1);
        assert!(cache.ranges.is_empty());
        // A box straddling the far plane is kept (conservative).
        let cam_mid = camera([0.0, 0.0, 0.0], [0.0, 0.0, -1.0], 0.1, 12.0);
        let out = cull_view(&world, &cam_mid, 16.0 / 9.0, true, None, &mut cache);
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
        let out = cull_view(&world, &cam, 16.0 / 9.0, true, None, &mut cache);
        assert_eq!(out.visible_visuals, 2);
        assert_eq!(out.visible_batches, 1);
        assert_eq!(out.visible_triangles, 4);
        assert_eq!(out.drawn_triangles, 4);
        assert_eq!(out.ranges, 2, "a gap keeps the two ranges separate");
        assert_eq!(
            cache.ranges,
            vec![
                WorldBatchRange {
                    index_start: 0,
                    index_count: 6,
                    batch: 1,
                },
                WorldBatchRange {
                    index_start: 12,
                    index_count: 6,
                    batch: 1,
                },
            ]
        );
        // Budget `1 * visible_batches`: the gap is drawn through as well, one
        // draw call instead of two (the 6 gap indices are clipped by the GPU).
        cache.range_budget = 1;
        let out = cull_view(&world, &cam, 16.0 / 9.0, true, None, &mut cache);
        assert_eq!(out.ranges, 1, "budget merges the gap into one draw");
        assert_eq!(out.visible_triangles, 4);
        assert_eq!(out.drawn_triangles, 6);
        assert_eq!(
            cache.ranges,
            vec![WorldBatchRange {
                index_start: 0,
                index_count: 18,
                batch: 1,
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
        let out = cull_view(&world, &cam, 16.0 / 9.0, true, None, &mut cache);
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
    /// visible range stays inside the world index buffer.
    #[test]
    #[ignore = "requires GWE_TEST_ROOT containing labx8 and factory"]
    fn real_level_cull_reduces_visible_visuals_and_batches() {
        let root = visibility_tests::game_root();
        for name in ["labx8", "factory"] {
            let a = crate::level::load(&root, Some(name))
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
            let near_out = cull_view(&world, &cam, 16.0 / 9.0, true, None, &mut cache);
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
            // Ranges are non-overlapping and ordered by base texture (the
            // batch numbers are emitted in `world.batch_order`).
            let mut sorted = cache.ranges.clone();
            sorted.sort_unstable_by_key(|r| (world.batch_texture[r.batch as usize], r.index_start));
            assert_eq!(sorted, cache.ranges, "{name}: ranges grouped by texture");
            for w in cache.ranges.windows(2) {
                if w[0].batch == w[1].batch {
                    assert!(
                        w[0].index_start + w[0].index_count < w[1].index_start,
                        "{name}: ranges of one texture must not touch or overlap"
                    );
                }
            }
            // A shorter far distance never sees more and cuts something.
            let short_far = if name == "labx8" { 5.0 } else { 120.0 };
            let cam_near = camera(eye, [eye[0] + 100.0, eye[1], eye[2]], 0.1, short_far);
            let mut cache2 = ViewCache::new(world.batch_count());
            let far_near = cull_view(&world, &cam_near, 16.0 / 9.0, true, None, &mut cache2);
            assert!(
                far_near.visible_visuals <= near_out.visible_visuals,
                "{name}: far {short_far} sees {} vs far 600 sees {}",
                far_near.visible_visuals,
                near_out.visible_visuals
            );
            assert!(
                far_near.culled_far > 0,
                "{name}: far {short_far} must cut something (got {})",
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
        use gwe_render::{Renderer, RendererConfig, WorldBatchRange};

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
                hdr: true,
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
        // Every visual as its own draw range, grouped by batch texture.
        let mut ranges: Vec<WorldBatchRange> = a
            .visuals
            .iter()
            .map(|d| WorldBatchRange {
                index_start: d.index_start,
                index_count: d.index_count,
                batch: d.batch as u32,
            })
            .collect();
        ranges.sort_unstable_by_key(|x| (a.batches[x.batch as usize].texture, x.index_start));
        for vi in 0..3 {
            r.set_world_view_batches(vi, &ranges).unwrap();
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

    // --- portal (sector graph) culling ------------------------------------

    /// Sector graph with two disjoint boxes and no portals between them:
    /// only the sector the camera stands in can be visible.
    fn two_sector_graph() -> SectorGraph {
        use gwe_assets_xray::portal::SectorNode;
        let s0 = SectorNode {
            sector: 0,
            min: [-2.5, -5.0, -5.0],
            max: [2.5, 5.0, 5.0],
            center: [0.0, 0.0, 0.0],
            volume: 5.0 * 10.0 * 10.0,
            box_valid: true,
            ..Default::default()
        };
        let s1 = SectorNode {
            sector: 1,
            min: [-40.0, -5.0, -5.0],
            max: [-10.0, 5.0, 5.0],
            center: [-25.0, 0.0, 0.0],
            volume: 30.0 * 10.0 * 10.0,
            box_valid: true,
            ..Default::default()
        };
        SectorGraph {
            sectors: vec![s0, s1],
            portals: Vec::new(),
            visual_sector: vec![Some(1), Some(0), None],
            sectorless: vec![2],
            stats: Default::default(),
        }
    }

    #[test]
    fn portal_filter_drops_other_sector_visuals_and_keeps_sectorless() {
        // visual 0: sector 1 (in front of the camera but not reachable
        // through any portal); visual 1: sector 0 (the camera's sector);
        // visual 2: no sector (kept conservatively).
        let bounds = vec![
            visual_bounds_in(0, [-30.0, -1.0, -1.0], [-28.0, 1.0, 1.0], 6, Some(1)),
            visual_bounds_in(1, [-2.4, -1.0, -1.0], [-1.2, 1.0, 1.0], 6, Some(0)),
            visual_bounds_in(2, [-9.0, -1.0, -1.0], [-8.0, 1.0, 1.0], 6, None),
        ];
        let draws = [draw(0, 0, 0, 6), draw(1, 0, 6, 6), draw(2, 0, 12, 6)];
        let mut world = test_world(bounds, &draws);
        let graph = two_sector_graph();
        world.graph = Some(Arc::new(graph.clone()));
        let cam = camera([0.0, 0.0, 0.0], [-10.0, 0.0, 0.0], 0.1, 100.0);
        // Frustum only: all three visuals are in front of the camera.
        let mut cache = ViewCache::new(world.batch_count());
        let plain = cull_view(&world, &cam, 16.0 / 9.0, true, None, &mut cache);
        assert_eq!(plain.visible_visuals, 3);
        assert_eq!(plain.sectors_visible, 0);
        assert_eq!(
            cache.ranges,
            vec![WorldBatchRange {
                index_start: 0,
                index_count: 18,
                batch: 0,
            }]
        );
        // With the portal pass: only the camera sector + the sectorless one.
        let mut culler = PortalCuller::new(&graph);
        let mut p_cache = ViewCache::new(world.batch_count());
        let out = cull_view(
            &world,
            &cam,
            16.0 / 9.0,
            true,
            Some(&mut culler),
            &mut p_cache,
        );
        assert_eq!(out.sectors_visible, 1, "only the camera sector is visible");
        assert_eq!(out.sector_culled, 1, "visual 0 of sector 1 is sector-culled");
        assert_eq!(out.after_sector_visuals, 2);
        assert_eq!(
            out.visible_visuals, 2,
            "visuals 1 (sector 0) and 2 (sectorless)"
        );
        let expected = vec![WorldBatchRange {
            index_start: 6,
            index_count: 12,
            batch: 0,
        }];
        assert_eq!(p_cache.ranges, expected);
        assert_eq!(p_cache.sector_visible.len(), 2);
        let gen = p_cache.sector_gen;
        assert_eq!(p_cache.sector_visible, vec![gen, 0]);
        // Same camera again: the generation marks are re-stamped, the result
        // is identical (no stale sector visibility leaks between passes).
        let out2 = cull_view(
            &world,
            &cam,
            16.0 / 9.0,
            true,
            Some(&mut culler),
            &mut p_cache,
        );
        assert_eq!(out2.visible_visuals, 2);
        assert_eq!(out2.sector_culled, 1);
        assert_eq!(p_cache.ranges, expected);
        // Camera outside every sector box: conservative fallback (all
        // sectors visible) -> the plain frustum set again.
        let cam_out = camera([0.0, 50.0, 0.0], [-10.0, 50.0, 0.0], 0.1, 100.0);
        let mut fb_cache = ViewCache::new(world.batch_count());
        let fb = cull_view(
            &world,
            &cam_out,
            16.0 / 9.0,
            true,
            Some(&mut culler),
            &mut fb_cache,
        );
        assert_eq!(fb.sectors_visible, 2, "fallback keeps every sector");
        assert_eq!(fb.sector_culled, 0);
        assert_eq!(fb.visible_visuals, 0, "high above the boxes sees nothing");
    }

    #[test]
    #[ignore = "requires GWE_TEST_ROOT containing labx8 and factory"]
    fn portal_cull_is_a_conservative_subset_of_the_frustum_cull_on_real_levels() {
        // Every visual the portal pass keeps must also pass the frustum-only
        // cull (the sector test may only remove visuals), and the triangles
        // can only shrink.
        let root = visibility_tests::game_root();
        for name in ["labx8", "factory"] {
            let a = crate::level::load(&root, Some(name))
                .unwrap_or_else(|e| panic!("load {name}: {e}"));
            let world = CullWorld::from_assets(&a)
                .unwrap_or_else(|| panic!("{name}: no cullable world"));
            let graph = world.graph.clone().expect("sector graph built");
            assert!(!graph.sectors.is_empty(), "{name}: no sectors");
            let (umin, umax) = a.bounds.union_aabb().expect("bounds");
            let c = if name == "labx8" {
                [-95.16, -18.71, 69.78]
            } else { [
                (umin[0] + umax[0]) * 0.5,
                umin[1] + 1.7,
                (umin[2] + umax[2]) * 0.5,
            ] };
            let dirs: [[f32; 3]; 4] = [
                [1.0, 0.0, 0.0],
                [-1.0, 0.0, 0.0],
                [0.0, 0.0, 1.0],
                [0.5, -0.1, -0.5],
            ];
            let mut culler = PortalCuller::new(&graph);
            let mut saw_reduction = false;
            for d in dirs {
                let cam = camera(
                    c,
                    [
                        c[0] + d[0] * 100.0,
                        c[1] + d[1] * 100.0,
                        c[2] + d[2] * 100.0,
                    ],
                    0.1,
                    600.0,
                );
                let mut plain_cache = ViewCache::new(world.batch_count());
                plain_cache.range_budget = 0;
                let plain = cull_view(&world, &cam, 16.0 / 9.0, true, None, &mut plain_cache);
                assert!(plain.visible_triangles > 0, "{name}: empty reference");
                let mut p_cache = ViewCache::new(world.batch_count());
                p_cache.range_budget = 0;
                let portal = cull_view(
                    &world,
                    &cam,
                    16.0 / 9.0,
                    true,
                    Some(&mut culler),
                    &mut p_cache,
                );
                // Every portal-visible visual is frustum-visible.
                for v in &p_cache.visible {
                    assert!(
                        plain_cache.visible.contains(v),
                        "{name}: visual {v} kept by portals but dropped by the frustum"
                    );
                }
                assert!(portal.visible_visuals <= plain.visible_visuals);
                assert!(portal.drawn_triangles <= plain.drawn_triangles);
                assert!(portal.sectors_visible <= graph.sectors.len() as u32);
                if portal.visible_visuals < plain.visible_visuals {
                    saw_reduction = true;
                }
                for r in &p_cache.ranges {
                    assert!(r.index_count > 0 && r.index_count % 3 == 0);
                    assert!(r.index_start + r.index_count <= a.mesh.indices.len() as u32);
                    assert!((r.batch as usize) < a.batches.len());
                }
            }
            if name == "labx8" {
                assert!(
                    saw_reduction,
                    "labx8: portal culling must cut visible visuals"
                );
            }
        }
    }

    #[test]
    fn portal_culling_is_on_by_default_and_can_be_disabled() {
        const ROOT: &str = r"D:\Games\GlobalWarRust";
        if !std::path::Path::new(ROOT).exists() {
            eprintln!("skip: {ROOT} is not present");
            return;
        }
        let mut a = match crate::level::load(ROOT, Some("labx8")) {
            Ok(a) => a,
            Err(e) => {
                eprintln!("skip: labx8 not loadable: {e}");
                return;
            }
        };
        let views = gwe_render::default_views((640, 360));
        let ctx = CullContext::new(&a, &views, false, DEFAULT_RANGE_BUDGET_FACTOR)
            .expect("labx8 has a visual draw map");
        assert!(ctx.portal_culling(), "portal culling is on by default");
        assert!(ctx.sector_count() > 0, "labx8 sector graph loaded");
        assert!(ctx.portal_count() > 0, "labx8 portals loaded");
        let sectors = ctx.sector_count();
        let ctx_off = ctx.with_portal_culling(false);
        assert!(!ctx_off.portal_culling());
        assert_eq!(ctx_off.sector_count(), sectors);
        // A level without a sector graph keeps frustum-only culling.
        a.sectors = SectorGraph::default();
        let ctx_none = CullContext::new(&a, &views, false, DEFAULT_RANGE_BUDGET_FACTOR)
            .expect("draw map");
        assert!(!ctx_none.portal_culling());
        assert_eq!(ctx_none.sector_count(), 0);
    }

    #[test]
    fn shadow_cascades_cull_casters_per_cascade() {
        // Two visuals straight ahead: a near one (4..6 m) and a far one
        // (98..100 m). With the default CSM settings (2 cascades, 120 m,
        // lambda 0.8) cascade 0 ends ~14.8 m: the near visual is inside its
        // light box, the far one is not; cascade 1 sees the far one.
        let bounds = vec![
            visual_bounds_in(0, [-1.0, -1.0, -6.0], [1.0, 1.0, -4.0], 6, Some(0)),
            visual_bounds_in(1, [-1.0, -1.0, -100.0], [1.0, 1.0, -98.0], 6, Some(0)),
        ];
        let world = test_world(bounds, &[draw(0, 0, 0, 6), draw(1, 0, 6, 6)]);
        let cam = camera([0.0, 0.0, 0.0], [0.0, 0.0, -1.0], 0.1, 600.0);
        let aspect = 16.0 / 9.0;
        let mut cache = ViewCache::new(world.batch_count());
        cache.range_budget = DEFAULT_RANGE_BUDGET_FACTOR;
        let out = cull_view(&world, &cam, aspect, true, None, &mut cache);
        assert_eq!(out.visible_visuals, 2);
        assert_eq!(cache.ranges.len(), 1, "both visuals share one merged range");
        assert_eq!(cache.ranges[0].index_start, 0);
        assert_eq!(cache.ranges[0].index_count, 12);
        let settings = gwe_render::ShadowSettings {
            enabled: true,
            ..gwe_render::ShadowSettings::default()
        }
        .sanitized();
        let cascades = compute_shadow_cascades(
            &cam,
            aspect,
            glam::Vec3::from_array([0.45, 0.85, 0.35]),
            settings,
        );
        assert_eq!(cascades.count, 2);
        let count = shadow_cascade_ranges(&world, &cascades, &mut cache);
        assert_eq!(count, 2);
        assert_eq!(cache.shadow_cascades, 0, "update() sets the count, not the helper");
        // Cascade 0: only the near visual.
        assert_eq!(
            cache.shadow_ranges[0],
            vec![WorldBatchRange {
                index_start: 0,
                index_count: 6,
                batch: 0,
            }],
            "near cascade keeps only the near caster"
        );
        // Cascade 1: the far visual at least, and never the near-only subset
        // lone; every range stays valid.
        let c1: u64 = cache.shadow_ranges[1]
            .iter()
            .map(|r| r.index_count as u64 / 3)
            .sum();
        assert!(c1 >= 2 && c1 <= 4, "cascade 1 caster triangles: {c1}");
        for r in &cache.shadow_ranges[1] {
            assert!(r.index_count > 0 && r.index_count % 3 == 0);
            assert!(r.index_start + r.index_count <= 12);
            assert_eq!(r.batch, 0);
        }
        let view_tris: u64 = cache
            .ranges
            .iter()
            .map(|r| r.index_count as u64 / 3)
            .sum();
        let c0_tris: u64 = cache.shadow_ranges[0]
            .iter()
            .map(|r| r.index_count as u64 / 3)
            .sum();
        assert!(c0_tris < view_tris, "near cascade must drop the far caster");
        // No shadows: a cascade count of 0 -> nothing to fill.
        let none = ShadowCascades::default();
        assert_eq!(shadow_cascade_ranges(&world, &none, &mut cache), 0);
    }

    /// Plan 52 §4.5(a): a hidden middle visual must never be drawn through
    /// by the range-budget merge. One material batch with ranges
    /// `[0,6) [6,12) [12,18)`, the middle one hidden: the default budget
    /// factor clamps the target to `world.batch_count() == 1` range, and the
    /// old merge bridged the 6-index gap into `[0,18)` — re-drawing the
    /// hidden item. The fix keeps two ranges (one extra draw call).
    #[test]
    fn hidden_middle_visual_is_not_drawn_through_on_a_tight_budget() {
        let bounds = vec![
            visual_bounds(0, [-1.0, -1.0, -1.0], [1.0, 1.0, 1.0], 6),
            visual_bounds(1, [-1.0, -1.0, -1.0], [1.0, 1.0, 1.0], 6),
            visual_bounds(2, [-1.0, -1.0, -1.0], [1.0, 1.0, 1.0], 6),
        ];
        let mut world = test_world(
            bounds,
            &[draw(0, 0, 0, 6), draw(1, 0, 6, 6), draw(2, 0, 12, 6)],
        );
        // Single-batch world: `min(budget * visible_batches, batch_count)`
        // is 1, so the budget forces a merge whenever more than one range
        // is left.
        world.batch_texture.truncate(1);
        world.batch_order = vec![0];
        world.visibility.hidden = vec![false, true, false];
        world.refresh_visibility();
        let cam = camera([0.0, 0.0, 5.0], [0.0, 0.0, 0.0], 0.1, 100.0);
        let mut cache = ViewCache::new(world.batch_count());
        cache.range_budget = DEFAULT_RANGE_BUDGET_FACTOR;
        let out = cull_view(&world, &cam, 16.0 / 9.0, true, None, &mut cache);
        assert_eq!(out.visible_visuals, 2, "only the two outer visuals are visible");
        assert_eq!(out.visible_triangles, 4);
        let hidden = (6u32, 12u32);
        assert!(
            !cache.ranges.iter().any(|r| {
                let end = r.index_start + r.index_count;
                r.index_start < hidden.1 && end > hidden.0
            }),
            "no emitted range may cover the hidden indices {hidden:?}: {:?}",
            cache.ranges
        );
        assert_eq!(
            out.drawn_triangles, out.visible_triangles,
            "hidden geometry must not be drawn ({:?})",
            cache.ranges
        );
        assert_eq!(cache.ranges.len(), 2, "one extra draw call is accepted");
        // Same world without hiding anything: the budget still merges the
        // two outer ranges into the single `[0,18)` draw the budget asks for.
        let mut all_visible = test_world(
            vec![
                visual_bounds(0, [-1.0, -1.0, -1.0], [1.0, 1.0, 1.0], 6),
                visual_bounds(1, [-1.0, -1.0, -1.0], [1.0, 1.0, 1.0], 6),
                visual_bounds(2, [-1.0, -1.0, -1.0], [1.0, 1.0, 1.0], 6),
            ],
            &[draw(0, 0, 0, 6), draw(1, 0, 6, 6), draw(2, 0, 12, 6)],
        );
        all_visible.batch_texture.truncate(1);
        all_visible.batch_order = vec![0];
        let mut cache2 = ViewCache::new(all_visible.batch_count());
        cache2.range_budget = DEFAULT_RANGE_BUDGET_FACTOR;
        let out2 = cull_view(
            &all_visible,
            &cam,
            16.0 / 9.0,
            true,
            None,
            &mut cache2,
        );
        assert_eq!(out2.visible_visuals, 3);
        assert_eq!(out2.ranges, 1, "frustum-gap merging still works");
        assert_eq!(out2.drawn_triangles, 6);
    }

    /// Plan 52 §4.5(b): a shadow-distance change (`r_shadow_distance`
    /// 30 -> 120) on a static camera rebuilds the per-cascade caster lists
    /// (the old cache decision compared only the camera `view_proj`). The
    /// rebuilt lists equal a fresh start at 120 m; shadows off -> on
    /// rebuilds again. Skipped without game data or a GPU device.
    #[test]
    fn shadow_cascade_cache_rebuilds_when_shadow_distance_changes() {
        use gwe_rhi::{DeviceDesc, RhiInstance};
        use gwe_render::{Renderer, RendererConfig};

        const ROOT: &str = r"D:\Games\GlobalWarRust";
        if !std::path::Path::new(ROOT).exists() {
            eprintln!("skip: {ROOT} is not present");
            return;
        }
        let a = match crate::level::load(ROOT, Some("labx8")) {
            Ok(a) => a,
            Err(e) => {
                eprintln!("skip: labx8 not loadable: {e}");
                return;
            }
        };
        let Ok(inst) = gwe_rhi_wgpu::WgpuInstance::new() else {
            eprintln!("skip: no GPU instance");
            return;
        };
        let Ok(dev) = inst.open_device(None, &DeviceDesc::default()) else {
            eprintln!("skip: no GPU device");
            return;
        };
        let device: std::sync::Arc<dyn gwe_rhi::Device> = std::sync::Arc::from(dev);
        let shadow_settings = |enabled: bool, distance: f32| gwe_render::ShadowSettings {
            enabled,
            resolution: 512,
            cascades: 2,
            max_distance: distance,
            ..gwe_render::ShadowSettings::default()
        };
        let make = |distance: f32| -> Renderer {
            let mut r = Renderer::new(
                device.clone(),
                RendererConfig {
                    width: 320,
                    height: 180,
                    surface_format: None,
                    hdr: true,
                },
            )
            .expect("renderer");
            r.set_world_batches(&a.mesh, &a.textures, &a.batches)
                .expect("labx8 world upload");
            r.set_shadows(shadow_settings(true, distance));
            r
        };
        let mut changed = make(30.0);
        let mut fresh = make(120.0);
        let mut ctx_changed =
            CullContext::new(&a, changed.views(), false, DEFAULT_RANGE_BUDGET_FACTOR)
                .expect("labx8 has a visual draw map");
        let mut ctx_fresh = CullContext::new(&a, fresh.views(), false, DEFAULT_RANGE_BUDGET_FACTOR)
            .expect("labx8 has a visual draw map");
        // Warm both up on the (static) default cameras: the second and later
        // updates are cache hits.
        for _ in 0..4 {
            ctx_changed.update(&mut changed);
            changed.frame(None).expect("changed frame");
            ctx_fresh.update(&mut fresh);
            fresh.frame(None).expect("fresh frame");
        }
        let shadow_30 = ctx_changed.views[0].shadow_ranges.clone();
        let cascades_30 = ctx_changed.views[0].shadow_cascades;
        let ranges_fresh = ctx_fresh.views[0].ranges.clone();
        let shadow_fresh = ctx_fresh.views[0].shadow_ranges.clone();
        let cascades_fresh = ctx_fresh.views[0].shadow_cascades;
        assert_eq!(cascades_30, 2);
        assert_eq!(cascades_fresh, 2);
        assert_ne!(
            shadow_30, shadow_fresh,
            "the 30 m and 120 m cascade caster lists must differ for this test to mean anything"
        );
        let hits_before = ctx_changed.acc[0].cache_hits;
        let rebuilds_before = ctx_changed.acc[0].shadow_rebuilds;

        // Same static camera, new shadow distance: only the cascade lists
        // are rebuilt (the visible draw list stays cached).
        changed.set_shadows(shadow_settings(true, 120.0));
        ctx_changed.update(&mut changed);
        changed.frame(None).expect("changed frame");
        assert_eq!(
            ctx_changed.acc[0].shadow_rebuilds,
            rebuilds_before + 1,
            "r_shadow_distance 30 -> 120 on a static camera must rebuild the cascades"
        );
        assert_eq!(
            ctx_changed.acc[0].cache_hits, hits_before,
            "the shadow-only rebuild is not a cache hit"
        );
        assert_eq!(
            ctx_changed.views[0].shadow_ranges, shadow_fresh,
            "after 30 -> 120 the CPU shadow lists equal a fresh start at 120"
        );
        assert_eq!(ctx_changed.views[0].shadow_cascades, cascades_fresh);
        assert_eq!(
            ctx_changed.views[0].ranges, ranges_fresh,
            "the visible draw list equals a fresh start"
        );

        // Shadows off: no cascade lists; back on at 120 m: rebuilt to the
        // same lists as the fresh 120 m renderer.
        changed.set_shadows(shadow_settings(false, 120.0));
        ctx_changed.update(&mut changed);
        changed.frame(None).expect("changed frame");
        assert_eq!(
            ctx_changed.views[0].shadow_cascades, 0,
            "shadows off drops the cascade lists"
        );
        changed.set_shadows(shadow_settings(true, 120.0));
        ctx_changed.update(&mut changed);
        changed.frame(None).expect("changed frame");
        assert_eq!(
            ctx_changed.views[0].shadow_ranges, shadow_fresh,
            "shadows off -> on rebuilds the 120 m cascade lists"
        );
        assert_eq!(ctx_changed.views[0].shadow_cascades, cascades_fresh);
    }
 

    #[test]
    fn budget_one_limits_extra_merged_indices() {
        let bounds = vec![
            visual_bounds(0, [-1.0, -1.0, -1.0], [1.0, 1.0, 1.0], 6),
            visual_bounds(1, [-1.0, -1.0, -1.0], [1.0, 1.0, 1.0], 6),
        ];
        // Two visible runs 1000 indices apart: merging would add 1000 indices
        // for 12 visible ones, far above `merge_extra_index_cap(12) == 6`.
        let world = test_world(bounds, &[draw(0, 0, 0, 6), draw(1, 0, 1006, 6)]);
        let cam = camera([0.0, 0.0, 5.0], [0.0, 0.0, 0.0], 0.1, 100.0);
        let mut cache = ViewCache::new(world.batch_count());
        cache.range_budget = 1;
        let out = cull_view(&world, &cam, 16.0 / 9.0, true, None, &mut cache);
        assert_eq!(out.exact_ranges, 2);
        assert_eq!(out.gap_candidates, 1);
        assert_eq!(out.merges, 0, "the costly gap is refused by the price cap");
        assert_eq!(out.added_indices, 0);
        assert_eq!(out.ranges, 2);
        assert_eq!(out.visible_triangles, 4);
        assert_eq!(out.drawn_triangles, 4, "no extra triangles drawn");
        assert!(cache.ranges.iter().all(|r| r.index_count == 6));
        // Cap bounds: half of the visible indices, absolute cap for huge sets.
        assert_eq!(merge_extra_index_cap(12), 6);
        assert_eq!(merge_extra_index_cap(10_000_000), MERGE_EXTRA_INDEX_ABS_CAP);
        assert!(merge_extra_index_cap(1_000_000) < 1_000_000);
    }

    #[test]
    fn budget_two_merges_only_the_needed_gaps_on_equal_prices() {
        let bounds = vec![
            visual_bounds(0, [-1.0, -1.0, -1.0], [1.0, 1.0, 1.0], 6),
            visual_bounds(1, [-1.0, -1.0, -1.0], [1.0, 1.0, 1.0], 6),
            visual_bounds(2, [-1.0, -1.0, -1.0], [1.0, 1.0, 1.0], 6),
        ];
        let world = test_world(
            bounds,
            &[draw(0, 0, 0, 6), draw(1, 0, 12, 6), draw(2, 0, 24, 6)],
        );
        let cam = camera([0.0, 0.0, 5.0], [0.0, 0.0, 0.0], 0.1, 100.0);
        let mut cache = ViewCache::new(world.batch_count());
        cache.range_budget = 2;
        let out = cull_view(&world, &cam, 16.0 / 9.0, true, None, &mut cache);
        // target = min(2 * 1 visible batch, 2 world batches) = 2, so exactly
        // one of the two equal 6-index gaps is merged (tie-break by position).
        assert_eq!(out.exact_ranges, 3);
        assert_eq!(out.gap_candidates, 2);
        assert_eq!(out.merges, 1, "only the needed number of equal-price gaps merges");
        assert_eq!(out.added_indices, 6);
        assert_eq!(out.ranges, 2);
        assert_eq!(out.visible_triangles, 6);
        assert_eq!(out.drawn_triangles, 8);
        assert_eq!(
            cache.ranges,
            vec![
                WorldBatchRange {
                    index_start: 0,
                    index_count: 18,
                    batch: 0,
                },
                WorldBatchRange {
                    index_start: 24,
                    index_count: 6,
                    batch: 0,
                },
            ]
        );
        // Budget 0 keeps the exact runs: no lost or extra triangles.
        cache.range_budget = 0;
        let exact = cull_view(&world, &cam, 16.0 / 9.0, true, None, &mut cache);
        assert_eq!(exact.ranges, 3);
        assert_eq!(exact.merges, 0);
        assert_eq!(exact.drawn_triangles, exact.visible_triangles);
        assert_eq!(exact.added_indices, 0);
    }

    #[test]
    fn forbidden_interval_is_never_bridged_in_view_or_shadow_lists() {
        let bounds = vec![
            visual_bounds(0, [-1.0, -1.0, -6.0], [1.0, 1.0, -4.0], 6),
            visual_bounds(1, [-1.0, -1.0, -6.0], [1.0, 1.0, -4.0], 6),
        ];
        let mut world = test_world(bounds, &[draw(0, 0, 0, 6), draw(1, 0, 12, 6)]);
        // Explicitly forbidden alternative-LOD interval between the two runs.
        world.forbidden = vec![(6, 12)];
        world.refresh_visibility();
        let cam = camera([0.0, 0.0, 0.0], [0.0, 0.0, -1.0], 0.1, 600.0);
        let aspect = 16.0 / 9.0;
        for budget in [0u32, 1, 2] {
            let mut cache = ViewCache::new(world.batch_count());
            cache.range_budget = budget;
            let out = cull_view(&world, &cam, aspect, true, None, &mut cache);
            assert_eq!(out.visible_visuals, 2);
            assert_eq!(out.ranges, 2, "budget {budget}: forbidden gap stays open");
            assert_eq!(out.merges, 0);
            let expected_skips = if budget == 1 { 1 } else { 0 };
            assert_eq!(out.forbidden_skips, expected_skips);
            assert_eq!(out.drawn_triangles, out.visible_triangles);
            for r in &cache.ranges {
                let end = r.index_start + r.index_count;
                assert!(
                    r.index_start >= 12 || end <= 6,
                    "range overlaps forbidden interval: {r:?}"
                );
            }
        }
        // The shadow cascade list honours the same forbidden invariant.
        let settings = gwe_render::ShadowSettings {
            enabled: true,
            ..gwe_render::ShadowSettings::default()
        }
        .sanitized();
        let cascades = compute_shadow_cascades(
            &cam,
            aspect,
            glam::Vec3::from_array([0.45, 0.85, 0.35]),
            settings,
        );
        let mut cache = ViewCache::new(world.batch_count());
        let count = shadow_cascade_ranges(&world, &cascades, &mut cache);
        assert!(count > 0);
        for c in 0..count as usize {
            for r in &cache.shadow_ranges[c] {
                let end = r.index_start + r.index_count;
                assert!(
                    r.index_start >= 12 || end <= 6,
                    "shadow range overlaps forbidden interval: {r:?}"
                );
            }
        }
        assert!(cache.shadow_query.visuals_tested >= 1);
        assert!(
            cache.shadow_query.visuals_tested <= world.bounds.len() as u32,
            "one BVH traversal per view independent of the cascade count"
        );
    }

    #[test]
    fn shadow_key_follows_real_light_matrices_and_revisions() {
        let cam = camera([0.0, 0.0, 0.0], [0.0, 0.0, -1.0], 0.1, 600.0);
        let settings = gwe_render::ShadowSettings {
            enabled: true,
            ..gwe_render::ShadowSettings::default()
        }
        .sanitized();
        let sun = glam::Vec3::from_array([0.45, 0.85, 0.35]);
        let c0 = compute_shadow_cascades(&cam, 16.0 / 9.0, sun, settings);
        let k_a = ShadowKey::new(&c0, 0, 0);
        let k_b = ShadowKey::new(&c0, 0, 0);
        assert!(k_a == k_b, "identical cascades and revisions share a key");
        // Hidden or forbidden changes invalidate the key.
        assert!(k_a != ShadowKey::new(&c0, 1, 0));
        assert!(k_a != ShadowKey::new(&c0, 0, 1));
        // A different sun direction changes the real light matrices.
        let c_sun = compute_shadow_cascades(
            &cam,
            16.0 / 9.0,
            glam::Vec3::from_array([-0.45, 0.85, 0.35]),
            settings,
        );
        assert!(k_a != ShadowKey::new(&c_sun, 0, 0));
        // A moved camera changes the cascade matrices.
        let cam_moved = camera([5.0, 0.0, 0.0], [5.0, 0.0, -1.0], 0.1, 600.0);
        let c_moved = compute_shadow_cascades(&cam_moved, 16.0 / 9.0, sun, settings);
        assert!(k_a != ShadowKey::new(&c_moved, 0, 0));
    }
}

