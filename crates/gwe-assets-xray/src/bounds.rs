//! World-space bounds, sector/portal hierarchy and CPU frustum culling for the
//! `level` visual table (`R-1` of `plans/15-render-optimization.md`).
//!
//! References (`xray-16/src`):
//!
//! * `Layers/xrRender/FBasicVisual.cpp` — `dxRender_Visual::Load` stores the
//!   `ogf_header` bounding box / bounding sphere as `vis.box` / `vis.sphere`;
//!   the renderer culls and LODs against exactly these values;
//! * `Layers/xrRender/FHierrarhyVisual.cpp` — `OGF_CHILDREN_L` links a
//!   hierarchy visual to child visual **ids** of the level visual table;
//! * `Layers/xrRender/FVisual.cpp` — a visual draws the index-buffer slice
//!   `[index.base, index.base + index.count)` with vertex base
//!   `vertex.base` (`Render(TRIANGLELIST, vBase, 0, vCount, iBase, prims)`);
//! * `Layers/xrRender_R2/r2_loader.cpp` — `LoadVisuals` (one visual per chunk,
//!   id == chunk index) and `LoadSectors` (sector root visual + its portals);
//! * `Layers/xrRender/r__sector.h` — `level_sector_data_t` (`root_id`,
//!   `portals_id`) and `level_portal_data_t` (`sector_front`, `sector_back`,
//!   polygon vertices).
//!
//! A visual belongs to a sector when it is reachable from that sector's root
//! visual through the `OGF_CHILDREN_L` links — the same walk X-Ray's sector
//! graph does; `level.geom` carries no per-visual sector id. Bounds come from
//! the `ogf_header` (no vertex scan needed); [`verify_visual_bounds`] re-reads
//! the indexed vertices of `level.geom` to cross-check / expand them.

use crate::level::{LevelFile, LevelGeom};

/// Where the bounds of a visual came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum BoundsSource {
    /// `ogf_header.bbox_min/bbox_max` — the `vis.box` X-Ray uses.
    #[default]
    OgfHeader,
    /// Recomputed from the `level.geom` vertices of the visual.
    Vertices,
    /// No usable bounds (zero header box and no vertex data).
    None,
}

/// Culling record of one `level` visual: world AABB + bounding sphere, its
/// sector and its material batch.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct VisualBounds {
    /// Index into `LevelFile::visuals` (== the id `OGF_CHILDREN_L` links use).
    pub visual: u32,
    /// `ogf_header.vtype` (`MT_*`).
    pub vtype: u8,
    /// `ogf_header.shader_id`.
    pub shader_id: u16,
    /// World-space AABB minimum.
    pub min: [f32; 3],
    /// World-space AABB maximum.
    pub max: [f32; 3],
    /// AABB centre (`sphere` centre).
    pub center: [f32; 3],
    /// Bounding sphere radius = half of the AABB diagonal (encloses the box).
    pub radius: f32,
    /// Sector index into `LevelFile::sectors`; `None` when the visual is not
    /// reachable from any sector root.
    pub sector: Option<u32>,
    /// Index into the `LevelFile::material_groups()` order; `None` when the
    /// visual has no group.
    pub batch: Option<u32>,
    /// Indices drawn by the visual (`/ 3` = triangles).
    pub index_count: u32,
    /// Source of `min`/`max`/`center`/`radius`.
    pub source: BoundsSource,
}

impl VisualBounds {
    /// Whether the bounds can be used for culling.
    pub fn is_valid(&self) -> bool {
        self.source != BoundsSource::None
    }

    /// Triangles drawn by the visual.
    pub fn triangles(&self) -> u32 {
        self.index_count / 3
    }

    /// Volume of the AABB (`0.0` for invalid bounds).
    pub fn volume(&self) -> f32 {
        if !self.is_valid() {
            return 0.0;
        }
        let dx = (self.max[0] - self.min[0]).max(0.0);
        let dy = (self.max[1] - self.min[1]).max(0.0);
        let dz = (self.max[2] - self.min[2]).max(0.0);
        dx * dy * dz
    }
}

/// Bounds of one `level` sector: the union of the AABB of every visual
/// reachable from `root_id`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct SectorBounds {
    /// Index into `LevelFile::sectors`.
    pub sector: u32,
    /// `LevelSector::root_id` when it is a valid visual id.
    pub root_visual: Option<u32>,
    /// Union AABB minimum.
    pub min: [f32; 3],
    /// Union AABB maximum.
    pub max: [f32; 3],
    /// AABB centre.
    pub center: [f32; 3],
    /// Bounding sphere radius (half diagonal of the union AABB).
    pub radius: f32,
    /// Visuals reachable from the root (root included).
    pub visual_count: u32,
    /// Triangles drawn by those visuals.
    pub triangle_count: u64,
    /// `LevelSector::portal_ids.len()`.
    pub portal_count: u32,
    /// `true` when at least one member visual has usable bounds.
    pub valid: bool,
}

/// Sector assignment of the `level` visual table.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SectorAssignment {
    /// Sector index per visual (`None` = not reachable from any sector root).
    pub sector_of: Vec<Option<u32>>,
    /// Sector roots whose `root_id` is out of range of `LevelFile::visuals`.
    pub missing_roots: u32,
    /// How many times a visual was reached by a sector other than its first
    /// one (shared leaf visuals; `0` for a clean sector partition).
    pub shared: u32,
}

/// Resolves the sector of every visual by walking the `OGF_CHILDREN_L`
/// hierarchy from each sector root (the same traversal X-Ray's sector graph
/// performs: `CSector::root()` → `FHierrarhyVisual::children`).
pub fn assign_sectors(level: &LevelFile) -> SectorAssignment {
    let n = level.visuals.len();
    let mut sector_of: Vec<Option<u32>> = vec![None; n];
    let mut seen: Vec<u32> = vec![u32::MAX; n];
    let mut queue: Vec<u32> = Vec::new();
    let mut missing_roots = 0u32;
    let mut shared = 0u32;
    for (si, sector) in level.sectors.iter().enumerate() {
        let si32 = si as u32;
        let root = sector.root_id as usize;
        if root >= n {
            missing_roots += 1;
            continue;
        }
        queue.clear();
        seen[root] = si32;
        queue.push(root as u32);
        while let Some(v) = queue.pop() {
            let vi = v as usize;
            match sector_of[vi] {
                None => sector_of[vi] = Some(si32),
                Some(prev) if prev != si32 => shared += 1,
                _ => {}
            }
            for &c in &level.visuals[vi].ogf.children_links {
                let ci = c as usize;
                if ci < n && seen[ci] != si32 {
                    seen[ci] = si32;
                    queue.push(c);
                }
            }
        }
    }
    SectorAssignment {
        sector_of,
        missing_roots,
        shared,
    }
}

fn box_center_radius(min: [f32; 3], max: [f32; 3]) -> ([f32; 3], f32) {
    let center = [
        (min[0] + max[0]) * 0.5,
        (min[1] + max[1]) * 0.5,
        (min[2] + max[2]) * 0.5,
    ];
    let dx = max[0] - min[0];
    let dy = max[1] - min[1];
    let dz = max[2] - min[2];
    (center, 0.5 * (dx * dx + dy * dy + dz * dz).sqrt())
}

/// A usable box: finite, ordered, and not collapsed to a single point (empty
/// visuals such as the `MT_HIERRARHY` hierarchy nodes carry a zero box).
fn box_usable(min: [f32; 3], max: [f32; 3]) -> bool {
    for i in 0..3 {
        if !min[i].is_finite() || !max[i].is_finite() || min[i] > max[i] {
            return false;
        }
    }
    (max[0] > min[0]) || (max[1] > min[1]) || (max[2] > min[2])
}

/// Index into the `LevelFile::material_groups()` order for every visual.
pub fn visual_batch_map(level: &LevelFile) -> Vec<Option<u32>> {
    let mut batch: Vec<Option<u32>> = vec![None; level.visuals.len()];
    for (gi, group) in level.material_groups().iter().enumerate() {
        for &vi in &group.visuals {
            if let Some(slot) = batch.get_mut(vi) {
                *slot = Some(gi as u32);
            }
        }
    }
    batch
}

/// Bounds of every `level` visual from the `ogf_header` boxes (no vertex data
/// needed), with sector membership and material batch resolved.
///
/// `index == LevelFile::visuals` index; `batch` follows the
/// `LevelFile::material_groups()` order.
pub fn compute_visual_bounds(level: &LevelFile) -> Vec<VisualBounds> {
    visual_bounds_with_sectors(level, &assign_sectors(level).sector_of)
}

fn visual_bounds_with_sectors(level: &LevelFile, sector_of: &[Option<u32>]) -> Vec<VisualBounds> {
    let _z = gwe_profiler::zone!("assets/bounds/visuals");
    let n = level.visuals.len();
    let batch = visual_batch_map(level);
    let mut out = Vec::with_capacity(n);
    for (i, v) in level.visuals.iter().enumerate() {
        let h = &v.ogf.header;
        let (min, max, source) = if box_usable(h.bbox_min, h.bbox_max) {
            (h.bbox_min, h.bbox_max, BoundsSource::OgfHeader)
        } else {
            ([0.0; 3], [0.0; 3], BoundsSource::None)
        };
        let (center, radius) = box_center_radius(min, max);
        out.push(VisualBounds {
            visual: i as u32,
            vtype: v.vtype,
            shader_id: v.shader_id,
            min,
            max,
            center,
            radius,
            sector: sector_of.get(i).copied().flatten(),
            batch: batch[i],
            index_count: v.index_count,
            source,
        });
    }
    out
}

/// Aggregate result of [`verify_visual_bounds`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct VertexBoundsStats {
    /// Visuals whose geometry container was scanned.
    pub checked: u32,
    /// Visuals skipped (no container, unknown position element, out of range).
    pub skipped: u32,
    /// Checked visuals whose OGF header box already covers every vertex.
    pub header_ok: u32,
    /// Checked visuals whose bounds were replaced/expanded from the vertices.
    pub replaced: u32,
    /// Visuals skipped because their vertices are in local space: the tree
    /// visuals (`MT_TREE_ST`, `MT_TREE_PM`) are placed by the `OGF_TREEDEF2`
    /// transform (`FTreeVisual::Load`), their OGF header box is already world
    /// space.
    pub local_space: u32,
    /// Vertices read while scanning (one per index reference).
    pub vertices: u64,
}

/// `D3DDECLUSAGE_POSITION` element of a vertex declaration (stream 0).
fn position_element(decl: &[crate::level::VertexElement]) -> Option<crate::level::VertexElement> {
    decl.iter()
        .find(|e| e.stream == 0 && e.usage == 0 && e.usage_index == 0)
        .copied()
}

/// Reads a world-space position of vertex `idx` (`FLOAT3` / `FLOAT4` decls;
/// the level geometry always stores `D3DDECLTYPE_FLOAT3` POSITION).
fn read_position(raw: &[u8], stride: usize, offset: usize, type_: u8, idx: usize) -> Option<[f32; 3]> {
    let start = idx.checked_mul(stride)?.checked_add(offset)?;
    let size = match type_ {
        2 => 12,
        3 => 16,
        _ => return None,
    };
    let b = raw.get(start..start + size)?;
    let f = |i: usize| f32::from_le_bytes([b[i], b[i + 1], b[i + 2], b[i + 3]]);
    let p = [f(0), f(4), f(8)];
    if p.iter().all(|v| v.is_finite()) {
        Some(p)
    } else {
        None
    }
}

/// Cross-checks the visual bounds against the actual `level.geom` geometry.
///
/// A visual draws its index-buffer slice `[index.base, index.base + index.count)`
/// with vertex base `vertex.base` (D3D `BaseVertexIndex`: `FVisual::Render` →
/// `Render(TRIANGLELIST, vBase, 0, vCount, iBase, prims)`), so the exact
/// vertex set is `vertex.base + index[i]`. The position of every referenced
/// vertex is scanned and compared with the stored bounds: when the OGF header
/// box does not cover the geometry (or was degenerate) the bounds are replaced
/// by the union of both, with `source = BoundsSource::Vertices`.
pub fn verify_visual_bounds(
    level: &LevelFile,
    geom: &LevelGeom,
    bounds: &mut [VisualBounds],
) -> VertexBoundsStats {
    let _z = gwe_profiler::zone!("assets/bounds/verify");
    let mut st = VertexBoundsStats::default();
    for (vi, visual) in level.visuals.iter().enumerate() {
        let Some(b) = bounds.get_mut(vi) else {
            break;
        };
        if visual.vtype == crate::ogf::mt_type::MT_TREE_ST
            || visual.vtype == crate::ogf::mt_type::MT_TREE_PM
        {
            // Tree geometry is stored in local space and placed by the
            // `OGF_TREEDEF2` transform; the header box is already world space.
            st.local_space += 1;
            continue;
        }
        let Some(c) = visual.container else {
            st.skipped += 1;
            continue;
        };
        let Some(vb) = geom.vertex_buffers.get(c.vertex.id as usize) else {
            st.skipped += 1;
            continue;
        };
        let Some(ib) = geom.index_buffers.get(c.index.id as usize) else {
            st.skipped += 1;
            continue;
        };
        let Some(elem) = position_element(&vb.decl) else {
            st.skipped += 1;
            continue;
        };
        let stride = vb.vertex_size as usize;
        let vcount = vb.vertex_count as usize;
        let ib_count = (ib.index_count as usize).min(ib.raw.len() / 2);
        let ibase = c.index.base as usize;
        if stride == 0 || ibase >= ib_count {
            st.skipped += 1;
            continue;
        }
        let icount = (c.index.count as usize).min(ib_count - ibase);
        let vbase = c.vertex.base as usize;
        let mut vmin = [f32::INFINITY; 3];
        let mut vmax = [f32::NEG_INFINITY; 3];
        let mut read = 0u64;
        let slice = &ib.raw[ibase * 2..(ibase + icount) * 2];
        for pair in slice.chunks_exact(2) {
            let idx = u16::from_le_bytes([pair[0], pair[1]]) as usize;
            let v = vbase + idx;
            if v >= vcount {
                continue;
            }
            let Some(p) = read_position(&vb.raw, stride, elem.offset as usize, elem.type_, v) else {
                continue;
            };
            for k in 0..3 {
                if p[k] < vmin[k] {
                    vmin[k] = p[k];
                }
                if p[k] > vmax[k] {
                    vmax[k] = p[k];
                }
            }
            read += 1;
        }
        st.vertices += read;
        if read == 0 || !box_usable(vmin, vmax) {
            st.skipped += 1;
            continue;
        }
        st.checked += 1;
        let covered = b.is_valid()
            && b.min[0] <= vmin[0]
            && b.min[1] <= vmin[1]
            && b.min[2] <= vmin[2]
            && b.max[0] >= vmax[0]
            && b.max[1] >= vmax[1]
            && b.max[2] >= vmax[2];
        if covered {
            st.header_ok += 1;
            continue;
        }
        let min = [
            if b.is_valid() { b.min[0].min(vmin[0]) } else { vmin[0] },
            if b.is_valid() { b.min[1].min(vmin[1]) } else { vmin[1] },
            if b.is_valid() { b.min[2].min(vmin[2]) } else { vmin[2] },
        ];
        let max = [
            if b.is_valid() { b.max[0].max(vmax[0]) } else { vmax[0] },
            if b.is_valid() { b.max[1].max(vmax[1]) } else { vmax[1] },
            if b.is_valid() { b.max[2].max(vmax[2]) } else { vmax[2] },
        ];
        let (center, radius) = box_center_radius(min, max);
        b.min = min;
        b.max = max;
        b.center = center;
        b.radius = radius;
        b.source = BoundsSource::Vertices;
        st.replaced += 1;
    }
    st
}

/// Sector boxes: union of the AABBs of the visuals assigned to each sector.
///
/// A leaf shared by several sector roots (`SectorAssignment::shared`) is
/// counted in the first sector that claimed it (`VisualBounds::sector`).
pub fn compute_sector_bounds(level: &LevelFile, visuals: &[VisualBounds]) -> Vec<SectorBounds> {
    struct Acc {
        min: [f32; 3],
        max: [f32; 3],
        count: u32,
        triangles: u64,
        valid: bool,
    }
    let mut acc: Vec<Acc> = (0..level.sectors.len())
        .map(|_| Acc {
            min: [f32::INFINITY; 3],
            max: [f32::NEG_INFINITY; 3],
            count: 0,
            triangles: 0,
            valid: false,
        })
        .collect();
    for v in visuals {
        let Some(si) = v.sector else { continue };
        let Some(a) = acc.get_mut(si as usize) else {
            continue;
        };
        a.count += 1;
        a.triangles += v.triangles() as u64;
        if !v.is_valid() {
            continue;
        }
        a.valid = true;
        for k in 0..3 {
            if v.min[k] < a.min[k] {
                a.min[k] = v.min[k];
            }
            if v.max[k] > a.max[k] {
                a.max[k] = v.max[k];
            }
        }
    }
    level
        .sectors
        .iter()
        .enumerate()
        .map(|(si, sector)| {
            let a = &acc[si];
            let (min, max) = if a.valid { (a.min, a.max) } else { ([0.0; 3], [0.0; 3]) };
            let (center, radius) = box_center_radius(min, max);
            SectorBounds {
                sector: si as u32,
                root_visual: if (sector.root_id as usize) < level.visuals.len() {
                    Some(sector.root_id)
                } else {
                    None
                },
                min,
                max,
                center,
                radius,
                visual_count: a.count,
                triangle_count: a.triangles,
                portal_count: sector.portal_ids.len() as u32,
                valid: a.valid,
            }
        })
        .collect()
}

/// Bounds bundle of a whole level: per-visual records, per-sector boxes and
/// the aggregate numbers a renderer needs for frustum/sector culling.
#[derive(Debug, Clone, Default)]
pub struct LevelBounds {
    /// One record per `LevelFile::visuals` element (index == visual id).
    pub visuals: Vec<VisualBounds>,
    /// One box per `LevelFile::sectors` element (index == sector id).
    pub sectors: Vec<SectorBounds>,
    /// Visuals reached by more than one sector root.
    pub shared_visuals: u32,
    /// Visuals not reachable from any sector root.
    pub sectorless_visuals: u32,
    /// Sector roots with an out-of-range `root_id`.
    pub missing_sector_roots: u32,
    /// Visuals without usable bounds.
    pub no_bounds_visuals: u32,
    /// Total triangles of the geometry visuals.
    pub total_triangles: u64,
}

impl LevelBounds {
    /// OGF boxes for rendering. Skip hierarchy walks and sector boxes entirely.
    /// Membership and diagnostic counters are left unset. Use compute() for tools.
    pub fn for_render(level: &LevelFile) -> Self {
        let mut out = Self {
            visuals: visual_bounds_with_sectors(level, &[]),
            ..Self::default()
        };
        out.recount();
        out
    }

    /// Computes the bounds bundle from the `level` file alone (OGF header
    /// boxes; no `level.geom` needed).
    pub fn compute(level: &LevelFile) -> Self {
        let _z = gwe_profiler::zone!("assets/bounds/level");
        let assignment = assign_sectors(level);
        let visuals = visual_bounds_with_sectors(level, &assignment.sector_of);
        let sectors = compute_sector_bounds(level, &visuals);
        let mut out = LevelBounds {
            visuals,
            sectors,
            shared_visuals: assignment.shared,
            sectorless_visuals: assignment.sector_of.iter().filter(|s| s.is_none()).count() as u32,
            missing_sector_roots: assignment.missing_roots,
            no_bounds_visuals: 0,
            total_triangles: 0,
        };
        out.recount();
        out
    }

    fn recount(&mut self) {
        self.no_bounds_visuals = self.visuals.iter().filter(|v| !v.is_valid()).count() as u32;
        self.total_triangles = self
            .visuals
            .iter()
            .filter(|v| v.index_count >= 3)
            .map(|v| v.triangles() as u64)
            .sum();
    }

    /// Re-reads the `level.geom` vertices and expands/replaces bounds the OGF
    /// header box does not cover (see [`verify_visual_bounds`]); sector boxes
    /// are rebuilt afterwards.
    pub fn verify_with_vertices(
        &mut self,
        level: &LevelFile,
        geom: &LevelGeom,
    ) -> VertexBoundsStats {
        let st = verify_visual_bounds(level, geom, &mut self.visuals);
        self.recount();
        self.sectors = compute_sector_bounds(level, &self.visuals);
        st
    }

    /// Union AABB of every valid visual box.
    pub fn union_aabb(&self) -> Option<([f32; 3], [f32; 3])> {
        let mut min = [f32::INFINITY; 3];
        let mut max = [f32::NEG_INFINITY; 3];
        let mut any = false;
        for v in &self.visuals {
            if !v.is_valid() {
                continue;
            }
            any = true;
            for k in 0..3 {
                if v.min[k] < min[k] {
                    min[k] = v.min[k];
                }
                if v.max[k] > max[k] {
                    max[k] = v.max[k];
                }
            }
        }
        if any {
            Some((min, max))
        } else {
            None
        }
    }

    /// Frustum-culls the visuals (AABB test) and collects the visible ids into
    /// `out` (cleared first, so a reused `Vec` allocates nothing).
    pub fn cull(&self, frustum: &Frustum, out: &mut Vec<u32>) -> CullStats {
        cull_visuals(&self.visuals, frustum, out)
    }
}

/// Result of one frustum cull pass.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct CullStats {
    /// Visuals examined.
    pub tested: u32,
    /// Geometry visuals (`index_count >= 3`) that passed the test.
    pub visible: u32,
    /// Geometry visuals rejected by the frustum.
    pub culled: u32,
    /// Visuals without geometry (hierarchy roots, empty visuals): not tested.
    pub empty: u32,
    /// Geometry visuals without usable bounds: kept visible (conservative).
    pub unbounded: u32,
    /// Triangles of the visible visuals.
    pub visible_triangles: u64,
    /// Triangles of all geometry visuals.
    pub total_triangles: u64,
}

/// Frustum-culls `bounds` and appends the visible visual ids to `out`.
///
/// Visuals with `index_count < 3` draw nothing and are skipped (`empty`);
/// visuals with geometry but no usable bounds are kept visible (`unbounded`)
/// so a broken header box can never drop geometry.
pub fn cull_visuals(bounds: &[VisualBounds], frustum: &Frustum, out: &mut Vec<u32>) -> CullStats {
    out.clear();
    let mut st = CullStats::default();
    for b in bounds {
        st.tested += 1;
        if b.index_count < 3 {
            st.empty += 1;
            continue;
        }
        st.total_triangles += b.triangles() as u64;
        let visible = if b.is_valid() {
            frustum.intersects_aabb(b.min, b.max)
        } else {
            st.unbounded += 1;
            true
        };
        if visible {
            st.visible += 1;
            st.visible_triangles += b.triangles() as u64;
            out.push(b.visual);
        } else {
            st.culled += 1;
        }
    }
    st
}

/// Sphere variant of [`cull_visuals`] (tests `center`/`radius` instead of the
/// box; X-Ray tests the bounding sphere against the frustum planes).
pub fn cull_visuals_sphere(
    bounds: &[VisualBounds],
    frustum: &Frustum,
    out: &mut Vec<u32>,
) -> CullStats {
    out.clear();
    let mut st = CullStats::default();
    for b in bounds {
        st.tested += 1;
        if b.index_count < 3 {
            st.empty += 1;
            continue;
        }
        st.total_triangles += b.triangles() as u64;
        let visible = if b.is_valid() {
            frustum.intersects_sphere(b.center, b.radius)
        } else {
            st.unbounded += 1;
            true
        };
        if visible {
            st.visible += 1;
            st.visible_triangles += b.triangles() as u64;
            out.push(b.visual);
        } else {
            st.culled += 1;
        }
    }
    st
}

/// Number of distinct material batches (`VisualBounds::batch`) that have at
/// least one visible visual. `scratch` is reused across calls (zero-alloc
/// once its capacity reaches `batch_count`).
pub fn visible_batch_count(
    bounds: &[VisualBounds],
    visible: &[u32],
    batch_count: usize,
    scratch: &mut Vec<u8>,
) -> u32 {
    scratch.clear();
    scratch.resize(batch_count, 0);
    let mut n = 0u32;
    for &vi in visible {
        let Some(b) = bounds.get(vi as usize).and_then(|b| b.batch) else {
            continue;
        };
        let slot = b as usize;
        if slot < scratch.len() && scratch[slot] == 0 {
            scratch[slot] = 1;
            n += 1;
        }
    }
    n
}

fn dot(a: [f32; 3], b: [f32; 3]) -> f32 {
    a[0] * b[0] + a[1] * b[1] + a[2] * b[2]
}

fn cross(a: [f32; 3], b: [f32; 3]) -> [f32; 3] {
    [
        a[1] * b[2] - a[2] * b[1],
        a[2] * b[0] - a[0] * b[2],
        a[0] * b[1] - a[1] * b[0],
    ]
}

fn normalize(v: [f32; 3]) -> [f32; 3] {
    let len = dot(v, v).sqrt();
    if len > 0.0 {
        [v[0] / len, v[1] / len, v[2] / len]
    } else {
        [0.0, 0.0, 0.0]
    }
}

/// View frustum: six inward-facing planes (`a*x + b*y + c*z + d >= 0` is
/// inside), normals normalized.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Frustum {
    /// `[left, right, bottom, top, near, far]`.
    pub planes: [[f32; 4]; 6],
}

impl Frustum {
    /// Builds the frustum from a view-projection matrix (`clip = M * pos`, given
    /// as rows `[x, y, z, w]`), assuming the D3D/wgpu clip volume
    /// (`-w <= x, y <= w`, `0 <= z <= w`) — the convention of `gwe-render`'s
    /// `Camera::view_proj` (`rh::view::look_at` + `rh::proj::directx`).
    pub fn from_view_proj(rows: [[f32; 4]; 4]) -> Self {
        let combine = |a: [f32; 4], b: [f32; 4], sign: f32| {
            [
                a[0] + sign * b[0],
                a[1] + sign * b[1],
                a[2] + sign * b[2],
                a[3] + sign * b[3],
            ]
        };
        let raw = [
            combine(rows[3], rows[0], 1.0),  // left:   w + x >= 0
            combine(rows[3], rows[0], -1.0), // right:  w - x >= 0
            combine(rows[3], rows[1], 1.0),  // bottom: w + y >= 0
            combine(rows[3], rows[1], -1.0), // top:    w - y >= 0
            rows[2],                         // near:   z >= 0
            combine(rows[3], rows[2], -1.0), // far:    w - z >= 0
        ];
        let mut planes = [[0.0f32; 4]; 6];
        for (i, p) in raw.iter().enumerate() {
            let n = (p[0] * p[0] + p[1] * p[1] + p[2] * p[2]).sqrt();
            let inv = if n > 0.0 { 1.0 / n } else { 0.0 };
            planes[i] = [p[0] * inv, p[1] * inv, p[2] * inv, p[3] * inv];
        }
        Self { planes }
    }

    /// Frustum of a perspective camera (right-handed look-at, depth range
    /// `[0, 1]`, same parameters as `gwe-render`'s `Camera`).
    pub fn from_camera(
        eye: [f32; 3],
        forward: [f32; 3],
        up: [f32; 3],
        fov_y_deg: f32,
        aspect: f32,
        near: f32,
        far: f32,
    ) -> Self {
        let f = normalize(forward);
        let s = normalize(cross(f, up));
        let u = cross(s, f);
        let view = [
            [s[0], s[1], s[2], -dot(s, eye)],
            [u[0], u[1], u[2], -dot(u, eye)],
            [-f[0], -f[1], -f[2], dot(f, eye)],
            [0.0, 0.0, 0.0, 1.0],
        ];
        let fk = 1.0 / (0.5 * fov_y_deg.to_radians()).tan();
        let aspect = aspect.max(0.01);
        let a = far / (near - far);
        let proj = [
            [fk / aspect, 0.0, 0.0, 0.0],
            [0.0, fk, 0.0, 0.0],
            [0.0, 0.0, a, a * near],
            [0.0, 0.0, -1.0, 0.0],
        ];
        let mut vp = [[0.0f32; 4]; 4];
        for (i, row) in vp.iter_mut().enumerate() {
            for (j, cell) in row.iter_mut().enumerate() {
                *cell = proj[i][0] * view[0][j]
                    + proj[i][1] * view[1][j]
                    + proj[i][2] * view[2][j]
                    + proj[i][3] * view[3][j];
            }
        }
        Self::from_view_proj(vp)
    }

    /// `false` only when the sphere is completely outside a plane.
    pub fn intersects_sphere(&self, center: [f32; 3], radius: f32) -> bool {
        for p in &self.planes {
            if p[0] * center[0] + p[1] * center[1] + p[2] * center[2] + p[3] < -radius {
                return false;
            }
        }
        true
    }

    /// Exact plane-vs-AABB rejection test (positive-vertex): `false` only when
    /// the box is completely outside one plane, so it never culls geometry
    /// that touches the frustum.
    pub fn intersects_aabb(&self, min: [f32; 3], max: [f32; 3]) -> bool {
        for p in &self.planes {
            let x = if p[0] >= 0.0 { max[0] } else { min[0] };
            let y = if p[1] >= 0.0 { max[1] } else { min[1] };
            let z = if p[2] >= 0.0 { max[2] } else { min[2] };
            if p[0] * x + p[1] * y + p[2] * z + p[3] < 0.0 {
                return false;
            }
        }
        true
    }
}
