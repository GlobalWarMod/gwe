//! Instanced detail objects (X-Ray `level.details`: grass / clutter).
//!
//! Loads `<root>/gamedata/levels/<level>/level.details` (parsed by
//! `gwe_assets_xray::details`) and the level's `build_details` atlas, uploads
//! the static detail models + atlas through [`Renderer::set_details`] and
//! decompresses the slot grid into per-cell instance buckets (4×4 slots =
//! 8×8 m cells). Every frame [`DetailsSystem::update`] gathers the instances
//! within the detail radius of each view's camera, applies the X-Ray distance
//! fade (`alpha = clamp((d² - 1) / (fade² - 1), 0, 1)`, `scale *= 1 - alpha`),
//! culls tiny / SSA-far instances (`ssa = scale² R² / d² < ps_r__ssaDISCARD² /
//! (W·H)`), buckets them by model and uploads one instance stream + draw list
//! per view ([`Renderer::set_details_view`]) — one draw call per model.
//! Every instance also carries the CPU grass trample bend
//! ([`crate::trample::TrampleField::bend_at`]) as `DetailInstanceGpu::bend`
//! (`[0, 0]` when nobody is trampling the grass).
//! Detail grass rooted under the water surface is culled before upload
//! ([`WaterField::is_below_surface`] on the level's `effects\water` batches
//! rasterized into a 1 m grid by [`crate::water_field`]): blades no longer
//! poke through the water as dark line artifacts.
//!
//! Positions come from the slot grid only (`y = slot.y_base()`): no static
//! geometry raycast is performed (deviation of up to ~0.3 m on slopes).

use std::path::Path;
use std::time::Instant;

use gwe_assets::AssetRoot;
use gwe_assets_xray::details::{
    decompress_slot, DecompressOptions, DetailInstance, DetailModel, DetailsFile, DetailsHeader,
    DetailsLimits,
};
use gwe_render::{
    DetailDraw, DetailInstanceGpu, DetailMesh, DetailModelRange, Renderer,
};
use crate::trample::{TrampleField, TRAMPLE_RADIUS_ACTOR, TRAMPLE_RADIUS_PLAYER};
use crate::water_field::{WaterField, WATER_DETAIL_MARGIN};

/// Default detail radius in metres (`--detail-radius`, 30 m).
pub const DEFAULT_RADIUS: f32 = 30.0;
/// Minimum / maximum of `--detail-radius`.
pub const MIN_RADIUS: f32 = 5.0;
/// Maximum of `--detail-radius` (X-Ray `r__detail_radius` range is 25..300;
/// GWE caps it at 60 m so the per-view instance stream stays small).
pub const MAX_RADIUS: f32 = 60.0;
/// Default instance scale multiplier (`--detail-scale`).
pub const DEFAULT_SCALE: f32 = 1.0;
/// Range of `--detail-scale`.
pub const MIN_SCALE: f32 = 0.2;
/// Range of `--detail-scale`.
pub const MAX_SCALE: f32 = 4.0;
/// Default `r__detail_height` (`--detail-height`).
pub const DEFAULT_HEIGHT: f32 = 1.0;
/// Range of `--detail-height`.
pub const MIN_HEIGHT: f32 = 0.01;
/// Range of `--detail-height`.
pub const MAX_HEIGHT: f32 = 16.0;
/// X-Ray `ps_r__ssaDISCARD` (pixels): the SSA discard threshold is
/// `SSA_DISCARD_PX² / (width · height)`.
pub const SSA_DISCARD_PX: f32 = 3.5;
/// Instances whose faded scale drops below this are culled (fade tail).
pub const MIN_VISIBLE_SCALE: f32 = 0.05;

/// Tuning of the detail system (`--detail-*` flags), sanitised on use.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct DetailsOptions {
    /// Detail radius / fade distance in metres (`--detail-radius`).
    pub radius: f32,
    /// Compression density `r__detail_density` (`--detail-density`):
    /// sample grid `ceil(2 / density)` per 2 m slot.
    pub density: f32,
    /// Extra instance scale multiplier (`--detail-scale`).
    pub scale: f32,
    /// `r__detail_height` decompression height/scale multiplier.
    pub height: f32,
    /// Bend grass near players and actors.
    pub trample: bool,
}

impl Default for DetailsOptions {
    fn default() -> Self {
        Self {
            radius: DEFAULT_RADIUS,
            density: gwe_assets_xray::details::DEFAULT_DETAIL_DENSITY,
            scale: DEFAULT_SCALE,
            height: DEFAULT_HEIGHT,
            trample: true,
        }
    }
}

impl DetailsOptions {
    /// Clamps every field to the supported range (non-finite → default).
    pub fn sanitized(self) -> Self {
        let clamp = |v: f32, lo: f32, hi: f32, def: f32| {
            if v.is_finite() {
                v.clamp(lo, hi)
            } else {
                def
            }
        };
        Self {
            radius: clamp(self.radius, MIN_RADIUS, MAX_RADIUS, DEFAULT_RADIUS),
            density: clamp(
                self.density,
                gwe_assets_xray::details::MIN_DETAIL_DENSITY,
                gwe_assets_xray::details::MAX_DETAIL_DENSITY,
                gwe_assets_xray::details::DEFAULT_DETAIL_DENSITY,
            ),
            scale: clamp(self.scale, MIN_SCALE, MAX_SCALE, DEFAULT_SCALE),
            height: clamp(self.height, MIN_HEIGHT, MAX_HEIGHT, DEFAULT_HEIGHT),
            trample: self.trample,
        }
    }
}

/// Fade factor `alpha = clamp((d² - 1) / (fade² - 1), 0, 1)` (X-Ray
/// `UpdateVisibleM`: full size within 1 m, zero at `fade` metres).
pub fn detail_fade(dist2: f32, fade: f32) -> f32 {
    let fade2 = fade * fade;
    if !dist2.is_finite() || !(fade2 > 1.0) {
        return 1.0;
    }
    ((dist2 - 1.0) / (fade2 - 1.0)).clamp(0.0, 1.0)
}

/// SSA discard threshold `r_ssaDISCARD = ps_r__ssaDISCARD² / (width · height)`
/// of a view target.
pub fn detail_ssa_discard(width: u32, height: u32) -> f32 {
    let pixels = (width.max(1) as f32) * (height.max(1) as f32);
    SSA_DISCARD_PX * SSA_DISCARD_PX / pixels
}

/// Final instance scale after the distance fade, or `None` when the instance
/// is culled: outside the radius, faded below [`MIN_VISIBLE_SCALE`], or its
/// screen-space size `ssa = scale² · radius_model² / d²` is below
/// `ssa_discard`.
pub fn detail_visible_scale(
    base_scale: f32,
    dist2: f32,
    model_radius: f32,
    fade: f32,
    ssa_discard: f32,
) -> Option<f32> {
    if !base_scale.is_finite()
        || base_scale <= 0.0
        || !model_radius.is_finite()
        || model_radius <= 0.0
        || !dist2.is_finite()
        || dist2 < 0.0
    {
        return None;
    }
    if dist2 > fade * fade {
        return None;
    }
    let scale = base_scale * (1.0 - detail_fade(dist2, fade));
    if scale < MIN_VISIBLE_SCALE {
        return None;
    }
    if dist2 > 1e-12 && ssa_discard > 0.0 {
        let ssa = scale * scale * model_radius * model_radius / dist2;
        if ssa < ssa_discard {
            return None;
        }
    }
    Some(scale)
}

/// Merges the parsed detail models into the combined GPU mesh payload
/// ([`DetailMesh`]): vertices are appended in model order and each model's
/// index list stays local to its own `base_vertex` range (indices of the
/// other models are never rebased).
///
/// T2: every model is validated with [`DetailModel::validate_geometry`]
/// **before** its geometry is appended — an index `>= vertices.len()` (for
/// example exactly `nv`, or across a neighbour's first vertex) would
/// otherwise address the next model's vertices after the merge. The parser
/// already skips such models together with their slot sub-details; this is
/// the final gate for a directly constructed [`DetailsFile`], and reports
/// the offending model index strictly.
pub(crate) fn build_detail_mesh(models: &[DetailModel]) -> Result<DetailMesh, String> {
    let mut vertex_total: usize = 0;
    let mut index_total: usize = 0;
    for (i, m) in models.iter().enumerate() {
        m.validate_geometry()
            .map_err(|e| format!("detail model {i}: {e}"))?;
        vertex_total = vertex_total
            .checked_add(m.vertices.len())
            .ok_or_else(|| format!("detail model {i}: vertex total overflows"))?;
        index_total = index_total
            .checked_add(m.indices.len())
            .ok_or_else(|| format!("detail model {i}: index total overflows"))?;
        if vertex_total > i32::MAX as usize || index_total > u32::MAX as usize {
            return Err(format!(
                "detail model {i}: combined mesh too large ({vertex_total} vertices, {index_total} indices)"
            ));
        }
    }
    let vertex_floats = vertex_total
        .checked_mul(5)
        .ok_or_else(|| format!("detail mesh vertex data ({vertex_total} vertices) overflows"))?;
    let mut mesh = DetailMesh::default();
    mesh.vertices
        .try_reserve_exact(vertex_floats)
        .map_err(|e| format!("details mesh vertices ({vertex_floats} floats): {e}"))?;
    mesh.indices
        .try_reserve_exact(index_total)
        .map_err(|e| format!("details mesh indices ({index_total}): {e}"))?;
    mesh.models
        .try_reserve_exact(models.len())
        .map_err(|e| format!("details mesh models ({}): {e}", models.len()))?;
    for m in models {
        let base_vertex = mesh.vertex_count() as i32;
        for v in &m.vertices {
            mesh.vertices
                .extend_from_slice(&[v.pos[0], v.pos[1], v.pos[2], v.uv[0], v.uv[1]]);
        }
        let index_start = mesh.indices.len() as u32;
        mesh.indices.extend(m.indices.iter().map(|&i| i as u32));
        mesh.models.push(DetailModelRange {
            index_start,
            index_count: m.indices.len() as u32,
            base_vertex,
        });
    }
    Ok(mesh)
}

/// Per-view numbers of the last [`DetailsGather::gather`] call.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ViewGatherStats {
    /// Instances uploaded for the view.
    pub instances: u32,
    /// Draw calls (one per model with visible instances).
    pub draws: u32,
    /// Cells scanned (inside the radius square).
    pub cells: u32,
    /// Candidate instances examined in those cells.
    pub candidates: u32,
}

/// CPU gather state: the decompressed per-cell instance grid and the tuned
/// culling parameters. Pure CPU (no GPU), unit-testable.
pub struct DetailsGather {
    /// Slot grid header (`offs_x/offs_z`, `size_x/size_z`, cell counts).
    pub header: DetailsHeader,
    /// Decompressed instances bucketed by `4×4`-slot cell
    /// (`cz * cell_count_x + cx`).
    pub cells: Vec<Vec<DetailInstance>>,
    /// Bounding sphere radius per model (`DetailModel::radius`).
    pub model_radius: Vec<f32>,
    /// Detail radius / fade distance in metres.
    pub radius: f32,
    /// Extra instance scale multiplier.
    pub scale: f32,
    /// Scratch subset of the live footprints that can reach the current cell.
    cell_trample: TrampleField,
    /// Per-model draw buckets (reused, no per-frame allocation).
    buckets: Vec<Vec<DetailInstanceGpu>>,
    /// Flattened instance stream of the last gather (model order).
    pub instances: Vec<DetailInstanceGpu>,
    /// Draw list of the last gather (one entry per non-empty model).
    pub draws: Vec<DetailDraw>,
}

impl DetailsGather {
    /// Decompresses every slot of `file` into the per-cell buckets
    /// (`DecompressOptions` density / height). `water` is the level water
    /// field: detail bases rooted under the water surface are discarded once
    /// after decompression (pass `WaterField::default()` to disable). Returns
    /// the gather state and the raw decompressed instance count.
    ///
    /// The grid, model table and decompressed instance count are checked
    /// against [`DetailsLimits::DEFAULT`] **before** any allocation or
    /// decompression loop (T1); an exceeded limit is an error naming the
    /// limit. A grid with a zero side (`size_x == 0` or `size_z == 0`,
    /// including the parser-normalised `0 × 0`) is an empty grid: zero cells,
    /// zero instances, no allocation. Before T1 each axis was raised to ≥ 1
    /// separately (`cell_count_*.max(1)`), so `(0, u32::MAX)` requested
    /// `1 × 1 073 741 824` cell headers (~24 GiB on x64).
    #[cfg(test)]
    pub fn from_file(
        file: &DetailsFile,
        opts: DecompressOptions,
        radius: f32,
        scale: f32,
        water: &WaterField,
    ) -> Result<(Self, usize), String> {
        Self::from_file_with_limits(file, opts, radius, scale, water, &DetailsLimits::DEFAULT)
    }

    /// [`Self::from_file`] with an explicit limit set (small artificial
    /// budgets in tests / callers with a known art budget).
    #[cfg(test)]
    pub fn from_file_with_limits(
        file: &DetailsFile,
        opts: DecompressOptions,
        radius: f32,
        scale: f32,
        water: &WaterField,
        limits: &DetailsLimits,
    ) -> Result<(Self, usize), String> {
        Self::decompress(file, opts, radius, scale, water, limits, &crate::startup::Cancel::default())
    }

    fn decompress(
        file: &DetailsFile,
        opts: DecompressOptions,
        radius: f32,
        scale: f32,
        water: &WaterField,
        limits: &DetailsLimits,
        cancel: &crate::startup::Cancel,
    ) -> Result<(Self, usize), String> {
        cancel.check()?;
        let header = file.header;
        // T1: a zero side is an empty grid — no cells, no loop over the
        // declared extent (the other side may be u32::MAX on a damaged file).
        let empty_grid = header.has_empty_axis();
        let cells_x = header.cell_count_x();
        let cells_z = header.cell_count_z();
        let cell_count: usize = if empty_grid || cells_x == 0 || cells_z == 0 {
            0
        } else {
            let cells = (cells_x as u64)
                .checked_mul(cells_z as u64)
                .ok_or_else(|| {
                    format!(
                        "details grid {} x {} cell count overflows",
                        header.size_x, header.size_z
                    )
                })?;
            if cells > limits.max_cells {
                return Err(format!(
                    "details grid {} x {} = {cells} cells exceeds the limit of {} (DetailsLimits::max_cells)",
                    header.size_x, header.size_z, limits.max_cells
                ));
            }
            let slots = header.slot_count_u64();
            if slots > limits.max_grid_slots {
                return Err(format!(
                    "details grid {} x {} = {slots} slots exceeds the limit of {} (DetailsLimits::max_grid_slots)",
                    header.size_x, header.size_z, limits.max_grid_slots
                ));
            }
            usize::try_from(cells)
                .map_err(|_| format!("details cell count {cells} does not fit in usize"))?
        };
        if file.models.len() as u64 > limits.max_models as u64 {
            return Err(format!(
                "details model table holds {} models, limit is {} (DetailsLimits::max_models)",
                file.models.len(),
                limits.max_models
            ));
        }
        let mut cells: Vec<Vec<DetailInstance>> = Vec::new();
        cells
            .try_reserve_exact(cell_count)
            .map_err(|e| format!("details cells ({cell_count}): {e}"))?;
        cells.resize_with(cell_count, Vec::new);
        let mut total = 0usize;
        if !empty_grid && !file.slots.is_empty() {
            // `file.slots` is in row-major grid order (`sz * size_x + sx`);
            // iterating it (instead of the declared `size_x × size_z` extent)
            // also keeps a short slot array from looping over the grid.
            for (idx, slot) in file.slots.iter().enumerate() {
                if idx % 256 == 0 {
                    cancel.check()?;
                }
                if slot.is_empty() {
                    continue;
                }
                let Some((sx, sz)) = header.slot_x_z(idx) else {
                    continue;
                };
                let (cx, cz) = header.cell_of_slot(sx, sz);
                let cell_idx = (cz as usize) * (cells_x as usize) + cx as usize;
                let Some(cell) = cells.get_mut(cell_idx) else {
                    continue;
                };
                let before = cell.len();
                decompress_slot(&header, sx, sz, slot, &file.models, opts, cell);
                let added = cell.len() - before;
                total = total
                    .checked_add(added)
                    .ok_or_else(|| "details instance count overflows".to_string())?;
                if total as u64 > limits.max_instances {
                    return Err(format!(
                        "decompressed detail instances exceed the limit of {} (DetailsLimits::max_instances) at slot ({sx}, {sz})",
                        limits.max_instances
                    ));
                }
            }
        }
        // The level water grid and roots are static. Apply the filter only
        // after checking the raw decompression budget, preserving load stats.
        if !water.is_empty() {
            for cell in &mut cells {
                cancel.check()?;
                cell.retain(|i| {
                    !water.is_below_surface([i.pos_x, i.pos_y, i.pos_z], WATER_DETAIL_MARGIN)
                });
            }
        }
        let model_radius: Vec<f32> = file
            .models
            .iter()
            .map(|m| {
                if m.radius.is_finite() && m.radius > 0.0 {
                    m.radius
                } else {
                    0.05
                }
            })
            .collect();
        let mut buckets: Vec<Vec<DetailInstanceGpu>> = Vec::new();
        buckets
            .try_reserve_exact(model_radius.len())
            .map_err(|e| format!("details buckets ({}): {e}", model_radius.len()))?;
        buckets.resize_with(model_radius.len(), Vec::new);
        Ok((
            Self {
                cell_trample: TrampleField::new(),
                header,
                cells,
                model_radius,
                radius,
                scale,
                buckets,
                instances: Vec::new(),
                draws: Vec::new(),
            },
            total,
        ))
    }

    /// Number of decompressed instances over all cells.
    pub fn instance_total(&self) -> usize {
        self.cells.iter().map(|c| c.len()).sum()
    }

    /// Gathers the instances visible from `cam` (world position) for a view
    /// target of `width` × `height` pixels into [`Self::instances`] /
    /// [`Self::draws`], applying the grass trample `bend` of every instance
    /// from `trample` (`[0, 0]` when the field is empty). Reuses the internal
    /// buffers (no allocation after warm-up).
    pub fn gather(
        &mut self,
        cam: [f32; 3],
        width: u32,
        height: u32,
        trample: &TrampleField,
    ) -> ViewGatherStats {
        for b in &mut self.buckets {
            b.clear();
        }
        self.instances.clear();
        self.draws.clear();
        let mut stats = ViewGatherStats::default();
        let header = &self.header;
        let cells_x = header.cell_count_x();
        let cells_z = header.cell_count_z();
        // Empty grid / empty model table: nothing to gather. The i32 cast
        // below needs both counts to fit (T1: `from_file` limits already cap
        // them; this also covers a directly constructed header).
        if cells_x == 0
            || cells_z == 0
            || cells_x > i32::MAX as u32
            || cells_z > i32::MAX as u32
            || self.buckets.is_empty()
        {
            return stats;
        }
        let fade = self.radius;
        let fade2 = fade * fade;
        let ssa_discard = detail_ssa_discard(width, height);
        let cell_size = gwe_assets_xray::details::DETAIL_CELL_SIZE;
        let origin_x = header.origin_x();
        let origin_z = header.origin_z();
        let cx_lo = (((cam[0] - fade - origin_x) / cell_size).floor() as i32)
            .clamp(0, cells_x as i32 - 1);
        let cx_hi = (((cam[0] + fade - origin_x) / cell_size).floor() as i32)
            .clamp(0, cells_x as i32 - 1);
        let cz_lo = (((cam[2] - fade - origin_z) / cell_size).floor() as i32)
            .clamp(0, cells_z as i32 - 1);
        let cz_hi = (((cam[2] + fade - origin_z) / cell_size).floor() as i32)
            .clamp(0, cells_z as i32 - 1);
        for cz in cz_lo..=cz_hi {
            let z0 = origin_z + cz as f32 * cell_size;
            let z1 = z0 + cell_size;
            let nz = cam[2].clamp(z0, z1);
            let dzc = nz - cam[2];
            for cx in cx_lo..=cx_hi {
                let x0 = origin_x + cx as f32 * cell_size;
                let x1 = x0 + cell_size;
                let nx = cam[0].clamp(x0, x1);
                let dxc = nx - cam[0];
                // Circle vs cell AABB: skip cells outside the fade radius.
                if dxc * dxc + dzc * dzc > fade2 {
                    continue;
                }
                let Some(cell_idx) = (cz as usize)
                    .checked_mul(cells_x as usize)
                    .and_then(|base| base.checked_add(cx as usize))
                else {
                    continue;
                };
                let Some(cell) = self.cells.get(cell_idx) else {
                    continue;
                };
                if cell.is_empty() {
                    continue;
                }
                stats.cells += 1;
                stats.candidates += cell.len() as u32;
                // X-Ray jitter can put roots outside the cell by density / 1.7
                // (< 0.6 m at maximum density). Include a conservative metre.
                let local = if trample.len() > 2 {
                    self.cell_trample.select_xz(
                        trample,
                        [x0 - 1.0, z0 - 1.0],
                        [x1 + 1.0, z1 + 1.0],
                    );
                    &self.cell_trample
                } else {
                    trample
                };
                for inst in cell {
                    let Some(&model_radius) = self.model_radius.get(inst.model as usize) else {
                        continue;
                    };
                    let dx = inst.pos_x - cam[0];
                    let dy = inst.pos_y - cam[1];
                    let dz = inst.pos_z - cam[2];
                    let dist2 = dx * dx + dy * dy + dz * dz;
                    let Some(scale) = detail_visible_scale(
                        inst.scale * self.scale,
                        dist2,
                        model_radius,
                        fade,
                        ssa_discard,
                    ) else {
                        continue;
                    };
                    let Some(bucket) = self.buckets.get_mut(inst.model as usize) else {
                        continue;
                    };
                    bucket.push(DetailInstanceGpu {
                        pos: [inst.pos_x, inst.pos_y, inst.pos_z],
                        scale,
                        yaw: inst.yaw,
                        hemi: inst.hemi,
                        sun: inst.sun,
                        wave: inst.wave as f32,
                        bend: local.bend_at([inst.pos_x, inst.pos_y, inst.pos_z]),
                    });
                }
            }
        }
        // Flatten the per-model buckets in model order (<= 49 draws).
        for (model, bucket) in self.buckets.iter().enumerate() {
            if bucket.is_empty() {
                continue;
            }
            let first_instance = self.instances.len() as u32;
            self.instances.extend_from_slice(bucket);
            self.draws.push(DetailDraw {
                model: model as u16,
                first_instance,
                instance_count: bucket.len() as u32,
            });
        }
        stats.instances = self.instances.len() as u32;
        stats.draws = self.draws.len() as u32;
        stats
    }
}

/// Per-frame stats entry of one view (for the debug log).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ViewDetailStat {
    pub view: usize,
    pub instances: u32,
    pub draws: u32,
    pub cells: u32,
}

/// Loaded detail system: gather state plus load/update measurements.
pub struct DetailsSystem {
    gather: DetailsGather,
    opts: DetailsOptions,
    model_count: usize,
    instance_total: usize,
    load_ms: f64,
    frames: u64,
    update_ms_sum: f64,
    peak_instances: u32,
    peak_draws: u32,
    view_stats: Vec<ViewDetailStat>,
    /// Reused scratch of the due views (`index, camera, width, height`).
    view_infos: Vec<(usize, [f32; 3], u32, u32)>,
    /// CPU grass trample field: footprints of the player / NPCs / agents,
    /// applied as the per-instance `bend` of the gathered instances.
    trample: TrampleField,
}

impl DetailsSystem {
    /// Loads `levels/<level>/level.details` + `build_details.dds` from `root`
    /// (a game root containing `gamedata/` or the `gamedata` directory
    /// itself), uploads the detail models and atlas to `renderer` and
    /// decompresses the instance grid. `water` is the level's water field:
    /// detail bases rooted under its surface are culled in
    /// [`DetailsGather::gather`]. Returns `Ok(None)` (one info line) when
    /// the level has no `level.details` file.
    pub fn load(
        root: &str,
        level: &str,
        renderer: &mut Renderer,
        opts: DetailsOptions,
        water: &WaterField,
        cancel: &crate::startup::Cancel,
    ) -> Result<Option<Self>, String> {
        cancel.check()?;
        let opts = opts.sanitized();
        let t_all = Instant::now();
        let level_dir = format!("levels/{level}");
        let asset_root = AssetRoot::open(root).map_err(|e| format!("asset root: {e}"))?;
        // `level.details`: the asset root, then `<root>/levels/<level>/` and
        // `<root>/gamedata/levels/<level>/` as plain filesystem fallbacks.
        let details_virtual = format!("{level_dir}/level.details");
        let bytes = match cancel.read(&asset_root, &details_virtual) {
            Ok(b) => b,
            Err(e) => {
                cancel.check()?;
                let candidates = [
                    Path::new(root).join(&details_virtual),
                    Path::new(root).join("gamedata").join(&details_virtual),
                ];
                let found = candidates.iter().find_map(|p| {
                    let file = std::fs::File::open(p).ok()?;
                    let len = usize::try_from(file.metadata().ok()?.len()).ok()?;
                    cancel.read_exact(file, len).ok()
                });
                cancel.check()?;
                match found {
                    Some(b) => b,
                    None => {
                        let line = format!(
                            "details: {details_virtual} not found ({e}) — detail objects disabled"
                        );
                        println!("{line}");
                        log::info!("{line}");
                        return Ok(None);
                    }
                }
            }
        };
        let t_parse = Instant::now();
        let file = DetailsFile::parse(&bytes).map_err(|e| format!("parse {details_virtual}: {e}"))?;
        for w in file.warnings.iter().take(4) {
            log::warn!("level.details: {w}");
        }
        drop(bytes);
        let parse_ms = t_parse.elapsed().as_secs_f64() * 1000.0;
        if file.models.is_empty() {
            // Every model was missing or skipped as corrupt (T2): nothing can
            // be uploaded, disable details instead of failing the level load.
            let line = format!(
                "details: {details_virtual} has no usable detail models — detail objects disabled"
            );
            println!("{line}");
            log::warn!("{line}");
            return Ok(None);
        }

        // --- static model geometry (validated before the merge, T2) ----------
        let mesh = build_detail_mesh(&file.models).map_err(|e| format!("details mesh: {e}"))?;

        // --- instance decompression into per-cell buckets (before GPU) --------
        // T1: grid / model / instance limits are checked before any GPU upload;
        // a zero-side grid decompresses to zero cells without looping over the
        // declared extent.
        let t_decomp = Instant::now();
        let d_opts = DecompressOptions::new(opts.density, opts.height);
        let (gather, instance_total) =
            DetailsGather::decompress(
                &file, d_opts, opts.radius, opts.scale, water, &DetailsLimits::DEFAULT, cancel,
            ).map_err(|e| format!("details decompress: {e}"))?;
        let decompress_ms = t_decomp.elapsed().as_secs_f64() * 1000.0;
        let model_count = file.models.len();
        let slot_count = file.slots.len();
        drop(file);

        // --- atlas (`levels/<level>/build_details.dds`) ----------------------
        let t_atlas = Instant::now();
        let atlas_path = format!("{level_dir}/build_details.dds");
        cancel.check()?;
        let atlas = match crate::level::load_static_texture(&asset_root, &atlas_path, cancel, 0) {
            Ok(t) => t,
            Err(e) => {
                let line = format!(
                    "details: atlas {atlas_path} could not be loaded ({e}) — detail objects disabled"
                );
                println!("{line}");
                log::warn!("{line}");
                return Ok(None);
            }
        };
        let atlas_ms = t_atlas.elapsed().as_secs_f64() * 1000.0;

        // --- GPU upload -------------------------------------------------------
        cancel.check()?;
        let t_upload = Instant::now();
        let stats = renderer
            .set_details(&mesh, &atlas)
            .map_err(|e| format!("details upload: {e}"))?;
        let upload_ms = t_upload.elapsed().as_secs_f64() * 1000.0;

        let total_ms = t_all.elapsed().as_secs_f64() * 1000.0;
        let line = format!(
            "details: {} models ({} vertices, {} indices), atlas {}x{} bc2 {} mips ({:.1} MB) | {slot_count} slots -> {instance_total} instances in {} cells (density {:.2}, height {:.2}) | parse {parse_ms:.1} ms, atlas+mips {atlas_ms:.1} ms, GPU upload {upload_ms:.1} ms, decompress {decompress_ms:.1} ms, total {total_ms:.1} ms | radius {:.0} m, scale {:.2}",
            stats.models,
            stats.vertices,
            stats.indices,
            stats.atlas_width,
            stats.atlas_height,
            stats.atlas_mips,
            stats.atlas_bytes as f64 / (1024.0 * 1024.0),
            gather.cells.len(),
            opts.density,
            opts.height,
            opts.radius,
            opts.scale,
        );
        println!("{line}");
        log::info!("{line}");
        Ok(Some(Self {
            gather,
            opts,
            model_count,
            instance_total,
            load_ms: total_ms,
            frames: 0,
            update_ms_sum: 0.0,
            peak_instances: 0,
            peak_draws: 0,
            view_stats: Vec::new(),
            view_infos: Vec::new(),
            trample: TrampleField::new(),
        }))
    }

    /// Advances the trample field clock to `time` seconds: decays every
    /// footprint by the frame delta (clamped) and drops the recovered ones.
    /// Call once per frame before [`Self::add_trampler`] /
    /// [`Self::add_actor_trampler`] and [`Self::update`].
    pub fn begin_tramplers(&mut self, time: f32) {
        self.trample.begin(time);
    }

    /// Records one trampler of the player (footprint radius
    /// [`TRAMPLE_RADIUS_PLAYER`]) at its feet position; `cam` is the camera
    /// position used for the XZ distance cull.
    pub fn add_trampler(&mut self, feet: [f32; 3], cam: [f32; 3]) {
        if self.opts.trample {
            self.trample.add(feet, cam, TRAMPLE_RADIUS_PLAYER);
        }
    }

    /// Records one trampler of a decorative NPC / simulated agent (footprint
    /// radius [`TRAMPLE_RADIUS_ACTOR`]) at its feet position.
    pub fn add_actor_trampler(&mut self, feet: [f32; 3], cam: [f32; 3]) {
        if self.opts.trample {
            self.trample.add(feet, cam, TRAMPLE_RADIUS_ACTOR);
        }
    }

    /// Number of live trample footprints (stats / tests).
    pub fn trample_footprints(&self) -> usize {
        self.trample.len()
    }

    /// Re-gathers and uploads the instances of every view for the current
    /// frame. Call after the view cameras are final (next to the world
    /// culler). The wind animation time comes from the renderer clock
    /// (`Renderer::set_time`), so `_time` is only kept for the call-site
    /// symmetry with the other per-frame systems.
    pub fn update(&mut self, renderer: &mut Renderer, _time: f32) -> Result<(), String> {
        let _z = gwe_profiler::zone!("details/update");
        let t0 = Instant::now();
        let primary = renderer.primary_size();
        // Only views due on the coming frame need fresh instances (the
        // renderer skips the others, e.g. RearView every 2nd frame). Copy
        // their cameras first: the renderer is borrowed mutably below.
        self.view_infos.clear();
        for (i, v) in renderer.views().iter().enumerate() {
            if !renderer.view_active(i) {
                continue;
            }
            let (w, h) = v.render_size(primary);
            self.view_infos
                .push((i, v.camera.position.to_array(), w.max(1), h.max(1)));
        }
        self.view_stats.clear();
        let mut peak_i = 0u32;
        let mut peak_d = 0u32;
        for vi in 0..self.view_infos.len() {
            let (index, cam, w, h) = self.view_infos[vi];
            let st = self.gather.gather(cam, w, h, &self.trample);
            renderer
                .set_details_view(index, &self.gather.draws, &self.gather.instances)
                .map_err(|e| format!("details view {index}: {e}"))?;
            self.view_stats.push(ViewDetailStat {
                view: index,
                instances: st.instances,
                draws: st.draws,
                cells: st.cells,
            });
            peak_i = peak_i.max(st.instances);
            peak_d = peak_d.max(st.draws);
        }
        let ms = t0.elapsed().as_secs_f64() * 1000.0;
        if self.frames == 0 {
            use std::mem::size_of;
            let grid = self.gather.cells.capacity() * size_of::<Vec<DetailInstance>>()
                + self.gather.cells.iter().map(|v| v.capacity()).sum::<usize>() * size_of::<DetailInstance>();
            let buckets = self.gather.buckets.capacity() * size_of::<Vec<DetailInstanceGpu>>()
                + self.gather.buckets.iter().map(|v| v.capacity()).sum::<usize>() * size_of::<DetailInstanceGpu>();
            let staging = self.gather.instances.capacity() * size_of::<DetailInstanceGpu>()
                + self.gather.draws.capacity() * size_of::<DetailDraw>();
            println!("memory: grass grid={grid} buckets={buckets} staging={staging} cells={} instances={}",
                self.gather.cells.len(), self.instance_total);
        }
        self.frames += 1;
        self.update_ms_sum += ms;
        self.peak_instances = self.peak_instances.max(peak_i);
        self.peak_draws = self.peak_draws.max(peak_d);
        Ok(())
    }

    /// Applies the tunables that can change without a reload (radius /
    /// scale) to the live gather state. Returns `true` when `density` or
    /// `height` changed — those reshape the decompressed instance grid and
    /// need a restart (`load`).
    pub fn apply_live_options(&mut self, opts: DetailsOptions) -> bool {
        let opts = opts.sanitized();
        let reload = (opts.density - self.opts.density).abs() > 1e-4
            || (opts.height - self.opts.height).abs() > 1e-4;
        self.opts.radius = opts.radius;
        self.opts.scale = opts.scale;
        self.opts.trample = opts.trample;
        if !opts.trample {
            self.trample.clear();
        }
        self.gather.radius = opts.radius;
        self.gather.scale = opts.scale;
        reload
    }

    /// Instances uploaded for the views of the last [`DetailsSystem::update`]
    /// (sum over the due views; `0` before the first update).
    pub fn frame_instances(&self) -> u32 {
        self.view_stats.iter().map(|v| v.instances).sum()
    }

    /// Per-frame debug line (instances / draws / cells per view + update ms).
    /// Per-frame debug line (instances / draws / cells per view, update ms
    /// and live trample footprints).
    pub fn stats_line(&self) -> String {
        let views = self
            .view_stats
            .iter()
            .map(|v| format!("v{}:{} inst/{} draw/{} cells", v.view, v.instances, v.draws, v.cells))
            .collect::<Vec<_>>()
            .join(" ");
        format!(
            "details: {views} | update {:.3} ms | {} footprints",
            if self.frames > 0 {
                self.update_ms_sum / self.frames as f64
            } else {
                0.0
            },
            self.trample.len()
        )
    }

    /// Summary line printed when the run finishes.
    pub fn summary_line(&self) -> String {
        format!(
            "details: {} models, {} instances (level) | radius {:.0} m, scale {:.2} | peak {} instances / {} draws per view | avg update {:.3} ms | load {:.1} ms",
            self.model_count,
            self.instance_total,
            self.opts.radius,
            self.opts.scale,
            self.peak_instances,
            self.peak_draws,
            if self.frames > 0 {
                self.update_ms_sum / self.frames as f64
            } else {
                0.0
            },
            self.load_ms
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gwe_assets_xray::details::{
        DetailModel, DetailSlot, DetailVertex, DETAIL_SLOT_ID_EMPTY, DO_NO_WAVING, SHADER_BLEND,
        TEXTURE_ATLAS,
    };
    /// Empty trample field (no footprints: every gather bend stays `[0, 0]`).
    fn empty_field() -> TrampleField {
        TrampleField::default()
    }

    #[test]
    fn fade_formula_matches_xray() {
        let fade = 30.0f32;
        assert_eq!(detail_fade(0.0, fade), 0.0);
        assert_eq!(detail_fade(1.0, fade), 0.0, "full size inside 1 m");
        let mid = (1.0 + fade * fade) * 0.5;
        assert!((detail_fade(mid, fade) - 0.5).abs() < 1e-6);
        assert_eq!(detail_fade(fade * fade, fade), 1.0);
        assert_eq!(detail_fade(1.0e6, fade), 1.0);
        assert_eq!(detail_fade(f32::NAN, fade), 1.0);
        // Monotonic over the fade range.
        let mut prev = -1.0f32;
        for i in 0..100 {
            let d2 = i as f32 * fade * fade / 100.0;
            let a = detail_fade(d2, fade);
            assert!(a >= prev - 1e-6, "fade must be non-decreasing at {d2}");
            prev = a;
        }
        // A degenerate fade distance never returns a negative factor.
        assert_eq!(detail_fade(0.5, 0.5), 1.0);
    }

    #[test]
    fn visible_scale_culls_by_radius_fade_and_ssa() {
        let fade = 30.0f32;
        let ssa = detail_ssa_discard(1920, 1080);
        assert!((ssa - 5.9e-6).abs() < 1e-7, "r_ssaDISCARD = {ssa}");
        // At 1 m (d² = 1) the fade is zero → full scale.
        assert_eq!(detail_visible_scale(1.0, 1.0, 0.5, fade, ssa), Some(1.0));
        // At half the fade distance: alpha = 0.5 (approx) → halved scale.
        let d2 = 0.5 * (1.0 + fade * fade);
        let s = detail_visible_scale(2.0, d2, 0.5, fade, ssa).expect("visible");
        assert!((s - 1.0).abs() < 1e-4, "faded scale {s}");
        // At the radius the scale is ~0 → culled by the tiny-scale limit.
        assert_eq!(
            detail_visible_scale(1.0, fade * fade, 0.5, fade, ssa),
            None
        );
        assert_eq!(
            detail_visible_scale(1.0, (fade + 1.0) * (fade + 1.0), 0.5, fade, ssa),
            None,
            "outside the radius"
        );
        // Near the fade tail the scale drops below MIN_VISIBLE_SCALE.
        let near = (fade - 0.5) * (fade - 0.5);
        assert_eq!(detail_visible_scale(1.0, near, 0.5, fade, ssa), None);

        // SSA discard (radius 60 m so the radius itself does not cull): a
        // small model far away is dropped, a big one stays.
        let fade = 60.0f32;
        let far = 40.0f32 * 40.0;
        let small = detail_visible_scale(0.5, far, 0.05, fade, ssa);
        assert_eq!(small, None, "small model at 40 m must be SSA-culled");
        let big = detail_visible_scale(0.5, far, 0.85, fade, ssa);
        assert!(big.is_some(), "large model at 40 m must stay visible");
        // X-Ray limit `dist <= 411 * scale * R` for R = 0.1, scale 1: the
        // 41 m ballpark (a 30 m radius cuts first here).
        assert!(detail_visible_scale(1.0, 30.0 * 30.0, 0.1, 60.0, ssa).is_some());
        assert_eq!(detail_visible_scale(1.0, 60.0 * 60.0, 0.1, 60.0, ssa), None);
        // Degenerate inputs never produce an instance.
        assert_eq!(detail_visible_scale(0.0, 4.0, 0.5, fade, ssa), None);
        assert_eq!(detail_visible_scale(f32::NAN, 4.0, 0.5, fade, ssa), None);
        assert_eq!(detail_visible_scale(1.0, 4.0, 0.0, fade, ssa), None);
        assert_eq!(detail_visible_scale(1.0, f32::NAN, 0.5, fade, ssa), None);
    }

    /// Tiny synthetic level: one model, a 2x2-slot grid (4x4 m), slot (0,0)
    /// fully populated by sub-detail 0 (25 points at density 0.6).
    fn synthetic_file() -> DetailsFile {
        let mut slot = DetailSlot {
            ids: [0, DETAIL_SLOT_ID_EMPTY, DETAIL_SLOT_ID_EMPTY, DETAIL_SLOT_ID_EMPTY],
            y_base_raw: 1000, // y = 0.0 m
            y_height_raw: 10,
            c_dir: 15,
            c_hemi: 15,
            alpha: [[15, 15, 15, 15], [0; 4], [0; 4], [0; 4]],
            ..Default::default()
        };
        // All four palette corners of sub 0 at weight 15 (0xF nibbles).
        slot.palette = [0xFFFF, 0, 0, 0];
        DetailsFile {
            header: DetailsHeader {
                version: 3,
                obj_count: 1,
                offs_x: 0,
                offs_z: 0,
                size_x: 2,
                size_z: 2,
            },
            models: vec![DetailModel {
                shader: SHADER_BLEND.to_string(),
                texture: TEXTURE_ATLAS.to_string(),
                flags: 0,
                min_scale: 1.0,
                max_scale: 1.0,
                vertices: vec![
                    gwe_assets_xray::details::DetailVertex {
                        pos: [0.0, 0.0, 0.0],
                        uv: [0.0, 1.0],
                    },
                    gwe_assets_xray::details::DetailVertex {
                        pos: [0.0, 1.0, 0.0],
                        uv: [0.0, 0.0],
                    },
                    gwe_assets_xray::details::DetailVertex {
                        pos: [0.0, 0.0, 1.0],
                        uv: [1.0, 1.0],
                    },
                ],
                indices: vec![0, 1, 2],
                bb_min: [0.0, 0.0, 0.0],
                bb_max: [0.0, 1.0, 1.0],
                radius: 0.6,
            }],
            slots: vec![slot, DetailSlot::default(), DetailSlot::default(), DetailSlot::default()],
            warnings: Vec::new(),
        }
    }

    #[test]
    fn cancelled_details_do_not_publish_and_retry_is_independent() {
        let file = synthetic_file();
        let gather = |stop| DetailsGather::decompress(
            &file, DecompressOptions::new(0.6, 1.0), 30.0, 1.0,
            &WaterField::default(), &DetailsLimits::DEFAULT, stop,
        );
        let cancel = crate::startup::Cancel::default();
        cancel.cancel();
        assert_eq!(gather(&cancel).err().unwrap(), "load cancelled");
        assert_eq!(gather(&crate::startup::Cancel::default()).unwrap().1, 25);
    }

    #[test]
    fn gather_buckets_by_model_fades_and_is_deterministic() {
        let file = synthetic_file();
        let opts = DecompressOptions::new(0.6, 1.0);
        // Density 0.6 → d_size 4 → (4+1)² = 25 points in the one used slot.
        let (mut gather, total) =
            DetailsGather::from_file(&file, opts, 30.0, 1.0, &WaterField::default())
                .expect("details gather");
        assert_eq!(total, 25);
        assert_eq!(gather.instance_total(), 25);
        assert_eq!(gather.header.cell_count_x(), 1);
        assert_eq!(gather.header.cell_count_z(), 1);
        assert_eq!(gather.model_radius, vec![0.6]);

        // Camera above the slot: all 25 points are within 3 m.
        let st = gather.gather([1.0, 0.5, 1.0], 1920, 1080, &empty_field());
        assert_eq!(st.instances, 25);
        assert_eq!(st.draws, 1);
        assert_eq!(st.cells, 1);
        assert_eq!(gather.draws.len(), 1);
        assert_eq!(gather.draws[0].model, 0);
        assert_eq!(gather.draws[0].first_instance, 0);
        assert_eq!(gather.draws[0].instance_count, 25);
        assert_eq!(gather.instances.len(), 25);
        for inst_gpu in &gather.instances {
            assert!((inst_gpu.wave - 1.0).abs() < 1e-6 || (inst_gpu.wave - 2.0).abs() < 1e-6);
            assert!((inst_gpu.hemi - 1.0).abs() < 1e-6);
            assert!((inst_gpu.sun - 1.0).abs() < 1e-6);
            assert!((inst_gpu.pos[1]).abs() < 1e-6, "y_base = 0");
            // Near the camera (d² ~ 1.25) the fade is tiny: scale ≈ base.
            assert!(inst_gpu.scale > 0.3 && inst_gpu.scale < 1.0);
        }
        // Deterministic: a second gather yields the same instance stream.
        let first: Vec<DetailInstanceGpu> = gather.instances.clone();
        let first_draws: Vec<DetailDraw> = gather.draws.clone();
        let st2 = gather.gather([1.0, 0.5, 1.0], 1920, 1080, &empty_field());
        assert_eq!(st2, st);
        assert_eq!(gather.instances, first);
        assert_eq!(gather.draws, first_draws);

        // Fade: at 25 m the scale shrinks well below the base scale while the
        // bright corner points stay visible; the SSA / tiny culls drop the
        // rest. Compare against the same gather at 25 m: fewer or faded.
        let far = gather.gather([1.0 + 25.0, 0.5, 1.0], 1920, 1080, &empty_field());
        assert!(far.instances > 0 && far.instances <= 25);
        assert!(far.instances > 0, "instances at 25 m must stay visible");
        for gpu in &gather.instances {
            assert!(gpu.scale < first[0].scale);
        }

        // Camera far outside the grid / radius: nothing to draw.
        let empty = gather.gather([100.0, 0.0, 100.0], 1920, 1080, &empty_field());
        assert_eq!((empty.instances, empty.draws, empty.cells), (0, 0, 0));
        assert!(gather.instances.is_empty() && gather.draws.is_empty());

        // A tiny radius (5 m) with the camera 30 m away culls everything.
        gather.radius = 5.0;
        let out = gather.gather([31.0, 0.5, 1.0], 1920, 1080, &empty_field());
        assert_eq!((out.instances, out.draws, out.cells), (0, 0, 0));

        // Two models bucket into two draws in model order; `scale` multiplies.
        let mut two = synthetic_file();
        let mut m1 = two.models[0].clone();
        m1.flags = DO_NO_WAVING;
        m1.radius = 0.9;
        two.models.push(m1);
        let mut slot = two.slots[0];
        slot.ids = [0, 1, DETAIL_SLOT_ID_EMPTY, DETAIL_SLOT_ID_EMPTY];
        slot.alpha[1] = [15, 15, 15, 15];
        slot.palette[1] = 0xFFFF;
        two.slots[0] = slot;
        let (mut g2, total2) =
            DetailsGather::from_file(&two, opts, 30.0, 2.0, &WaterField::default())
                .expect("details gather");
        assert_eq!(total2, 25, "one detail per sample point (selected sub-id)");
        let st3 = g2.gather([1.0, 0.5, 1.0], 1920, 1080, &empty_field());
        assert_eq!(st3.draws, 2, "one draw per model");
        assert_eq!(g2.draws[0].model, 0);
        assert_eq!(g2.draws[1].model, 1);
        assert_eq!(g2.draws[0].first_instance, 0);
        assert_eq!(
            g2.draws[1].first_instance,
            g2.draws[0].instance_count,
            "draws partition the instance stream"
        );
        assert_eq!(
            g2.draws[0].instance_count + g2.draws[1].instance_count,
            st3.instances
        );
        // `scale = 2.0` doubles the faded scale of the same instance.
        let s0 = g2.instances.iter().map(|i| i.scale).fold(0.0f32, f32::max);
        assert!(s0 > 1.0 && s0 <= 2.0, "scaled instance {s0}");
    }

    #[test]
    fn gather_applies_trample_bend_inside_a_footprint_only() {
        let file = synthetic_file();
        let opts = DecompressOptions::new(0.6, 1.0);
        let (mut gather, _) =
            DetailsGather::from_file(&file, opts, 30.0, 1.0, &WaterField::default())
                .expect("details gather");
        let empty = TrampleField::default();
        gather.gather([1.0, 0.5, 1.0], 1920, 1080, &empty);
        assert_eq!(gather.instances.len(), 25);
        assert!(
            gather.instances.iter().all(|i| i.bend == [0.0, 0.0]),
            "no tramplers: every bend stays zero"
        );
        // A footprint right under the first visible instance: its bend is
        // full along +X (on-footprint fallback direction), while instances
        // farther than the radius stay upright.
        let target = gather.instances[0];
        let mut field = TrampleField::new();
        field.begin(0.0);
        field.add(target.pos, [0.0, 1.7, 0.0], 0.3);
        gather.gather([1.0, 0.5, 1.0], 1920, 1080, &field);
        assert_eq!(gather.instances.len(), 25);
        let near = &gather.instances[0];
        assert_eq!(near.pos, target.pos, "same instance order");
        assert_eq!(near.bend, [1.0, 0.0], "full press under the footprint");
        let upright = gather
            .instances
            .iter()
            .filter(|i| i.bend == [0.0, 0.0])
            .count();
        assert!(upright > 0, "instances outside the footprint stay upright");
        assert!(
            gather
                .instances
                .iter()
                .all(|i| i.bend.iter().all(|c| c.is_finite())),
            "bend finite"
        );
        // A footprint outside the camera cull distance is ignored by `add`.
        let mut far = TrampleField::new();
        far.begin(0.0);
        far.add([target.pos[0], 0.0, target.pos[2]], [100.0, 0.0, 0.0], 0.3);
        gather.gather([1.0, 0.5, 1.0], 1920, 1080, &far);
        assert!(gather.instances.iter().all(|i| i.bend == [0.0, 0.0]));
    }

    #[test]
    fn cell_trample_matches_all_tracks_across_boundaries_and_decay() {
        let (mut gather, _) = DetailsGather::from_file(
            &synthetic_file(),
            DecompressOptions::new(0.6, 1.0),
            30.0,
            1.0,
            &WaterField::default(),
        )
        .unwrap();
        let cam = [1.0, 0.5, 1.0];
        let mut field = TrampleField::new();
        // Force a jittered root just outside the cell, with overlapping
        // tracks from both sides of the boundary and one distant crowd.
        gather.cells[0][0].pos_x = -0.5;
        let z = gather.cells[0][0].pos_z;
        for x in [-0.85, -0.6, 0.05, 0.4, 27.0, 28.0] {
            field.add([x, 0.0, z], cam, 0.7);
        }
        for tick in 0..=30 {
            field.begin(tick as f32 * 0.1);
            gather.gather(cam, 1920, 1080, &field);
            assert_eq!(gather.instances.len(), 25);
            for i in &gather.instances {
                assert_eq!(i.bend, field.bend_at(i.pos));
            }
            if tick == 0 {
                assert_eq!(gather.cell_trample.len(), 4);
                assert!(gather.instances.iter().any(|i| i.bend != [0.0, 0.0]));
            }
        }
        assert!(field.is_empty());
    }

    #[test]
    fn options_sanitize_clamps_ranges() {
        let d = DetailsOptions::default().sanitized();
        assert_eq!((d.radius, d.scale, d.height), (30.0, 1.0, 1.0));
        assert!((d.density - 0.6).abs() < 1e-6);
        let hi = DetailsOptions {
            radius: 999.0,
            density: 5.0,
            scale: 100.0,
            height: 99.0,
            ..DetailsOptions::default()
        }
        .sanitized();
        assert_eq!((hi.radius, hi.scale, hi.height), (60.0, 4.0, 16.0));
        assert!((hi.density - 0.99).abs() < 1e-6);
        let lo = DetailsOptions {
            radius: -3.0,
            density: 0.0,
            scale: 0.0,
            height: 0.001,
            ..DetailsOptions::default()
        }
        .sanitized();
        assert_eq!((lo.radius, lo.scale, lo.height), (5.0, 0.2, 0.01));
        assert!((lo.density - 0.1).abs() < 1e-6);
        let nan = DetailsOptions {
            radius: f32::NAN,
            density: f32::NAN,
            scale: f32::INFINITY,
            height: f32::NAN,
            trample: false,
        }
        .sanitized();
        assert_eq!((nan.radius, nan.scale, nan.height), (30.0, 1.0, 1.0));
        assert!((nan.density - 0.6).abs() < 1e-6);
        assert!(d.trample && !nan.trample);
    }

    #[test]
    fn real_factory_atlas_decodes_with_generated_mips() {
        // Real game data root first (writable working root), then the repo
        // mirror; skip with a message when neither has the factory atlas.
        let roots = [
            r"D:\Games\GlobalWarRust",
            r"C:\Games\stalker\GW\GlobalWar",
        ];
        let Some(root) = roots
            .iter()
            .find(|r| Path::new(r).join("gamedata/levels/factory/build_details.dds").is_file())
        else {
            eprintln!(
                "skip real_factory_atlas_decodes_with_generated_mips: no factory build_details.dds under D:\\Games\\GlobalWarRust or the repo GlobalWar"
            );
            return;
        };
        let asset_root = AssetRoot::open(root).expect("asset root");
        let tex = crate::level::load_world_texture(&asset_root, "levels/factory/build_details.dds")
            .expect("decode build_details.dds");
        assert_eq!((tex.width, tex.height), (1024, 1024));
        assert_eq!(
            tex.format,
            gwe_render::WorldTextureFormat::Bc2,
            "factory atlas is DXT3/BC2"
        );
        assert_eq!(
            tex.mips,
            gwe_render::WorldTexture::full_mip_count(1024, 1024),
            "no-mip BC file must get the full generated chain"
        );
        assert!(tex.is_valid(), "payload size matches the mip chain");
        assert_eq!(tex.data.len(), tex.expected_bytes());
        // Base level is the file's 1 MB BC2 payload; generated levels follow.
        assert_eq!(tex.mip(0).map(|(w, h, r)| (w, h, r.len())), Some((1024, 1024, 1_048_576)));
        assert!(tex.mip(1).is_some() && tex.mip(tex.mips - 1).is_some());
        assert!(tex.data.len() > 1_300_000, "mip chain adds ~33% payload");
    }

    /// Synthetic water quad `[x0, x1] x [z0, z1]` at height `y` as an
    /// alpha-blended `effects\water` batch (two triangles, 6 indices).
    fn synthetic_water(y: f32, x0: f32, x1: f32, z0: f32, z1: f32) -> WaterField {
        use gwe_render::{MaterialBatch, WorldBlendMode, WorldMesh, WORLD_VERTEX_FLOATS};
        let mut vertices: Vec<f32> = Vec::new();
        for p in [[x0, y, z0], [x1, y, z0], [x1, y, z1], [x0, y, z1]] {
            vertices.extend_from_slice(&[p[0], p[1], p[2], 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0]);
        }
        assert_eq!(vertices.len(), 4 * WORLD_VERTEX_FLOATS);
        let mesh = WorldMesh {
            vertices,
            indices: vec![0, 1, 2, 0, 2, 3],
        };
        let mut batch = MaterialBatch::default();
        batch.water = true;
        batch.blend = WorldBlendMode::AlphaBlend;
        batch.index_start = 0;
        batch.index_count = 6;
        let water = WaterField::from_level(&mesh, std::slice::from_ref(&batch));
        assert!(!water.is_empty(), "synthetic water quad must rasterize");
        water
    }

    #[test]
    fn gather_culls_detail_bases_under_the_water_surface() {
        let file = synthetic_file();
        let opts = DecompressOptions::new(0.6, 1.0);
        let no_trample = TrampleField::default();
        // Empty water field: every decompressed instance is kept.
        let (mut gather, _) =
            DetailsGather::from_file(&file, opts, 30.0, 1.0, &WaterField::default())
                .expect("details gather");
        gather.gather([1.0, 0.5, 1.0], 1920, 1080, &no_trample);
        assert_eq!(gather.instances.len(), 25, "no water: all instances kept");
        let plain: Vec<[f32; 3]> = gather.instances.iter().map(|i| i.pos).collect();
        assert!(plain.iter().all(|p| p[1] == 0.0), "detail base y = 0");

        // Pond surface 1 m above the grass base over x in [1, 3],
        // z in [-1, 3]: instances rooted under the pond go, land stays.
        let water = synthetic_water(1.0, 1.0, 3.0, -1.0, 3.0);
        let dropped = plain
            .iter()
            .filter(|p| water.is_below_surface(**p, WATER_DETAIL_MARGIN))
            .count();
        assert!(dropped > 0, "some instances are under the pond");
        assert!(dropped < plain.len(), "some instances stay on land");
        let (mut wg, raw) = DetailsGather::from_file(&file, opts, 30.0, 1.0, &water)
            .expect("details gather");
        assert_eq!(raw, plain.len());
        assert_eq!(wg.cells.iter().map(Vec::len).sum::<usize>(), raw - dropped);
        let st = wg.gather([1.0, 0.5, 1.0], 1920, 1080, &no_trample);
        assert_eq!(wg.instances.len(), plain.len() - dropped);
        assert_eq!(st.instances as usize, wg.instances.len());
        for inst in &wg.instances {
            assert!(plain.contains(&inst.pos), "only existing instances kept");
            assert!(
                !water.is_below_surface(inst.pos, WATER_DETAIL_MARGIN),
                "kept instance {} is under water",
                inst.pos[0]
            );
        }
        for p in &plain {
            if !wg.instances.iter().any(|i| i.pos == *p) {
                assert!(
                    water.is_below_surface(*p, WATER_DETAIL_MARGIN),
                    "dropped base {p:?} must be under the water surface"
                );
            }
        }

        // Water below the grass base (surface -1 m, base 0 m): nothing is
        // below it, all 25 instances stay.
        let below = synthetic_water(-1.0, -1.0, 4.0, -1.0, 4.0);
        let (mut bg, _) =
            DetailsGather::from_file(&file, opts, 30.0, 1.0, &below).expect("details gather");
        bg.gather([1.0, 0.5, 1.0], 1920, 1080, &no_trample);
        assert_eq!(bg.instances.len(), 25, "base above the surface is kept");

        // Water elsewhere (no detail instance above its XZ): nothing culled.
        let elsewhere = synthetic_water(1.0, 20.0, 24.0, 20.0, 24.0);
        let (mut eg, _) =
            DetailsGather::from_file(&file, opts, 30.0, 1.0, &elsewhere).expect("details gather");
        eg.gather([1.0, 0.5, 1.0], 1920, 1080, &no_trample);
        assert_eq!(eg.instances.len(), 25, "dry area keeps every instance");
    }

    // -- T1: zero-axis / oversized grids in the loader ------------------------

    #[test]
    fn gather_zero_axis_grids_are_empty_without_allocating() {
        let opts = DecompressOptions::new(0.6, 1.0);
        for (sx, sz) in [(0u32, u32::MAX), (u32::MAX, 0u32), (0, 0)] {
            // Header built directly (bypassing the parser normalisation): the
            // loader must still treat any zero side as an empty grid. Before
            // T1 `(0, u32::MAX)` was raised per axis to 1 × 1 073 741 824
            // cells (~24 GiB of `Vec` headers on x64); now: 0 cells, 0 bytes.
            let mut file = synthetic_file();
            file.header.size_x = sx;
            file.header.size_z = sz;
            let (mut gather, total) =
                DetailsGather::from_file(&file, opts, 30.0, 1.0, &WaterField::default())
                    .unwrap_or_else(|e| panic!("{sx}x{sz}: {e}"));
            assert_eq!(total, 0, "{sx}x{sz}");
            assert_eq!(gather.cells.len(), 0, "{sx}x{sz}");
            assert_eq!(gather.cells.capacity(), 0, "{sx}x{sz}");
            assert_eq!(gather.instance_total(), 0, "{sx}x{sz}");
            let st = gather.gather([0.0, 0.0, 0.0], 1920, 1080, &empty_field());
            assert_eq!((st.instances, st.draws, st.cells), (0, 0, 0), "{sx}x{sz}");

            // Even with slot records present, a zero side means no cells and
            // no loop over the declared (unbounded) extent.
            let mut file = synthetic_file();
            file.header.size_x = sx;
            file.header.size_z = sz;
            let (gather, total) =
                DetailsGather::from_file(&file, opts, 30.0, 1.0, &WaterField::default())
                    .expect("zero-side grid with slots present");
            assert_eq!(total, 0, "{sx}x{sz} slots ignored");
            assert_eq!(gather.cells.len(), 0, "{sx}x{sz}");
        }

        // A rectangular grid keeps its 2 × 1 cells (ceil(7/4) × ceil(3/4)).
        let mut rect = synthetic_file();
        rect.header.size_x = 7;
        rect.header.size_z = 3;
        rect.slots = vec![DetailSlot::default(); 21];
        let (gather, total) =
            DetailsGather::from_file(&rect, opts, 30.0, 1.0, &WaterField::default())
                .expect("rectangular grid");
        assert_eq!(total, 0, "all-default (empty) slots");
        assert_eq!(gather.cells.len(), 2);
        assert_eq!(gather.cells.len(), gather.header.cell_count_x() as usize);
    }

    #[test]
    fn gather_refuses_over_limit_grids_and_instances_before_allocating() {
        let opts = DecompressOptions::new(0.6, 1.0);

        // 4097 × 4097: 1 050 625 cells > 1 048 576 and 16 785 409 slots >
        // 4 194 304 — refused before any allocation, no huge request is made.
        let mut huge = synthetic_file();
        huge.header.size_x = 4097;
        huge.header.size_z = 4097;
        huge.slots.clear();
        let err = DetailsGather::from_file(&huge, opts, 30.0, 1.0, &WaterField::default())
            .err()
            .expect("oversized grid refused");
        assert!(err.contains("max_cells"), "{err}");

        // 4096 × 4096: cells fit exactly (1 048 576) but slots do not
        // (16 777 216 > 4 194 304).
        huge.header.size_x = 4096;
        huge.header.size_z = 4096;
        let err = DetailsGather::from_file(&huge, opts, 30.0, 1.0, &WaterField::default())
            .err()
            .expect("oversized slot grid refused");
        assert!(err.contains("max_grid_slots"), "{err}");

        // Small artificial budgets refuse the synthetic 2 × 2 grid/file before
        // any allocation or decompression loop.
        let file = synthetic_file();
        let limits = DetailsLimits {
            max_cells: 0,
            ..DetailsLimits::DEFAULT
        };
        let err = DetailsGather::from_file_with_limits(
            &file,
            opts,
            30.0,
            1.0,
            &WaterField::default(),
            &limits,
        )
        .err()
        .expect("cell budget refused");
        assert!(err.contains("max_cells"), "{err}");

        let limits = DetailsLimits {
            max_grid_slots: 3,
            ..DetailsLimits::DEFAULT
        };
        let err = DetailsGather::from_file_with_limits(
            &file,
            opts,
            30.0,
            1.0,
            &WaterField::default(),
            &limits,
        )
        .err()
        .expect("slot budget refused");
        assert!(err.contains("max_grid_slots"), "{err}");

        let limits = DetailsLimits {
            max_models: 0,
            ..DetailsLimits::DEFAULT
        };
        let err = DetailsGather::from_file_with_limits(
            &file,
            opts,
            30.0,
            1.0,
            &WaterField::default(),
            &limits,
        )
        .err()
        .expect("model budget refused");
        assert!(err.contains("max_models"), "{err}");

        // Decompression result budget: the first used slot yields 25 points
        // against a budget of 10 -> explicit refusal, no partial result.
        let limits = DetailsLimits {
            max_instances: 10,
            ..DetailsLimits::DEFAULT
        };
        let err = DetailsGather::from_file_with_limits(
            &file,
            opts,
            30.0,
            1.0,
            &WaterField::default(),
            &limits,
        )
        .err()
        .expect("instance budget refused");
        assert!(err.contains("max_instances"), "{err}");
        // Exactly at the budget (25) is accepted.
        let limits = DetailsLimits {
            max_instances: 25,
            ..DetailsLimits::DEFAULT
        };
        let (gather, total) = DetailsGather::from_file_with_limits(
            &file,
            opts,
            30.0,
            1.0,
            &WaterField::default(),
            &limits,
        )
        .expect("exact instance budget accepted");
        assert_eq!(total, 25);
        assert_eq!(gather.instance_total(), 25);
    }

    // -- T2: geometry validated before the merge -----------------------------

    fn tri_model_at(x: f32, indices: Vec<u16>) -> DetailModel {
        DetailModel {
            shader: SHADER_BLEND.to_string(),
            texture: TEXTURE_ATLAS.to_string(),
            flags: 0,
            min_scale: 0.5,
            max_scale: 2.0,
            vertices: vec![
                DetailVertex {
                    pos: [x, 0.0, 0.0],
                    uv: [0.0, 1.0],
                },
                DetailVertex {
                    pos: [x + 1.0, 0.0, 0.0],
                    uv: [1.0, 1.0],
                },
                DetailVertex {
                    pos: [x, 1.0, 0.0],
                    uv: [0.0, 0.0],
                },
            ],
            indices,
            bb_min: [x, 0.0, 0.0],
            bb_max: [x + 1.0, 1.0, 0.0],
            radius: 0.5,
        }
    }

    fn quad_model_at(x: f32) -> DetailModel {
        DetailModel {
            shader: SHADER_BLEND.to_string(),
            texture: TEXTURE_ATLAS.to_string(),
            flags: 0,
            min_scale: 0.25,
            max_scale: 2.0,
            vertices: vec![
                DetailVertex {
                    pos: [x - 0.5, 0.0, -0.5],
                    uv: [0.0, 1.0],
                },
                DetailVertex {
                    pos: [x + 0.5, 0.0, -0.5],
                    uv: [1.0, 1.0],
                },
                DetailVertex {
                    pos: [x + 0.5, 1.0, 0.5],
                    uv: [1.0, 0.0],
                },
                DetailVertex {
                    pos: [x - 0.5, 1.0, 0.5],
                    uv: [0.0, 0.0],
                },
            ],
            indices: vec![0, 1, 2, 0, 2, 3],
            bb_min: [x - 0.5, 0.0, -0.5],
            bb_max: [x + 0.5, 1.0, 0.5],
            radius: 0.75,
        }
    }

    #[test]
    fn build_detail_mesh_rejects_indices_past_the_model_vertex_count() {
        // Model 0: 3 vertices at x = 0..1, index 3 == nv (would address model
        // 1's first vertex at x = 300 after the merge). Model 1: quad 300 m
        // away with valid geometry, so any cross-model bleed would be obvious.
        let bad = tri_model_at(0.0, vec![0, 1, 3]);
        let good = quad_model_at(300.0);
        let err = build_detail_mesh(&[bad.clone(), good.clone()])
            .err()
            .expect("cross-model index must be refused");
        assert!(err.contains("detail model 0"), "{err}");
        assert!(err.contains("referencing missing vertices"), "{err}");
        assert!(err.contains("index 3 >= 3 vertices"), "{err}");
        // The rejection happens before the merge: no partial mesh leaks out.
        // Other corrupt variants are caught by the same per-model gate.
        for (label, model, fragment) in [
            (
                "index 0xFFFF",
                tri_model_at(0.0, vec![0, 1, 0xFFFF]),
                "referencing missing vertices",
            ),
            (
                "not a multiple of 3",
                tri_model_at(0.0, vec![0, 1, 2, 0]),
                "not a multiple of 3",
            ),
            ("no triangles", tri_model_at(0.0, vec![]), "no triangles"),
        ] {
            let err = build_detail_mesh(std::slice::from_ref(&model))
                .err()
                .unwrap_or_else(|| panic!("{label}: expected refusal"));
            assert!(err.contains("detail model 0"), "{label}: {err}");
            assert!(err.contains(fragment), "{label}: {err}");
        }
        // Non-finite vertex and non-finite scale.
        let mut nan_vertex = tri_model_at(0.0, vec![0, 1, 2]);
        nan_vertex.vertices[1].pos[0] = f32::NAN;
        let err = build_detail_mesh(&[nan_vertex]).err().expect("NaN vertex");
        assert!(err.contains("non-finite vertex 1"), "{err}");
        let mut nan_scale = tri_model_at(0.0, vec![0, 1, 2]);
        nan_scale.max_scale = f32::INFINITY;
        let err = build_detail_mesh(&[nan_scale]).err().expect("inf scale");
        assert!(err.contains("non-finite scale"), "{err}");

        // The same models with a valid local index list merge cleanly: model 1
        // starts at base vertex 3, its indices stay local (not rebased), and
        // the vertex positions stay hundreds of metres apart.
        let fixed = tri_model_at(0.0, vec![0, 1, 2]);
        let mesh = build_detail_mesh(&[fixed.clone(), good.clone()]).expect("valid mesh");
        assert_eq!(mesh.vertex_count(), 3 + 4);
        assert_eq!(mesh.vertices.len(), 7 * 5);
        assert_eq!(mesh.models.len(), 2);
        assert_eq!(
            (
                mesh.models[0].base_vertex,
                mesh.models[0].index_start,
                mesh.models[0].index_count
            ),
            (0, 0, 3)
        );
        assert_eq!(
            (
                mesh.models[1].base_vertex,
                mesh.models[1].index_start,
                mesh.models[1].index_count
            ),
            (3, 3, 6)
        );
        assert_eq!(mesh.indices, vec![0, 1, 2, 0, 1, 2, 0, 2, 3]);
        for (mi, m) in mesh.models.iter().enumerate() {
            let base = m.base_vertex as usize;
            let start = m.index_start as usize;
            let end = start + m.index_count as usize;
            let local_nv = if mi == 0 { 3 } else { 4 };
            for &idx in &mesh.indices[start..end] {
                assert!(
                    (idx as usize) < local_nv,
                    "model {mi} index {idx} stays inside its own {local_nv} vertices"
                );
                assert!(base + (idx as usize) < mesh.vertex_count());
            }
        }
        // Vertex 3 (model 1's first vertex) is at x = 299.5, not near model 0;
        // vertex 0..2 are at x = 0..1.
        assert_eq!(mesh.vertices[0 * 5], 0.0);
        assert_eq!(mesh.vertices[1 * 5], 1.0);
        assert_eq!(mesh.vertices[3 * 5], 299.5);
        assert_eq!(mesh.vertices[4 * 5], 300.5);

        // Models in the opposite order: each keeps its own base vertex.
        let mesh = build_detail_mesh(&[good, fixed]).expect("valid mesh reversed");
        assert_eq!(mesh.models[0].base_vertex, 0);
        assert_eq!(mesh.models[1].base_vertex, 4);
        assert_eq!(mesh.indices, vec![0, 1, 2, 0, 2, 3, 0, 1, 2]);
        assert_eq!(mesh.vertices[0], 299.5);
        assert_eq!(mesh.vertices[4 * 5], 0.0);
    }
}
