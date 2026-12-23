//! Bounds / sector hierarchy / frustum culling tests for `gwe-assets-xray`
//! (`R-1` prep): synthetic cases for the math and the hierarchy walk, plus
//! real `factory` / `labx8` levels when `D:\Games\GlobalWarRust` is present.

use std::path::PathBuf;

use gwe_assets::AssetRoot;
use gwe_assets_xray::bounds::{
    cull_visuals, cull_visuals_sphere, visible_batch_count, BoundsSource, Frustum, LevelBounds,
    VisualBounds,
};
use gwe_assets_xray::level::{
    GeomIndexBuffer, GeomVertexBuffer, LevelFile, LevelGeom, LevelSector, LevelVisual,
    VertexElement,
};
use gwe_assets_xray::ogf::{mt_type, OgfBufferRef, OgfFile, OgfGeomContainer, OgfHeader};

const DATA_INSTALL: &str = r"D:\Games\GlobalWarRust";

fn root() -> Option<AssetRoot> {
    let p = PathBuf::from(DATA_INSTALL);
    if p.join("gamedata").is_dir() {
        AssetRoot::open(p).ok()
    } else {
        None
    }
}

// ---------------------------------------------------------------------------
// Frustum math
// ---------------------------------------------------------------------------

#[test]
fn frustum_from_camera_culls_behind_beyond_and_outside() {
    // Camera at the origin looking down -Z, square aspect, 90 deg vertical FOV:
    // at |z| = 10 the half-extent is 10.
    let f = Frustum::from_camera([0.0, 0.0, 0.0], [0.0, 0.0, -1.0], [0.0, 1.0, 0.0], 90.0, 1.0, 1.0, 100.0);
    assert!(f.intersects_sphere([0.0, 0.0, -10.0], 1.0), "in front, inside the cone");
    assert!(!f.intersects_sphere([0.0, 0.0, 10.0], 1.0), "behind the camera");
    assert!(!f.intersects_sphere([0.0, 0.0, -200.0], 1.0), "beyond the far plane");
    assert!(!f.intersects_sphere([0.0, 0.0, -0.2], 0.1), "inside the near plane");
    assert!(f.intersects_sphere([9.0, 0.0, -10.0], 1.0), "touching the right plane");
    assert!(!f.intersects_sphere([12.0, 0.0, -10.0], 1.0), "completely right of the frustum");
    assert!(!f.intersects_sphere([0.0, 14.0, -10.0], 1.0), "completely above the frustum");

    // AABB: the positive-vertex test is exact (no false culls).
    assert!(f.intersects_aabb([8.0, -1.0, -11.0], [9.0, 1.0, -9.0]));
    assert!(!f.intersects_aabb([12.0, -1.0, -11.0], [14.0, 1.0, -9.0]));
    // Touching the right plane at its far corner keeps the box (conservative).
    assert!(f.intersects_aabb([11.0, -1.0, -11.0], [12.0, 1.0, -9.0]));
    assert!(!f.intersects_aabb([-1.0, -1.0, 1.0], [1.0, 1.0, 3.0]));
    // A box that contains the camera position crosses every plane but the near one.
    assert!(!f.intersects_aabb([-1.0, -1.0, 0.5], [1.0, 1.0, 2.0]));
    // A large box touching the frustum from outside is kept (conservative).
    assert!(f.intersects_aabb([-100.0, -100.0, -100.0], [100.0, 100.0, -50.0]));
}

#[test]
fn frustum_from_view_proj_matches_clip_volume() {
    // Identity view-projection: clip space == world space, D3D/wgpu volume
    // (-1..1 in x/y, 0..1 in z).
    let m = [
        [1.0, 0.0, 0.0, 0.0],
        [0.0, 1.0, 0.0, 0.0],
        [0.0, 0.0, 1.0, 0.0],
        [0.0, 0.0, 0.0, 1.0],
    ];
    let f = Frustum::from_view_proj(m);
    assert!(f.intersects_sphere([0.0, 0.0, 0.5], 0.05));
    assert!(!f.intersects_sphere([2.0, 0.0, 0.5], 0.05), "x > w");
    assert!(!f.intersects_sphere([0.0, -2.0, 0.5], 0.05), "y < -w");
    assert!(!f.intersects_sphere([0.0, 0.0, -0.1], 0.05), "z < 0");
    assert!(!f.intersects_sphere([0.0, 0.0, 1.2], 0.05), "z > w");
    assert!(f.intersects_aabb([-0.5, -0.5, 0.25], [0.5, 0.5, 0.75]));
    assert!(!f.intersects_aabb([1.5, -0.5, 0.25], [2.0, 0.5, 0.75]));
    // Plane normals are unit length.
    for p in &f.planes {
        let n = (p[0] * p[0] + p[1] * p[1] + p[2] * p[2]).sqrt();
        assert!((n - 1.0).abs() < 1e-5, "normal not normalized: {n}");
    }
}

// ---------------------------------------------------------------------------
// Sector assignment / bounds (synthetic `level` tables)
// ---------------------------------------------------------------------------

fn visual(vtype: u8, bbox: Option<([f32; 3], [f32; 3])>, links: Vec<u32>, index_count: u32) -> LevelVisual {
    let (bbox_min, bbox_max) = match bbox {
        Some((mn, mx)) => (mn, mx),
        None => ([0.0; 3], [0.0; 3]),
    };
    LevelVisual {
        vtype,
        shader_id: 1,
        vertex_count: index_count,
        index_count,
        container: None,
        swi_count: 0,
        ogf: OgfFile {
            header: OgfHeader {
                format_version: 4,
                vtype,
                shader_id: 1,
                bbox_min,
                bbox_max,
                bsphere: [0.0; 4],
            },
            children_links: links,
            ..Default::default()
        },
    }
}

fn synthetic_level() -> LevelFile {
    // visual 0: leaf of sector 0
    // visual 1: leaf shared by sector 0 and sector 1
    // visual 2: root of sector 0 (no geometry, zero box)
    // visual 3: root of sector 1 (has geometry of its own)
    // visual 4: leaf only of sector 1
    LevelFile {
        visuals: vec![
            visual(mt_type::MT_NORMAL, Some(([0.0, 0.0, 0.0], [1.0, 1.0, 1.0])), vec![], 30),
            visual(mt_type::MT_NORMAL, Some(([10.0, 0.0, 0.0], [12.0, 2.0, 2.0])), vec![], 60),
            visual(mt_type::MT_HIERRARHY, None, vec![0, 1], 0),
            visual(mt_type::MT_HIERRARHY, Some(([0.0, 0.0, 0.0], [4.0, 4.0, 4.0])), vec![1, 4], 3),
            visual(mt_type::MT_NORMAL, Some(([-5.0, -5.0, -5.0], [-4.0, -4.0, -4.0])), vec![], 90),
        ],
        sectors: vec![
            LevelSector { root_id: 2, portal_ids: vec![0, 1] },
            LevelSector { root_id: 3, portal_ids: vec![0] },
            LevelSector { root_id: 99, portal_ids: vec![] },
        ],
        ..Default::default()
    }
}

#[test]
fn sectors_are_resolved_through_children_links() {
    let level = synthetic_level();
    let lb = LevelBounds::compute(&level);
    assert_eq!(lb.visuals.len(), 5);
    let sector = |i: usize| lb.visuals[i].sector;
    assert_eq!(sector(0), Some(0));
    assert_eq!(sector(1), Some(0), "first sector that reaches the visual wins");
    assert_eq!(sector(2), Some(0));
    assert_eq!(sector(3), Some(1));
    assert_eq!(sector(4), Some(1));
    assert_eq!(lb.shared_visuals, 1, "visual 1 is also reached by sector 1");
    assert_eq!(lb.sectorless_visuals, 0);
    assert_eq!(lb.missing_sector_roots, 1, "sector 2 root 99 is out of range");
    assert_eq!(lb.no_bounds_visuals, 1, "root 2 has a zero header box");
    // Sector 0 = visuals 0, 1, 2 -> union [0,0,0]..[12,2,2].
    let s0 = &lb.sectors[0];
    assert!(s0.valid);
    assert_eq!(s0.root_visual, Some(2));
    assert_eq!(s0.min, [0.0, 0.0, 0.0]);
    assert_eq!(s0.max, [12.0, 2.0, 2.0]);
    assert_eq!(s0.visual_count, 3);
    assert_eq!(s0.triangle_count, 10 + 20);
    assert_eq!(s0.portal_count, 2);
    assert!((s0.radius - 0.5 * (144.0 + 4.0 + 4.0f32).sqrt()).abs() < 1e-3);
    // Sector 1 = visuals 3 and 4 (visual 1 was claimed by sector 0, the shared
    // leaf is counted once in `shared_visuals`) -> union [-5,-5,-5]..[4,4,4].
    let s1 = &lb.sectors[1];
    assert_eq!(s1.min, [-5.0, -5.0, -5.0]);
    assert_eq!(s1.max, [4.0, 4.0, 4.0]);
    assert_eq!(s1.visual_count, 2);
    assert_eq!(s1.triangle_count, 1 + 30);
    // Sector 2 has no valid root -> empty, invalid box.
    let s2 = &lb.sectors[2];
    assert!(!s2.valid);
    assert_eq!(s2.root_visual, None);
    assert_eq!(s2.visual_count, 0);
    assert_eq!(lb.total_triangles, 10 + 20 + 1 + 30);
}

fn bounds_at(min: [f32; 3], max: [f32; 3], id: u32, batch: Option<u32>, index_count: u32) -> VisualBounds {
    let center = [
        (min[0] + max[0]) * 0.5,
        (min[1] + max[1]) * 0.5,
        (min[2] + max[2]) * 0.5,
    ];
    let r = 0.5
        * ((max[0] - min[0]).powi(2) + (max[1] - min[1]).powi(2) + (max[2] - min[2]).powi(2)).sqrt();
    VisualBounds {
        visual: id,
        vtype: 0,
        shader_id: 1,
        min,
        max,
        center,
        radius: r,
        sector: Some(0),
        batch,
        index_count,
        source: BoundsSource::OgfHeader,
    }
}

#[test]
fn cull_visuals_filters_by_aabb_and_collects_batches() {
    let f = Frustum::from_camera([0.0, 0.0, 0.0], [0.0, 0.0, -1.0], [0.0, 1.0, 0.0], 90.0, 1.0, 1.0, 100.0);
    let bounds = vec![
        bounds_at([-1.0, -1.0, -11.0], [1.0, 1.0, -9.0], 0, Some(0), 30),   // visible
        bounds_at([-1.0, -1.0, 9.0], [1.0, 1.0, 11.0], 1, Some(1), 60),      // behind
        bounds_at([-1.0, -1.0, -11.0], [1.0, 1.0, -9.0], 2, Some(0), 90),    // visible, same batch
        bounds_at([-1.0, -1.0, -1.0], [1.0, 1.0, 1.0], 3, Some(2), 0),       // empty (no geometry)
        VisualBounds { source: BoundsSource::None, index_count: 12, ..bounds_at([0.0; 3], [0.0; 3], 4, Some(3), 12) },
    ];
    let mut out: Vec<u32> = Vec::new();
    let st = cull_visuals(&bounds, &f, &mut out);
    assert_eq!(st.tested, 5);
    assert_eq!(st.visible, 3, "0, 2 and the unbounded visual 4 stay visible");
    assert_eq!(st.culled, 1);
    assert_eq!(st.empty, 1);
    assert_eq!(st.unbounded, 1, "geometry without bounds is kept (conservative)");
    assert_eq!(out, vec![0, 2, 4]);
    assert_eq!(st.visible_triangles, 10 + 30 + 4);
    assert_eq!(st.total_triangles, 10 + 20 + 30 + 4);
    // Reused output buffer: same result, no growth.
    let cap = out.capacity();
    let st2 = cull_visuals(&bounds, &f, &mut out);
    assert_eq!(st2, st);
    assert_eq!(out.capacity(), cap);

    // Sphere variant (the AABB-derived sphere is bigger, so it keeps more).
    let st_sphere = cull_visuals_sphere(&bounds, &f, &mut out);
    assert_eq!(st_sphere.empty, 1);
    assert_eq!(st_sphere.unbounded, 1);
    assert!(st_sphere.visible >= st.visible);

    // Distinct material batches among the visible visuals: batch 0 (visuals 0,
    // 2), batch 3 (visual 4) -> 2 of 4.
    let mut scratch: Vec<u8> = Vec::new();
    let n = visible_batch_count(&bounds, &[0, 2, 4], 4, &mut scratch);
    assert_eq!(n, 2);
    let cap = scratch.capacity();
    assert_eq!(visible_batch_count(&bounds, &[1], 4, &mut scratch), 1);
    assert_eq!(scratch.capacity(), cap, "scratch is reused");
}

// ---------------------------------------------------------------------------
// Vertex cross-check (synthetic `level.geom`)
// ---------------------------------------------------------------------------

fn pos_decl() -> Vec<VertexElement> {
    vec![
        VertexElement { stream: 0, offset: 0, type_: 2, method: 0, usage: 0, usage_index: 0 }, // FLOAT3 POSITION
        VertexElement { stream: 0xff, offset: 0, type_: 7, method: 0, usage: 0, usage_index: 0 }, // D3DDECL_END
    ]
}

fn vb_with_positions(positions: &[[f32; 3]]) -> GeomVertexBuffer {
    let mut raw = Vec::with_capacity(positions.len() * 12);
    for p in positions {
        for v in p {
            raw.extend_from_slice(&v.to_le_bytes());
        }
    }
    GeomVertexBuffer {
        decl: pos_decl(),
        vertex_count: positions.len() as u32,
        vertex_size: 12,
        raw,
    }
}

fn ib(indices: &[u16]) -> GeomIndexBuffer {
    let mut raw = Vec::with_capacity(indices.len() * 2);
    for i in indices {
        raw.extend_from_slice(&i.to_le_bytes());
    }
    GeomIndexBuffer {
        index_count: indices.len() as u32,
        raw,
    }
}

#[test]
fn vertex_check_uses_index_buffer_and_vertex_base() {
    // 6 vertices: 0..2 far from origin (x ~ 100), 3..5 near the origin.
    let positions = [
        [100.0, 0.0, 0.0],
        [101.0, 1.0, 0.0],
        [100.0, 1.0, 1.0],
        [0.0, 0.0, 0.0],
        [1.0, 1.0, 1.0],
        [2.0, 2.0, 2.0],
    ];
    let geom = LevelGeom {
        vertex_buffers: vec![vb_with_positions(&positions)],
        index_buffers: vec![ib(&[0, 1, 2, 3, 4, 5])],
        ..Default::default()
    };
    // Visual 0 draws indices [0..3) at vertex base 0 -> box 100..101 (header ok).
    // Visual 1 draws indices [3..6) at vertex base 0 -> box 0..2 (header ok).
    // Visual 2 draws indices [0..3) but its header box covers only half of the
    // geometry -> expanded from the vertices.
    // Visual 3 draws indices [0..3) at vertex base 3 (D3D BaseVertexIndex) ->
    // the vertices are 3, 4, 5 (box 0..2), not 0, 1, 2 -> expanded.
    let mk = |header: ([f32; 3], [f32; 3]), ibase: u32, icount: u32, vbase: u32| LevelVisual {
        vtype: mt_type::MT_NORMAL,
        shader_id: 1,
        vertex_count: icount,
        index_count: icount,
        container: Some(OgfGeomContainer {
            vertex: OgfBufferRef { id: 0, base: vbase, count: 6 },
            index: OgfBufferRef { id: 0, base: ibase, count: icount },
        }),
        swi_count: 0,
        ogf: OgfFile {
            header: OgfHeader {
                format_version: 4,
                vtype: mt_type::MT_NORMAL,
                shader_id: 1,
                bbox_min: header.0,
                bbox_max: header.1,
                bsphere: [0.0; 4],
            },
            ..Default::default()
        },
    };
    let level = LevelFile {
        visuals: vec![
            mk(([99.5, -0.5, -0.5], [101.5, 1.5, 1.5]), 0, 3, 0),
            mk(([0.0, 0.0, 0.0], [2.0, 2.0, 2.0]), 3, 3, 0),
            mk(([100.0, 0.0, 0.0], [100.5, 1.0, 1.0]), 0, 3, 0),
            mk(([0.0, 0.0, 0.0], [0.1, 0.1, 0.1]), 0, 3, 3),
        ],
        ..Default::default()
    };
    let mut lb = LevelBounds::compute(&level);
    let before: Vec<VisualBounds> = lb.visuals.clone();
    let st = lb.verify_with_vertices(&level, &geom);
    assert_eq!(st.checked, 4);
    assert_eq!(st.skipped, 0);
    assert_eq!(st.header_ok, 2, "visuals 0 and 1 already cover their vertices");
    assert_eq!(st.replaced, 2, "visuals 2 and 3 are expanded");
    assert_eq!(st.vertices, 12, "3 indices per visual");
    // Visuals 0 and 1 keep the header box.
    assert_eq!(lb.visuals[0].source, BoundsSource::OgfHeader);
    assert_eq!(lb.visuals[0].min, before[0].min);
    assert_eq!(lb.visuals[1].source, BoundsSource::OgfHeader);
    // Visual 2: header covered x 100..100.5 but the vertices span 100..101.
    assert_eq!(lb.visuals[2].source, BoundsSource::Vertices);
    assert_eq!(lb.visuals[2].min, [100.0, 0.0, 0.0]);
    assert_eq!(lb.visuals[2].max, [101.0, 1.0, 1.0]);
    // Visual 3: vertex base 3 -> vertices 3..5 (box 0..2), not 0..2's 100..101.
    assert_eq!(lb.visuals[3].source, BoundsSource::Vertices);
    assert_eq!(lb.visuals[3].min, [0.0, 0.0, 0.0]);
    assert_eq!(lb.visuals[3].max, [2.0, 2.0, 2.0]);
}

#[test]
fn vertex_check_skips_tree_visuals() {
    // Tree visuals store local-space vertices placed by `OGF_TREEDEF2`; the
    // header box is already world space and must not be "expanded".
    let positions = [[0.0, 0.0, 0.0], [1.0, 1.0, 1.0], [2.0, 2.0, 2.0]];
    let geom = LevelGeom {
        vertex_buffers: vec![vb_with_positions(&positions)],
        index_buffers: vec![ib(&[0, 1, 2])],
        ..Default::default()
    };
    let mut tree = visual(
        mt_type::MT_TREE_ST,
        Some(([200.0, 0.0, 0.0], [210.0, 10.0, 10.0])),
        vec![],
        3,
    );
    tree.container = Some(OgfGeomContainer {
        vertex: OgfBufferRef { id: 0, base: 0, count: 3 },
        index: OgfBufferRef { id: 0, base: 0, count: 3 },
    });
    let level = LevelFile { visuals: vec![tree], ..Default::default() };
    let mut lb = LevelBounds::compute(&level);
    let before = lb.visuals[0];
    let st = lb.verify_with_vertices(&level, &geom);
    assert_eq!(st.local_space, 1);
    assert_eq!(st.checked, 0);
    assert_eq!(st.replaced, 0);
    assert_eq!(lb.visuals[0].min, before.min);
    assert_eq!(lb.visuals[0].max, before.max);
    assert_eq!(lb.visuals[0].source, BoundsSource::OgfHeader);
}

// ---------------------------------------------------------------------------
// Real levels
// ---------------------------------------------------------------------------

#[test]
fn real_level_sectors_bounds_and_culling() {
    let Some(root) = root() else {
        eprintln!("skip: {} not present", DATA_INSTALL);
        return;
    };
    for (name, min_visuals, min_sectors, min_portals) in
        [("factory", 10_000usize, 15usize, 300usize), ("labx8", 900, 30, 40)]
    {
        let vp = format!("levels/{name}/level");
        if !root.exists(&vp) {
            continue;
        }
        let level = LevelFile::parse(&root.read(&vp).unwrap()).unwrap();
        let lb = LevelBounds::compute(&level);
        assert_eq!(lb.visuals.len(), level.visuals.len(), "{name}: one record per visual");
        assert!(level.visuals.len() >= min_visuals, "{name}: {} visuals", level.visuals.len());
        assert!(level.sectors.len() >= min_sectors, "{name}: {} sectors", level.sectors.len());
        assert!(level.portals.len() >= min_portals, "{name}: {} portals", level.portals.len());
        assert_eq!(lb.sectorless_visuals, 0, "{name}: every visual is reachable from a sector root");
        assert_eq!(lb.missing_sector_roots, 0, "{name}: all sector roots exist");
        assert_eq!(lb.no_bounds_visuals, 0, "{name}: every visual has a usable header box");
        assert_eq!(lb.visuals.iter().filter(|v| v.sector.is_none()).count(), 0);
        // Portals: vector range sane, sectors in range, box finite.
        for (pi, p) in level.portals.iter().enumerate() {
            assert!((3..=6).contains(&p.vertex_count), "{name}: portal {pi} vertices {}", p.vertex_count);
            assert!((p.sector_front as usize) < level.sectors.len());
            assert!((p.sector_back as usize) < level.sectors.len());
            assert!(p.radius.is_finite() && p.radius >= 0.0);
            assert!(p.polygon().iter().all(|v| v.iter().all(|c| c.is_finite())));
        }
        // Sector boxes: all valid, every portal id inside the portal table.
        for s in &lb.sectors {
            assert!(s.valid, "{name}: sector {} has a valid box", s.sector);
            assert!(s.visual_count > 0, "{name}: sector {} has visuals", s.sector);
            assert!(s.radius.is_finite() && s.radius > 0.0);
            let lsec = &level.sectors[s.sector as usize];
            assert!(lsec.portal_ids.iter().all(|&p| (p as usize) < level.portals.len()));
        }
        // Every visual box is inside its sector box.
        for v in &lb.visuals {
            let s = &lb.sectors[v.sector.unwrap() as usize];
            assert!(v.min[0] >= s.min[0] - 1e-3 && v.max[0] <= s.max[0] + 1e-3);
            assert!(v.min[1] >= s.min[1] - 1e-3 && v.max[1] <= s.max[1] + 1e-3);
            assert!(v.min[2] >= s.min[2] - 1e-3 && v.max[2] <= s.max[2] + 1e-3);
        }
        // Frustum culling from the middle of the level actually rejects work.
        let (umin, umax) = lb.union_aabb().unwrap();
        let eye = [
            (umin[0] + umax[0]) * 0.5,
            umin[1] + 1.7,
            (umin[2] + umax[2]) * 0.5,
        ];
        let r = 0.5
            * ((umax[0] - umin[0]).powi(2) + (umax[1] - umin[1]).powi(2) + (umax[2] - umin[2]).powi(2))
                .sqrt();
        let frustum = Frustum::from_camera(eye, [1.0, 0.0, 0.0], [0.0, 1.0, 0.0], 68.0, 16.0 / 9.0, 0.1, r * 12.0);
        let mut out: Vec<u32> = Vec::new();
        let st = cull_visuals(&lb.visuals, &frustum, &mut out);
        assert!(st.visible > 0, "{name}: something is visible");
        assert!(st.culled > 0, "{name}: some visuals are culled");
        assert!(st.visible < st.visible + st.culled);
        assert!(st.visible_triangles < st.total_triangles);
        assert_eq!(st.empty + st.visible + st.culled, st.tested);
        assert_eq!(st.unbounded, 0, "{name}: no unbounded geometry visuals");
        assert_eq!(out.len() as u32, st.visible);
        assert!(out.iter().all(|&v| (v as usize) < lb.visuals.len()));
        // Same input -> same output.
        let mut out2: Vec<u32> = Vec::new();
        let st2 = cull_visuals(&lb.visuals, &frustum, &mut out2);
        assert_eq!(st, st2);
        assert_eq!(out, out2);
        // Sphere test is more conservative than the exact AABB test.
        let mut out3: Vec<u32> = Vec::new();
        let st3 = cull_visuals_sphere(&lb.visuals, &frustum, &mut out3);
        assert!(st3.visible >= st.visible);
        // Bounds computed from the OGF headers alone: `level.bounds()` agrees.
        assert_eq!(level.bounds().visuals.len(), lb.visuals.len());
        assert_eq!(level.visual_bounds().len(), level.visuals.len());
    }
}

#[test]
fn real_level_header_boxes_cover_the_vertices() {
    let Some(root) = root() else {
        eprintln!("skip: {} not present", DATA_INSTALL);
        return;
    };
    // labx8 has no tree visuals, so every geometry visual is cross-checked.
    let vp = "levels/labx8/level.geom";
    if !root.exists(vp) {
        eprintln!("skip: {vp} not present");
        return;
    }
    let level = LevelFile::parse(&root.read("levels/labx8/level").unwrap()).unwrap();
    let geom = LevelGeom::parse(&root.read(vp).unwrap()).unwrap();
    let mut lb = LevelBounds::compute(&level);
    let header_radius: Vec<f32> = lb.visuals.iter().map(|v| v.radius).collect();
    let st = lb.verify_with_vertices(&level, &geom);
    assert!(st.checked > 500, "checked {} visuals", st.checked);
    assert_eq!(st.replaced, 0, "OGF header boxes already cover the geometry");
    assert_eq!(st.local_space, 0, "labx8 has no tree visuals");
    assert_eq!(st.checked + st.skipped, level.visuals.len() as u32);
    assert!(st.vertices > 100_000);
    for (i, v) in lb.visuals.iter().enumerate() {
        assert_eq!(v.radius, header_radius[i], "visual {i} bounds unchanged");
        assert_eq!(v.source, BoundsSource::OgfHeader);
    }
}
