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
    decompress_slot, DecompressOptions, DetailInstance, DetailsFile, DetailsHeader,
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
}

impl Default for DetailsOptions {
    fn default() -> Self {
        Self {
            radius: DEFAULT_RADIUS,
            density: gwe_assets_xray::details::DEFAULT_DETAIL_DENSITY,
            scale: DEFAULT_SCALE,
            height: DEFAULT_HEIGHT,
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
    /// Level water surface field: instances whose base lies under it are
    /// culled in [`Self::gather`] (empty field = no water culling).
    pub water: WaterField,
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
    /// field: detail bases rooted under the water surface are skipped in
    /// [`Self::gather`] (pass `WaterField::default()` to disable). Returns
    /// the gather state and the total instance count.
    pub fn from_file(
        file: &DetailsFile,
        opts: DecompressOptions,
        radius: f32,
        scale: f32,
        water: WaterField,
    ) -> (Self, usize) {
        let header = file.header;
        let cells_x = header.cell_count_x().max(1);
        let cells_z = header.cell_count_z().max(1);
        let mut cells: Vec<Vec<DetailInstance>> = vec![Vec::new(); (cells_x * cells_z) as usize];
        let mut total = 0usize;
        for sz in 0..header.size_z {
            for sx in 0..header.size_x {
                let Some(slot) = file.slot_at(sx, sz) else {
                    continue;
                };
                if slot.is_empty() {
                    continue;
                }
                let (cx, cz) = header.cell_of_slot(sx, sz);
                let cell = &mut cells[(cz * cells_x + cx) as usize];
                let before = cell.len();
                decompress_slot(&header, sx, sz, slot, &file.models, opts, cell);
                total += cell.len() - before;
            }
        }
        let model_radius: Vec<f32> = file
            .models
            .iter()
            .map(|m| if m.radius.is_finite() && m.radius > 0.0 { m.radius } else { 0.05 })
            .collect();
        let buckets = vec![Vec::new(); model_radius.len()];
        (
            Self {
                water,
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
        )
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
        if cells_x == 0 || cells_z == 0 || self.buckets.is_empty() {
            return stats;
        }
        let fade = self.radius;
        let fade2 = fade * fade;
        let ssa_discard = detail_ssa_discard(width, height);
        // Underwater detail culling: no lookups for an empty water field.
        let water = &self.water;
        let cull_water = !water.is_empty();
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
                let cell_idx = (cz as u32 * cells_x + cx as u32) as usize;
                let Some(cell) = self.cells.get(cell_idx) else {
                    continue;
                };
                if cell.is_empty() {
                    continue;
                }
                stats.cells += 1;
                stats.candidates += cell.len() as u32;
                for inst in cell {
                    // Underwater detail bases (grass blades poking through
                    // the water surface as dark lines).
                    if cull_water
                        && water.is_below_surface(
                            [inst.pos_x, inst.pos_y, inst.pos_z],
                            WATER_DETAIL_MARGIN,
                        )
                    {
                        continue;
                    }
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
                        bend: trample.bend_at(inst.pos_x, inst.pos_z),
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
    ) -> Result<Option<Self>, String> {
        let opts = opts.sanitized();
        let t_all = Instant::now();
        let level_dir = format!("levels/{level}");
        let asset_root = AssetRoot::open(root).map_err(|e| format!("asset root: {e}"))?;
        // `level.details`: the asset root, then `<root>/levels/<level>/` and
        // `<root>/gamedata/levels/<level>/` as plain filesystem fallbacks.
        let details_virtual = format!("{level_dir}/level.details");
        let bytes = match asset_root.read(&details_virtual) {
            Ok(b) => b,
            Err(e) => {
                let candidates = [
                    Path::new(root).join(&details_virtual),
                    Path::new(root).join("gamedata").join(&details_virtual),
                ];
                let found = candidates.iter().find_map(|p| std::fs::read(p).ok());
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

        // --- static model geometry -------------------------------------------
        let mut mesh = DetailMesh::default();
        for m in &file.models {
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

        // --- atlas (`levels/<level>/build_details.dds`) ----------------------
        let t_atlas = Instant::now();
        let atlas_path = format!("{level_dir}/build_details.dds");
        let atlas = match crate::level::load_world_texture(&asset_root, &atlas_path) {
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
        let t_upload = Instant::now();
        let stats = renderer
            .set_details(&mesh, &atlas)
            .map_err(|e| format!("details upload: {e}"))?;
        let upload_ms = t_upload.elapsed().as_secs_f64() * 1000.0;

        // --- instance decompression into per-cell buckets ---------------------
        let t_decomp = Instant::now();
        let d_opts = DecompressOptions::new(opts.density, opts.height);
        let (gather, instance_total) = DetailsGather::from_file(
            &file,
            d_opts,
            opts.radius,
            opts.scale,
            water.clone(),
        );
        let decompress_ms = t_decomp.elapsed().as_secs_f64() * 1000.0;
        let model_count = file.models.len();
        let slot_count = file.slots.len();
        drop(file);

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
        self.trample.add(feet, cam, TRAMPLE_RADIUS_PLAYER);
    }

    /// Records one trampler of a decorative NPC / simulated agent (footprint
    /// radius [`TRAMPLE_RADIUS_ACTOR`]) at its feet position.
    pub fn add_actor_trampler(&mut self, feet: [f32; 3], cam: [f32; 3]) {
        self.trample.add(feet, cam, TRAMPLE_RADIUS_ACTOR);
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
        let t0 = Instant::now();
        let primary = renderer.primary_size();
        // Only views due on the coming frame need fresh instances (the
        // renderer skips the others, e.g. RearView every 2nd frame). Copy
        // their cameras first: the renderer is borrowed mutably below.
        let next_frame = renderer.frame_index();
        self.view_infos.clear();
        for (i, v) in renderer.views().iter().enumerate() {
            if !v.is_due(next_frame) {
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
        DetailModel, DetailSlot, DETAIL_SLOT_ID_EMPTY, DO_NO_WAVING, SHADER_BLEND, TEXTURE_ATLAS,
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
    fn gather_buckets_by_model_fades_and_is_deterministic() {
        let file = synthetic_file();
        let opts = DecompressOptions::new(0.6, 1.0);
        // Density 0.6 → d_size 4 → (4+1)² = 25 points in the one used slot.
        let (mut gather, total) =
            DetailsGather::from_file(&file, opts, 30.0, 1.0, WaterField::default());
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
            DetailsGather::from_file(&two, opts, 30.0, 2.0, WaterField::default());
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
            DetailsGather::from_file(&file, opts, 30.0, 1.0, WaterField::default());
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
        field.add([target.pos[0], 0.0, target.pos[2]], [0.0, 1.7, 0.0], 0.3);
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
    fn options_sanitize_clamps_ranges() {
        let d = DetailsOptions::default().sanitized();
        assert_eq!((d.radius, d.scale, d.height), (30.0, 1.0, 1.0));
        assert!((d.density - 0.6).abs() < 1e-6);
        let hi = DetailsOptions {
            radius: 999.0,
            density: 5.0,
            scale: 100.0,
            height: 99.0,
        }
        .sanitized();
        assert_eq!((hi.radius, hi.scale, hi.height), (60.0, 4.0, 16.0));
        assert!((hi.density - 0.99).abs() < 1e-6);
        let lo = DetailsOptions {
            radius: -3.0,
            density: 0.0,
            scale: 0.0,
            height: 0.001,
        }
        .sanitized();
        assert_eq!((lo.radius, lo.scale, lo.height), (5.0, 0.2, 0.01));
        assert!((lo.density - 0.1).abs() < 1e-6);
        let nan = DetailsOptions {
            radius: f32::NAN,
            density: f32::NAN,
            scale: f32::INFINITY,
            height: f32::NAN,
        }
        .sanitized();
        assert_eq!((nan.radius, nan.scale, nan.height), (30.0, 1.0, 1.0));
        assert!((nan.density - 0.6).abs() < 1e-6);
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
            DetailsGather::from_file(&file, opts, 30.0, 1.0, WaterField::default());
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
        let (mut wg, _) = DetailsGather::from_file(&file, opts, 30.0, 1.0, water.clone());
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
        let (mut bg, _) = DetailsGather::from_file(&file, opts, 30.0, 1.0, below);
        bg.gather([1.0, 0.5, 1.0], 1920, 1080, &no_trample);
        assert_eq!(bg.instances.len(), 25, "base above the surface is kept");

        // Water elsewhere (no detail instance above its XZ): nothing culled.
        let elsewhere = synthetic_water(1.0, 20.0, 24.0, 20.0, 24.0);
        let (mut eg, _) = DetailsGather::from_file(&file, opts, 30.0, 1.0, elsewhere);
        eg.gather([1.0, 0.5, 1.0], 1920, 1080, &no_trample);
        assert_eq!(eg.instances.len(), 25, "dry area keeps every instance");
    }
}
