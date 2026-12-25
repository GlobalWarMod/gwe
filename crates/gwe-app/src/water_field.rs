//! Water surface field derived from the level's water material batches.
//!
//! The level geometry marks its water planes with the X-Ray
//! `effects\water` shader ([`MaterialBatch::water`] + `AlphaBlend`); there is
//! no height map for water in the level format. This module rasterizes the
//! near-horizontal triangles of those batches into a 1 m height grid
//! ([`WATER_CELL_SIZE`]) so gameplay and effects can ask "is there water
//! surface at `(x, z)` and at which height":
//!
//! * **Wading** ([`WaterField::wade_speed_scale`]): the player moves slightly
//!   slower while his feet are under the surface (`0.72` when deeper than
//!   ~0.9 m, dry outside water);
//! * **Underwater details** ([`WaterField::is_below_surface`]): grass
//!   instances whose base lies under the water plane are culled, so blades no
//!   longer poke through the surface as dark line artifacts.
//!
//! The grid covers only the water triangles' XZ bounding box + one cell
//! margin; dry cells store [`f32::NEG_INFINITY`]. Multiple water bodies at
//! different heights are supported (a cell keeps the highest plane).

use std::time::Instant;

use gwe_render::{MaterialBatch, WorldBlendMode, WorldMesh, WORLD_VERTEX_FLOATS};

/// World-space grid resolution of the water field (metres).
pub const WATER_CELL_SIZE: f32 = 1.0;
/// Minimum `|ny| / |n|` of a water triangle to be treated as a water surface
/// (excludes vertical water faces / waterfalls).
pub const WATER_HORIZONTAL_NY: f32 = 0.7;
/// Safe cell cap of the grid (4M cells = 16 MB): larger water bounds disable
/// the grid instead of allocating unbounded memory.
pub const WATER_MAX_CELLS: u64 = 4_000_000;
/// Feet below the surface by at most this depth (m) do not slow the player.
pub const WATER_WADE_MIN_DEPTH: f32 = 0.12;
/// Submergence depth (m) at which [`WATER_WADE_SPEED_SCALE`] is reached.
pub const WATER_WADE_FULL_DEPTH: f32 = 0.90;
/// Speed multiplier of the player when wading deep (28 % slower).
pub const WATER_WADE_SPEED_SCALE: f32 = 0.72;
/// Margin (m) below the surface: an object whose base is less than this under
/// the water plane counts as underwater (details culling).
pub const WATER_DETAIL_MARGIN: f32 = 0.02;

/// Height grid of the water surfaces of one level (see module docs).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct WaterField {
    /// World X of the first cell edge.
    origin_x: f32,
    /// World Z of the first cell edge.
    origin_z: f32,
    cells_x: u32,
    cells_z: u32,
    /// Per-cell water surface height (`NEG_INFINITY` = dry); row-major `z`
    /// then `x`.
    heights: Vec<f32>,
    /// Horizontal water triangles rasterized into the grid.
    triangles: u32,
    /// Wet cells (cells with a finite surface height).
    wet_cells: u32,
    /// Water bounds `[min_x, max_x, min_z, max_z]` (`None` = empty).
    bounds: Option<[f32; 4]>,
    build_ms: f64,
}

/// Whether a 2D point lies inside a triangle (inclusive edges, barycentric
/// sign test; degenerate triangles return `false`).
fn point_in_triangle_2d(p: [f32; 2], a: [f32; 2], b: [f32; 2], c: [f32; 2]) -> bool {
    let d1 = (p[0] - b[0]) * (a[1] - b[1]) - (a[0] - b[0]) * (p[1] - b[1]);
    let d2 = (p[0] - c[0]) * (b[1] - c[1]) - (b[0] - c[0]) * (p[1] - c[1]);
    let d3 = (p[0] - a[0]) * (c[1] - a[1]) - (c[0] - a[0]) * (p[1] - a[1]);
    let has_neg = d1 < 0.0 || d2 < 0.0 || d3 < 0.0;
    let has_pos = d1 > 0.0 || d2 > 0.0 || d3 > 0.0;
    !(has_neg && has_pos) && (d1 != 0.0 || d2 != 0.0 || d3 != 0.0)
}

impl WaterField {
    /// Builds the field from a level's merged mesh + material batches: every
    /// near-horizontal triangle of a water (`effects\water`, alpha blend)
    /// batch is rasterized into the 1 m height grid.
    pub fn from_level(mesh: &WorldMesh, batches: &[MaterialBatch]) -> Self {
        let t0 = Instant::now();
        let stride = WORLD_VERTEX_FLOATS;
        let verts = &mesh.vertices;
        let vpos = |idx: u32| -> Option<[f32; 3]> {
            let base = idx as usize * stride;
            if base + 3 <= verts.len() {
                let p = [verts[base], verts[base + 1], verts[base + 2]];
                if p[0].is_finite() && p[1].is_finite() && p[2].is_finite() {
                    return Some(p);
                }
            }
            None
        };
        // Horizontal water triangles: XZ corners + plane height.
        let mut tris: Vec<([f32; 2], [f32; 2], [f32; 2], f32)> = Vec::new();
        for b in batches {
            if !(b.water && matches!(b.blend, WorldBlendMode::AlphaBlend)) || b.index_count < 3 {
                continue;
            }
            let start = b.index_start as usize;
            let end = start.saturating_add(b.index_count as usize);
            let Some(slice) = mesh.indices.get(start..end.min(mesh.indices.len())) else {
                continue;
            };
            for tri in slice.chunks_exact(3) {
                let (Some(a), Some(bv), Some(c)) =
                    (vpos(tri[0]), vpos(tri[1]), vpos(tri[2]))
                else {
                    continue;
                };
                let u = [bv[0] - a[0], bv[1] - a[1], bv[2] - a[2]];
                let v = [c[0] - a[0], c[1] - a[1], c[2] - a[2]];
                let n = [
                    u[1] * v[2] - u[2] * v[1],
                    u[2] * v[0] - u[0] * v[2],
                    u[0] * v[1] - u[1] * v[0],
                ];
                let len = (n[0] * n[0] + n[1] * n[1] + n[2] * n[2]).sqrt();
                if len <= 1e-6 || (n[1] / len).abs() < WATER_HORIZONTAL_NY {
                    continue;
                }
                let y = (a[1] + bv[1] + c[1]) / 3.0;
                tris.push(([a[0], a[2]], [bv[0], bv[2]], [c[0], c[2]], y));
            }
        }
        if tris.is_empty() {
            return Self::default();
        }
        // Water bounds in XZ.
        let mut min_x = f32::INFINITY;
        let mut max_x = f32::NEG_INFINITY;
        let mut min_z = f32::INFINITY;
        let mut max_z = f32::NEG_INFINITY;
        for (a, b, c, _) in &tris {
            for p in [a, b, c] {
                min_x = min_x.min(p[0]);
                max_x = max_x.max(p[0]);
                min_z = min_z.min(p[1]);
                max_z = max_z.max(p[1]);
            }
        }
        if !(min_x.is_finite()
            && max_x.is_finite()
            && min_z.is_finite()
            && max_z.is_finite())
        {
            return Self::default();
        }
        // One-cell margin so cell centres cover the outermost edges.
        let origin_x = min_x.floor() - WATER_CELL_SIZE;
        let origin_z = min_z.floor() - WATER_CELL_SIZE;
        let cells_x = ((max_x.ceil() + WATER_CELL_SIZE - origin_x) / WATER_CELL_SIZE).ceil();
        let cells_z = ((max_z.ceil() + WATER_CELL_SIZE - origin_z) / WATER_CELL_SIZE).ceil();
        if !(cells_x.is_finite() && cells_z.is_finite()) || cells_x <= 0.0 || cells_z <= 0.0 {
            return Self::default();
        }
        let cells_x = cells_x as u32;
        let cells_z = cells_z as u32;
        if cells_x as u64 * cells_z as u64 > WATER_MAX_CELLS {
            return Self::default();
        }
        let mut heights = vec![f32::NEG_INFINITY; cells_x as usize * cells_z as usize];
        let mut wet_cells = 0u32;
        for (a, b, c, y) in &tris {
            let tx_min = a[0].min(b[0]).min(c[0]);
            let tx_max = a[0].max(b[0]).max(c[0]);
            let tz_min = a[1].min(b[1]).min(c[1]);
            let tz_max = a[1].max(b[1]).max(c[1]);
            let cx0 = (((tx_min - origin_x) / WATER_CELL_SIZE).floor() as i64).max(0)
                as u32;
            let cx1 = (((tx_max - origin_x) / WATER_CELL_SIZE).floor() as i64)
                .min(cells_x as i64 - 1)
                .max(0) as u32;
            let cz0 = (((tz_min - origin_z) / WATER_CELL_SIZE).floor() as i64).max(0)
                as u32;
            let cz1 = (((tz_max - origin_z) / WATER_CELL_SIZE).floor() as i64)
                .min(cells_z as i64 - 1)
                .max(0) as u32;
            for cz in cz0..=cz1 {
                let pz = origin_z + (cz as f32 + 0.5) * WATER_CELL_SIZE;
                let row = cz as usize * cells_x as usize;
                for cx in cx0..=cx1 {
                    let px = origin_x + (cx as f32 + 0.5) * WATER_CELL_SIZE;
                    if point_in_triangle_2d([px, pz], *a, *b, *c) {
                        let cell = &mut heights[row + cx as usize];
                        if *y > *cell {
                            if cell.is_finite() {
                                // Already wet: keep the count once.
                            } else {
                                wet_cells += 1;
                            }
                            *cell = *y;
                        }
                    }
                }
            }
        }
        Self {
            origin_x,
            origin_z,
            cells_x,
            cells_z,
            heights,
            triangles: tris.len() as u32,
            wet_cells,
            bounds: Some([min_x, max_x, min_z, max_z]),
            build_ms: t0.elapsed().as_secs_f64() * 1000.0,
        }
    }

    /// `true` when no water surface was found (no water batches or no
    /// horizontal water triangles).
    pub fn is_empty(&self) -> bool {
        self.heights.is_empty() || self.triangles == 0
    }

    /// Water surface height at `(x, z)`, `None` when the grid cell is dry.
    #[inline]
    pub fn surface_y(&self, x: f32, z: f32) -> Option<f32> {
        if self.heights.is_empty() || !x.is_finite() || !z.is_finite() {
            return None;
        }
        let fx = ((x - self.origin_x) / WATER_CELL_SIZE).floor();
        let fz = ((z - self.origin_z) / WATER_CELL_SIZE).floor();
        if fx < 0.0 || fz < 0.0 || fx >= self.cells_x as f32 || fz >= self.cells_z as f32 {
            return None;
        }
        let idx = fz as usize * self.cells_x as usize + fx as usize;
        let y = *self.heights.get(idx)?;
        y.is_finite().then_some(y)
    }

    /// Depth (m) of a point below the water surface (`0` = dry or above).
    #[inline]
    pub fn submergence(&self, point: [f32; 3]) -> f32 {
        match self.surface_y(point[0], point[2]) {
            Some(surface) if point[1] < surface => surface - point[1],
            _ => 0.0,
        }
    }

    /// Player wading speed multiplier at his feet position: `1.0` dry /
    /// ankle-deep (≤ [`WATER_WADE_MIN_DEPTH`]), smoothly down to
    /// [`WATER_WADE_SPEED_SCALE`] at [`WATER_WADE_FULL_DEPTH`] of water.
    pub fn wade_speed_scale(&self, feet: [f32; 3]) -> f32 {
        let depth = self.submergence(feet);
        if depth <= WATER_WADE_MIN_DEPTH {
            return 1.0;
        }
        let span = (WATER_WADE_FULL_DEPTH - WATER_WADE_MIN_DEPTH).max(1e-3);
        let t = ((depth - WATER_WADE_MIN_DEPTH) / span).clamp(0.0, 1.0);
        1.0 + (WATER_WADE_SPEED_SCALE - 1.0) * t
    }

    /// `true` when `point` lies under the water surface by more than `margin`
    /// metres (used to cull underwater grass / detail instances).
    #[inline]
    pub fn is_below_surface(&self, point: [f32; 3], margin: f32) -> bool {
        match self.surface_y(point[0], point[2]) {
            Some(surface) => point[1] < surface - margin,
            None => false,
        }
    }

    /// Number of horizontal water triangles rasterized.
    pub fn triangle_count(&self) -> u32 {
        self.triangles
    }

    /// Number of wet grid cells.
    pub fn wet_cells(&self) -> u32 {
        self.wet_cells
    }

    /// Grid dimensions `(cells_x, cells_z, cells)`.
    pub fn grid_dims(&self) -> (u32, u32, usize) {
        (self.cells_x, self.cells_z, self.heights.len())
    }

    /// Water bounds `[min_x, max_x, min_z, max_z]` (`None` = empty).
    pub fn bounds(&self) -> Option<[f32; 4]> {
        self.bounds
    }

    /// One-line load report (triangles, grid, wet cells, build time).
    pub fn stats_line(&self) -> String {
        match self.bounds {
            Some(b) if !self.is_empty() => format!(
                "water field: {} horizontal water triangles, {}x{} cells @ {} m ({:.2} MB), {} wet cells, bounds [{:.1}, {:.1}] .. [{:.1}, {:.1}] | raster {:.2} ms",
                self.triangles,
                self.cells_x,
                self.cells_z,
                WATER_CELL_SIZE,
                self.heights.len() as f64 * 4.0 / (1024.0 * 1024.0),
                self.wet_cells,
                b[0],
                b[2],
                b[1],
                b[3],
                self.build_ms
            ),
            _ => "water field: no horizontal water surfaces (wading / underwater culling disabled)".to_string(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Builds a synthetic level mesh with one water quad at `y = water_y`
    /// covering `[x0, x1] x [z0, z1]`, a vertical water face (must be ignored),
    /// and non-water geometry (must be ignored).
    fn synthetic_mesh(
        water_y: f32,
        x0: f32,
        x1: f32,
        z0: f32,
        z1: f32,
    ) -> (WorldMesh, Vec<MaterialBatch>) {
        // Vertex layout: pos(3) uv(2) normal(3) lm_uv(2).
        let mut vertices: Vec<f32> = Vec::new();
        let mut push = |p: [f32; 3]| {
            vertices.extend_from_slice(&[
                p[0], p[1], p[2], 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0,
            ]);
        };
        // 0..3: water quad (two triangles), facing up.
        push([x0, water_y, z0]);
        push([x1, water_y, z0]);
        push([x1, water_y, z1]);
        push([x0, water_y, z1]);
        // 4..6: vertical water wall (ignored by the horizontal filter).
        push([x0, water_y, z1]);
        push([x1, water_y, z1]);
        push([x1, water_y + 4.0, z1]);
        // 7..9: dry terrain triangle (non-water batch).
        push([x0, water_y + 1.0, z0]);
        push([x1, water_y + 1.0, z0]);
        push([x0, water_y + 1.0, z1]);
        let mut indices: Vec<u32> = vec![
            // water quad
            0, 1, 2, 0, 2, 3, // vertical water wall
            4, 5, 6, // dry terrain
            7, 8, 9,
        ];
        let _ = &mut indices;
        let mut batch = MaterialBatch::default();
        batch.water = true;
        batch.blend = WorldBlendMode::AlphaBlend;
        batch.index_start = 0;
        batch.index_count = 9; // 3 water triangles (quad 2 + wall 1)
        let mut dry = MaterialBatch::default();
        dry.index_start = 9;
        dry.index_count = 3;
        (
            WorldMesh { vertices, indices },
            vec![batch, dry],
        )
    }

    #[test]
    fn rasterizes_only_horizontal_water_triangles() {
        let (mesh, batches) = synthetic_mesh(-3.1, 0.0, 20.0, 10.0, 30.0);
        let f = WaterField::from_level(&mesh, &batches);
        assert!(!f.is_empty());
        // Two horizontal triangles of the quad; the wall and dry terrain are
        // skipped.
        assert_eq!(f.triangle_count(), 2);
        assert!(f.wet_cells() > 0);
        let (cx, cz, cells) = f.grid_dims();
        assert!(cx >= 20 && cz >= 20);
        assert_eq!(cells, cx as usize * cz as usize);
        // Inside the quad: the water height (average of three f32 corners).
        let y = f.surface_y(10.0, 20.0).expect("wet cell");
        assert!((y - (-3.1)).abs() < 1e-4, "{y}");
        // Outside the quad (dry cells): no surface.
        assert_eq!(f.surface_y(-5.0, 20.0), None);
        assert_eq!(f.surface_y(40.0, 20.0), None);
        assert_eq!(f.surface_y(10.0, -5.0), None);
        assert_eq!(f.surface_y(f32::NAN, 20.0), None);
        let b = f.bounds().expect("bounds");
        assert!((b[0] - 0.0).abs() < 1e-4 && (b[1] - 20.0).abs() < 1e-4);
        assert!((b[2] - 10.0).abs() < 1e-4 && (b[3] - 30.0).abs() < 1e-4);
        assert!(f.stats_line().contains("horizontal water triangles"));
    }

    #[test]
    fn empty_without_water_batches_or_horizontal_faces() {
        let (mesh, _) = synthetic_mesh(-3.1, 0.0, 20.0, 10.0, 30.0);
        assert!(WaterField::from_level(&mesh, &[]).is_empty());
        assert_eq!(WaterField::default().surface_y(1.0, 1.0), None);
        assert_eq!(WaterField::default().wade_speed_scale([0.0; 3]), 1.0);
        assert!(!WaterField::default().is_below_surface([0.0; 3], 0.0));
        // Water batch but only the vertical wall would stay empty; the
        // synthetic quad has horizontal faces, so check a non-alpha-blend
        // water batch (opaque water is not drawn by the water pass either).
        let mut batches = vec![MaterialBatch::default()];
        batches[0].water = true;
        batches[0].blend = WorldBlendMode::Opaque;
        batches[0].index_start = 0;
        batches[0].index_count = 9;
        assert!(WaterField::from_level(&mesh, &batches).is_empty());
    }

    #[test]
    fn wading_slows_only_when_feet_are_under_water() {
        let (mesh, batches) = synthetic_mesh(-3.1, 0.0, 20.0, 10.0, 30.0);
        let f = WaterField::from_level(&mesh, &batches);
        // Dry land / no water at that XZ.
        assert_eq!(f.wade_speed_scale([-5.0, -4.0, 20.0]), 1.0);
        // On the bank above the surface.
        assert_eq!(f.wade_speed_scale([10.0, -2.5, 20.0]), 1.0);
        // Ankle-deep inside the tolerance: no slowdown.
        assert_eq!(f.wade_speed_scale([10.0, -3.05, 20.0]), 1.0);
        // 0.3 m under: partial slowdown.
        let shallow = f.wade_speed_scale([10.0, -3.4, 20.0]);
        assert!(shallow < 1.0 && shallow > WATER_WADE_SPEED_SCALE, "{shallow}");
        // 1.5 m under: full wading slowdown (0.72).
        let deep = f.wade_speed_scale([10.0, -4.6, 20.0]);
        assert!((deep - WATER_WADE_SPEED_SCALE).abs() < 1e-5, "{deep}");
        // Submergence is monotonic in depth.
        assert!(f.submergence([10.0, -4.6, 20.0]) > f.submergence([10.0, -3.4, 20.0]));
        assert_eq!(f.submergence([10.0, -2.0, 20.0]), 0.0);
    }

    #[test]
    fn below_surface_culls_underwater_bases_only() {
        let (mesh, batches) = synthetic_mesh(-3.1, 0.0, 20.0, 10.0, 30.0);
        let f = WaterField::from_level(&mesh, &batches);
        // Grass rooted on the underwater terrain (1 m below the surface).
        assert!(f.is_below_surface([10.0, -4.1, 20.0], WATER_DETAIL_MARGIN));
        // Grass rooted slightly above the waterline on the bank: kept.
        assert!(!f.is_below_surface([10.0, -3.0, 20.0], WATER_DETAIL_MARGIN));
        // Exactly at the surface + margin: kept (base on the surface).
        assert!(!f.is_below_surface([10.0, -3.1 + 0.01, 20.0], WATER_DETAIL_MARGIN));
        // No water at that XZ: never culled.
        assert!(!f.is_below_surface([-5.0, -10.0, 20.0], WATER_DETAIL_MARGIN));
    }

    #[test]
    fn multiple_water_bodies_keep_the_higher_surface() {
        // A lower pond (-3.1) and an upper pool (+0.2) overlapping in XZ.
        let mut vertices: Vec<f32> = Vec::new();
        let mut push = |p: [f32; 3]| {
            vertices.extend_from_slice(&[p[0], p[1], p[2], 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0]);
        };
        for (y, x0, x1, z0, z1) in [
            (-3.1, 0.0, 10.0, 0.0, 10.0),
            (0.2, 4.0, 14.0, 4.0, 14.0),
        ] {
            push([x0, y, z0]);
            push([x1, y, z0]);
            push([x1, y, z1]);
            push([x0, y, z1]);
        }
        let indices: Vec<u32> = vec![0, 1, 2, 0, 2, 3, 4, 5, 6, 4, 6, 7];
        let mut batch = MaterialBatch::default();
        batch.water = true;
        batch.blend = WorldBlendMode::AlphaBlend;
        batch.index_start = 0;
        batch.index_count = 12;
        let f = WaterField::from_level(
            &WorldMesh { vertices, indices },
            std::slice::from_ref(&batch),
        );
        assert_eq!(f.triangle_count(), 4);
        let near = |got: Option<f32>, want: f32| {
            let v = got.expect("surface");
            assert!((v - want).abs() < 1e-4, "{v} != {want}");
        };
        // Overlap region keeps the higher surface; only lower pond region
        // keeps the lower one.
        near(f.surface_y(7.0, 7.0), 0.2);
        near(f.surface_y(1.0, 1.0), -3.1);
        // Upper-only region.
        near(f.surface_y(12.0, 12.0), 0.2);
    }

    /// Real factory level: the water field comes from the single
    /// `effects\water` batch and reports sane grid stats (skipped when the
    /// test root is missing).
    #[test]
    fn real_factory_water_field_has_surfaces() {
        const ROOT: &str = r"D:\Games\GlobalWarRust";
        if !std::path::Path::new(ROOT)
            .join("gamedata")
            .join("levels")
            .join("factory")
            .join("level")
            .exists()
        {
            eprintln!("skip: factory level is not present");
            return;
        }
        let t = Instant::now();
        let a = crate::level::load(ROOT, Some("factory")).expect("load factory");
        let load_ms = t.elapsed().as_secs_f64() * 1000.0;
        let f = &a.water;
        assert!(!f.is_empty(), "factory: no water surface field");
        assert!(f.triangle_count() > 0);
        assert!(f.wet_cells() > 0);
        let (cx, cz, cells) = f.grid_dims();
        assert!(cx > 0 && cz > 0 && cells == cx as usize * cz as usize);
        let b = f.bounds().expect("water bounds");
        assert!(b[0] < b[1] && b[2] < b[3]);
        // Query the centroid of the first horizontal water triangle of the
        // water batch: the grid must report a surface there.
        let stride = WORLD_VERTEX_FLOATS;
        let verts = &a.mesh.vertices;
        let vpos = |i: u32| {
            let base = i as usize * stride;
            [verts[base], verts[base + 1], verts[base + 2]]
        };
        let mut found = false;
        'outer: for batch in a.batches.iter().filter(|x| x.water) {
            let start = batch.index_start as usize;
            let end = (batch.index_start + batch.index_count) as usize;
            for tri in a.mesh.indices[start..end].chunks_exact(3) {
                let (pa, pb, pc) = (vpos(tri[0]), vpos(tri[1]), vpos(tri[2]));
                let u = [pb[0] - pa[0], pb[1] - pa[1], pb[2] - pa[2]];
                let v = [pc[0] - pa[0], pc[1] - pa[1], pc[2] - pa[2]];
                let ny = u[2] * v[0] - u[0] * v[2];
                let n = [
                    u[1] * v[2] - u[2] * v[1],
                    ny,
                    u[0] * v[1] - u[1] * v[0],
                ];
                let len = (n[0] * n[0] + n[1] * n[1] + n[2] * n[2]).sqrt();
                if len <= 1e-6 || (n[1] / len).abs() < WATER_HORIZONTAL_NY {
                    continue;
                }
                let cxw = (pa[0] + pb[0] + pc[0]) / 3.0;
                let czw = (pa[2] + pb[2] + pc[2]) / 3.0;
                let cyw = (pa[1] + pb[1] + pc[1]) / 3.0;
                match f.surface_y(cxw, czw) {
                    Some(s) => {
                        assert!(
                            (s - cyw).abs() < 0.05,
                            "centroid ({cxw:.1}, {czw:.1}): surface {s} vs {cyw}"
                        );
                        found = true;
                        break 'outer;
                    }
                    None => continue,
                }
            }
        }
        assert!(found, "no water triangle centroid found in the grid");
        eprintln!(
            "factory: {} | level load {:.1} ms",
            f.stats_line(),
            load_ms
        );
    }
}
