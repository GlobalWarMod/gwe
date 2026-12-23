//! Sector / portal graph + conservative portal culling tests (`R-1`):
//! synthetic levels for the geometry/algorithm edge cases plus real
//! `labx8` / `factory` levels when `D:\Games\GlobalWarRust` is present.

use std::path::PathBuf;

use gwe_assets_xray::bounds::{cull_visuals, Frustum, LevelBounds};
use gwe_assets_xray::level::{
    LevelFile, LevelPortal, LevelSector, LevelVisual,
};
use gwe_assets_xray::ogf::{mt_type, OgfFile, OgfHeader};
use gwe_assets_xray::portal::{
    visible_visuals, PortalCamera, PortalCuller, SectorGraph,
};

const DATA_INSTALL: &str = r"D:\Games\GlobalWarRust";
const ASPECT: f32 = 16.0 / 9.0;

fn leaf(bmin: [f32; 3], bmax: [f32; 3], index_count: u32) -> LevelVisual {
    LevelVisual {
        vtype: mt_type::MT_NORMAL,
        shader_id: 1,
        vertex_count: index_count,
        index_count,
        container: None,
        swi_count: 0,
        ogf: OgfFile {
            header: OgfHeader {
                format_version: 4,
                vtype: mt_type::MT_NORMAL,
                shader_id: 1,
                bbox_min: bmin,
                bbox_max: bmax,
                bsphere: [0.0; 4],
            },
            ..Default::default()
        },
    }
}

fn root(children: Vec<u32>) -> LevelVisual {
    LevelVisual {
        vtype: mt_type::MT_HIERRARHY,
        shader_id: 1,
        vertex_count: 0,
        index_count: 0,
        container: None,
        swi_count: 0,
        ogf: OgfFile {
            header: OgfHeader {
                format_version: 4,
                vtype: mt_type::MT_HIERRARHY,
                shader_id: 1,
                bbox_min: [0.0; 3],
                bbox_max: [0.0; 3],
                bsphere: [0.0; 4],
            },
            children_links: children,
            ..Default::default()
        },
    }
}

fn portal(front: u16, back: u16, verts: &[[f32; 3]]) -> LevelPortal {
    let mut vertices = [[0.0f32; 3]; 6];
    let n = verts.len().min(6);
    vertices[..n].copy_from_slice(&verts[..n]);
    let mut sum = [0.0f32; 3];
    for v in &verts[..n] {
        for k in 0..3 {
            sum[k] += v[k];
        }
    }
    let center = if n > 0 {
        [sum[0] / n as f32, sum[1] / n as f32, sum[2] / n as f32]
    } else {
        [0.0; 3]
    };
    let mut radius = 0.0f32;
    for v in &verts[..n] {
        let d = [v[0] - center[0], v[1] - center[1], v[2] - center[2]];
        radius = radius.max((d[0] * d[0] + d[1] * d[1] + d[2] * d[2]).sqrt());
    }
    LevelPortal {
        sector_front: front,
        sector_back: back,
        vertices,
        vertex_count: n as u8,
        center,
        radius,
    }
}

fn quad_z(z: f32, x0: f32, x1: f32, y0: f32, y1: f32) -> Vec<[f32; 3]> {
    vec![
        [x0, y0, z],
        [x1, y0, z],
        [x1, y1, z],
        [x0, y1, z],
    ]
}

/// Four rooms in a chain along -Z connected by three portals.
/// Room A x[-3,3] y[-1,3] z[-10,0], B z[-20,-10], C z[-30,-20], D z[-40,-30].
/// Room triangles: A 30, B 60, C 90, D 120.
fn chain_level() -> LevelFile {
    let mut level = LevelFile {
        visuals: vec![
            root(vec![1]),
            leaf([-3.0, -1.0, -10.0], [3.0, 3.0, 0.0], 30),
            root(vec![3]),
            leaf([-3.0, -1.0, -20.0], [3.0, 3.0, -10.0], 60),
            root(vec![5]),
            leaf([-3.0, -1.0, -30.0], [3.0, 3.0, -20.0], 90),
            root(vec![7]),
            leaf([-3.0, -1.0, -40.0], [3.0, 3.0, -30.0], 120),
        ],
        sectors: vec![
            LevelSector { root_id: 0, portal_ids: vec![0] },
            LevelSector { root_id: 2, portal_ids: vec![0, 1] },
            LevelSector { root_id: 4, portal_ids: vec![1, 2] },
            LevelSector { root_id: 6, portal_ids: vec![2] },
        ],
        portals: vec![
            portal(0, 1, &quad_z(-10.0, -1.0, 1.0, 0.0, 2.0)),
            portal(1, 2, &quad_z(-20.0, -1.0, 1.0, 0.0, 2.0)),
            portal(2, 3, &quad_z(-30.0, -2.0, 2.0, 0.0, 2.0)),
        ],
        ..Default::default()
    };
    // Keep the `portal_ids` of every sector loaded.
    level.portals_len = Some(level.portals.len() * LevelPortal::RECORD_SIZE);
    level
}

fn cam(pos: [f32; 3], forward: [f32; 3], fov: f32) -> PortalCamera {
    PortalCamera {
        position: pos,
        forward,
        up: [0.0, 1.0, 0.0],
        fov_y_deg: fov,
        aspect: ASPECT,
        near: 0.05,
        far: 500.0,
    }
}

fn yaw_cam(pos: [f32; 3], yaw_deg: f32, fov: f32) -> PortalCamera {
    let a = yaw_deg.to_radians();
    cam(pos, [a.sin(), 0.0, -a.cos()], fov)
}

// ---------------------------------------------------------------------------
// Synthetic graph / sector lookup
// ---------------------------------------------------------------------------

#[test]
fn synthetic_chain_graph_and_sector_lookup() {
    let level = chain_level();
    let bounds = LevelBounds::compute(&level);
    let graph = SectorGraph::build(&level, &bounds);
    assert_eq!(graph.sectors.len(), 4);
    assert_eq!(graph.portals.len(), 3);
    assert_eq!(graph.stats.sectors, 4);
    assert_eq!(graph.stats.portals, 3);
    assert_eq!(graph.stats.valid_portals, 3);
    assert_eq!(graph.stats.degenerate_portals, 0);
    assert_eq!(graph.stats.bad_sector_portals, 0);
    assert_eq!(graph.stats.sector_portal_ids_out_of_range, 0);
    assert_eq!(graph.stats.sector_portal_ids_mismatch, 0);
    assert_eq!(graph.stats.unlisted_portals, 0);
    assert_eq!(graph.stats.duplicate_portal_refs, 0);
    assert_eq!(graph.stats.components, 1);
    assert_eq!(graph.stats.isolated_sectors, 0);
    assert_eq!(graph.stats.sectorless_visuals, 0);
    // Sector adjacency: sector 0 -> portal 0 to 1, etc.
    assert_eq!(graph.sectors[0].portals.len(), 1);
    assert_eq!(graph.sectors[0].portals[0].peer, 1);
    assert_eq!(graph.sectors[1].portals.len(), 2);
    assert_eq!(graph.sectors[3].portals.len(), 1);
    assert_eq!(graph.sectors[3].portals[0].peer, 2);
    // Visuals per sector: root + room leaf.
    assert_eq!(graph.sectors[0].visuals, vec![0, 1]);
    assert_eq!(graph.sectors[2].visuals, vec![4, 5]);
    // Sector lookup.
    assert_eq!(graph.sector_at([0.0, 1.0, -1.0]), Some(0));
    assert_eq!(graph.sector_at([0.0, 1.0, -15.0]), Some(1));
    assert_eq!(graph.sector_at([0.0, 1.0, -25.0]), Some(2));
    assert_eq!(graph.sector_at([0.0, 1.0, -35.0]), Some(3));
    assert_eq!(graph.sector_at([0.0, 1.0, -45.0]), None, "outside all rooms");
    assert_eq!(graph.sector_at([f32::NAN, 0.0, 0.0]), None);
}

#[test]
fn sector_at_prefers_smallest_box() {
    // Sector 0: huge "outdoor" box; sector 1: small room inside it.
    let level = LevelFile {
        visuals: vec![
            root(vec![1]),
            leaf([-100.0, -100.0, -100.0], [100.0, 100.0, 100.0], 30),
            root(vec![3]),
            leaf([-3.0, -1.0, -10.0], [3.0, 3.0, 0.0], 30),
        ],
        sectors: vec![
            LevelSector { root_id: 0, portal_ids: vec![0] },
            LevelSector { root_id: 2, portal_ids: vec![0] },
        ],
        portals: vec![portal(0, 1, &quad_z(-10.0, -1.0, 1.0, 0.0, 2.0))],
        ..Default::default()
    };
    let bounds = LevelBounds::compute(&level);
    let graph = SectorGraph::build(&level, &bounds);
    assert_eq!(graph.sector_at([0.0, 1.0, -5.0]), Some(1), "room wins over the huge box");
    assert_eq!(graph.sector_at([50.0, 1.0, -5.0]), Some(0), "only the huge box contains it");
    assert_eq!(graph.sector_at([200.0, 1.0, -5.0]), None);
}

#[test]
fn graph_validation_counts_bad_and_degenerate_portals() {
    let level = LevelFile {
        visuals: vec![
            root(vec![1]),
            leaf([0.0, 0.0, 0.0], [1.0, 1.0, 1.0], 3),
            root(vec![3]),
            leaf([10.0, 0.0, 0.0], [11.0, 1.0, 1.0], 3),
            root(vec![5]),
            leaf([20.0, 0.0, 0.0], [21.0, 1.0, 1.0], 3),
        ],
        sectors: vec![
            // duplicate portal id 0 and an out-of-range id 99
            LevelSector { root_id: 0, portal_ids: vec![0, 0, 99] },
            LevelSector { root_id: 2, portal_ids: vec![0, 2] },
            // lists portal 1 (whose sectors are bad) -> mismatch; portal 2 unlisted
            LevelSector { root_id: 4, portal_ids: vec![1] },
        ],
        portals: vec![
            // 0: valid between 0 and 1
            portal(0, 1, &quad_z(0.0, 0.0, 1.0, 0.0, 1.0)),
            // 1: bad sector refs
            portal(99, 98, &quad_z(0.0, 0.0, 1.0, 0.0, 1.0)),
            // 2: valid sector refs (1, 2) but only 2 vertices (degenerate)
            portal(1, 2, &[[10.0, 0.0, 0.0], [10.0, 1.0, 0.0]]),
        ],
        ..Default::default()
    };
    let bounds = LevelBounds::compute(&level);
    let graph = SectorGraph::build(&level, &bounds);
    let s = graph.stats;
    assert_eq!(s.portals, 3);
    assert_eq!(s.valid_portals, 2, "portal 1 geometry is valid, its sector refs are not");
    assert_eq!(s.degenerate_portals, 1);
    assert_eq!(s.bad_sector_portals, 1);
    assert_eq!(s.sector_portal_ids_out_of_range, 1);
    assert_eq!(s.duplicate_portal_refs, 1);
    assert_eq!(s.sector_portal_ids_mismatch, 1);
    assert_eq!(s.unlisted_portals, 0, "portal 2 is listed by sector 1");
    assert!(graph.portals[1].sectors_ok == false);
    assert!(graph.portals[2].geometry_ok == false);
    // Bad-sector portal adds no adjacency edge.
    assert_eq!(graph.sectors[0].portals.len(), 1);
    assert_eq!(graph.sectors[2].portals.len(), 1);
    assert_eq!(graph.sectors[2].portals[0].peer, 1);
}

// ---------------------------------------------------------------------------
// Synthetic portal traversal
// ---------------------------------------------------------------------------

#[test]
fn chain_of_rooms_all_visible_through_portals() {
    let level = chain_level();
    let bounds = LevelBounds::compute(&level);
    let graph = SectorGraph::build(&level, &bounds);
    let mut culler = PortalCuller::new(&graph);
    let camera = yaw_cam([0.0, 1.0, -1.0], 0.0, 68.0);
    let visible = culler.visible_sectors(&camera).to_vec();
    assert_eq!(visible, vec![0, 1, 2, 3]);
    let st = culler.stats();
    assert_eq!(st.start_sector, Some(0));
    assert!(!st.fallback_all);
    assert_eq!(st.sectors_visible, 4);
    assert!(st.portals_tested >= 3);
    assert!(st.portals_visible >= 3);
    assert_eq!(st.portals_culled, 0, "every chain portal opens forward");
    assert_eq!(st.max_depth, 3);
    assert!(st.max_planes > 6);
    // Determinism: repeated queries give the same sorted set.
    for _ in 0..3 {
        assert_eq!(culler.visible_sectors(&camera), &visible[..]);
    }
}

#[test]
fn portal_outside_portal_beam_culls_the_room_behind_it() {
    // Move the C->D portal outside the cone of A->B and B->C: sector 3 is
    // behind that portal and must be culled, even though its AABB is inside
    // the camera frustum.
    let mut level = chain_level();
    level.portals[2] = portal(2, 3, &quad_z(-30.0, 3.0, 4.0, 0.0, 2.0));
    let bounds = LevelBounds::compute(&level);
    let graph = SectorGraph::build(&level, &bounds);
    let mut culler = PortalCuller::new(&graph);
    let camera = yaw_cam([0.0, 1.0, -1.0], 0.0, 68.0);
    let visible = culler.visible_sectors(&camera).to_vec();
    assert_eq!(visible, vec![0, 1, 2], "D behind an off-beam portal is culled");
    assert!(culler.stats().portals_culled >= 1);

    // Frustum-only still sees room D (visual 7): portal culling wins here.
    let frustum = Frustum::from_camera(
        camera.position,
        camera.forward,
        camera.up,
        camera.fov_y_deg,
        camera.aspect,
        camera.near,
        camera.far,
    );
    let mut frustum_vis: Vec<u32> = Vec::new();
    let fst = cull_visuals(&bounds.visuals, &frustum, &mut frustum_vis);
    assert!(frustum_vis.contains(&7), "room D passes the frustum alone");
    let mut portal_vis: Vec<u32> = Vec::new();
    let pst = visible_visuals(&graph, &bounds, &visible, Some(&frustum), &mut portal_vis);
    assert!(!portal_vis.contains(&7));
    // Sector visuals: A(1) index 30 -> 10 tris, B(3) 60 -> 20, C(5) 90 -> 30.
    assert_eq!(pst.visible, 3);
    assert_eq!(pst.triangles, 10 + 20 + 30);
    // Frustum-only: all four rooms A..D -> 10 + 20 + 30 + 40 = 100 tris.
    assert_eq!(fst.visible_triangles, 100);
    assert!(pst.triangles < fst.visible_triangles);
}

#[test]
fn portal_partially_covered_by_another_is_still_visible() {
    // C->D portal overlaps the A->B->C beam only partially (x in [1, 2] vs
    // beam half-width ~1.53 at z=-30): the clipped polygon is non-empty, so
    // sector 3 stays visible (conservative).
    let mut level = chain_level();
    level.portals[2] = portal(2, 3, &quad_z(-30.0, 1.0, 2.0, 0.0, 2.0));
    let bounds = LevelBounds::compute(&level);
    let graph = SectorGraph::build(&level, &bounds);
    let mut culler = PortalCuller::new(&graph);
    let camera = yaw_cam([0.0, 1.0, -1.0], 0.0, 68.0);
    assert_eq!(culler.visible_sectors(&camera), &[0, 1, 2, 3]);
}

#[test]
fn portal_behind_the_camera_is_culled() {
    let level = chain_level();
    let bounds = LevelBounds::compute(&level);
    let graph = SectorGraph::build(&level, &bounds);
    let mut culler = PortalCuller::new(&graph);
    let camera = cam([0.0, 1.0, -1.0], [0.0, 0.0, 1.0], 68.0);
    assert_eq!(culler.visible_sectors(&camera), &[0]);
    assert!(culler.stats().portals_culled >= 1);
}

#[test]
fn portal_outside_the_field_of_view_is_culled() {
    let level = chain_level();
    let bounds = LevelBounds::compute(&level);
    let graph = SectorGraph::build(&level, &bounds);
    let mut culler = PortalCuller::new(&graph);
    // Yaw 60 deg: the A->B portal spans ~[54, 66] deg, outside the horizontal
    // half-FOV (~50 deg at 68 deg vertical, 16:9).
    let camera = yaw_cam([0.0, 1.0, -1.0], 60.0, 68.0);
    let visible = culler.visible_sectors(&camera).to_vec();
    assert_eq!(visible, vec![0]);
    assert!(culler.stats().portals_culled >= 1);
    // Looking straight ahead the same portal is visible.
    let camera = yaw_cam([0.0, 1.0, -1.0], 0.0, 68.0);
    assert_eq!(culler.visible_sectors(&camera), &[0, 1, 2, 3]);
}

#[test]
fn degenerate_portals_are_crossed_conservatively() {
    // 0-vertex and 2-vertex portals between rooms A and B: even looking away
    // from the portal, sector 1 stays visible (cannot reason about geometry).
    for verts in [vec![], vec![[10.0, 0.0, -10.0], [10.0, 1.0, -10.0]]] {
        let level = LevelFile {
            visuals: vec![
                root(vec![1]),
                leaf([-3.0, -1.0, -10.0], [3.0, 3.0, 0.0], 30),
                root(vec![3]),
                leaf([-3.0, -1.0, -20.0], [3.0, 3.0, -10.0], 60),
            ],
            sectors: vec![
                LevelSector { root_id: 0, portal_ids: vec![0] },
                LevelSector { root_id: 2, portal_ids: vec![0] },
            ],
            portals: vec![portal(0, 1, &verts)],
            ..Default::default()
        };
        let bounds = LevelBounds::compute(&level);
        let graph = SectorGraph::build(&level, &bounds);
        assert_eq!(graph.stats.degenerate_portals, 1);
        let mut culler = PortalCuller::new(&graph);
        let camera = cam([0.0, 1.0, -1.0], [0.0, 0.0, 1.0], 68.0);
        assert_eq!(
            culler.visible_sectors(&camera),
            &[0, 1],
            "degenerate portal keeps the peer visible"
        );
        assert!(culler.stats().portals_degenerate >= 1);
    }
}

#[test]
fn camera_outside_all_sectors_returns_every_sector() {
    let level = chain_level();
    let bounds = LevelBounds::compute(&level);
    let graph = SectorGraph::build(&level, &bounds);
    let mut culler = PortalCuller::new(&graph);
    let camera = yaw_cam([0.0, 1.0, -500.0], 0.0, 68.0);
    let visible = culler.visible_sectors(&camera).to_vec();
    assert_eq!(visible, vec![0, 1, 2, 3]);
    let st = culler.stats();
    assert!(st.fallback_all);
    assert_eq!(st.start_sector, None);
    assert_eq!(st.sectors_visible, 4);
}

#[test]
fn visible_visuals_keeps_sectorless_and_applies_frustum() {
    let level = LevelFile {
        visuals: vec![
            root(vec![1]),
            leaf([-3.0, -1.0, -10.0], [3.0, 3.0, 0.0], 30),
            // Not reachable from any sector root: sectorless.
            leaf([50.0, 50.0, 50.0], [51.0, 51.0, 51.0], 45),
        ],
        sectors: vec![LevelSector { root_id: 0, portal_ids: vec![] }],
        ..Default::default()
    };
    let bounds = LevelBounds::compute(&level);
    let graph = SectorGraph::build(&level, &bounds);
    assert_eq!(graph.stats.sectorless_visuals, 1);
    assert_eq!(graph.sectorless, vec![2]);
    let mut out: Vec<u32> = Vec::new();
    let st = visible_visuals(&graph, &bounds, &[0], None, &mut out);
    assert!(out.contains(&1));
    assert!(out.contains(&2), "sectorless visual is kept without a frustum");
    assert_eq!(st.triangles, 10 + 15);
    // With a frustum looking down -Z from inside room A the sectorless
    // visual at +50..+51 is culled.
    let frustum = Frustum::from_camera(
        [0.0, 1.0, -1.0],
        [0.0, 0.0, -1.0],
        [0.0, 1.0, 0.0],
        68.0,
        ASPECT,
        0.05,
        500.0,
    );
    let st = visible_visuals(&graph, &bounds, &[0], Some(&frustum), &mut out);
    assert!(!out.contains(&2));
    assert_eq!(out, vec![1]);
    assert_eq!(st.triangles, 10);
    assert_eq!(st.frustum_culled, 1);
    // Unknown sector ids do not panic.
    let st = visible_visuals(&graph, &bounds, &[99, 0], None, &mut out);
    assert!(st.visible > 0);
}

// ---------------------------------------------------------------------------
// Real levels (labx8 / factory)
// ---------------------------------------------------------------------------

fn load_real(name: &str) -> Option<(LevelFile, LevelBounds, SectorGraph)> {
    let path = PathBuf::from(DATA_INSTALL)
        .join("gamedata")
        .join("levels")
        .join(name)
        .join("level");
    let bytes = std::fs::read(&path).ok()?;
    let level = LevelFile::parse(&bytes).ok()?;
    let bounds = LevelBounds::compute(&level);
    let graph = SectorGraph::build(&level, &bounds);
    Some((level, bounds, graph))
}

fn top_sectors(bounds: &LevelBounds, k: usize) -> Vec<u32> {
    let mut ids: Vec<u32> = bounds
        .sectors
        .iter()
        .filter(|s| s.valid && s.visual_count > 0 && s.radius > 0.5)
        .map(|s| s.sector)
        .collect();
    ids.sort_by(|&a, &b| {
        bounds.sectors[b as usize]
            .triangle_count
            .cmp(&bounds.sectors[a as usize].triangle_count)
            .then(a.cmp(&b))
    });
    ids.truncate(k);
    ids
}

fn check_real_level(name: &str, expect_reduction: bool) -> bool {
    let Some((_level, bounds, graph)) = load_real(name) else {
        eprintln!("{name}: data not available, skipped");
        return false;
    };
    let n = graph.sectors.len() as u32;
    assert!(n > 0);
    eprintln!(
        "{name}: sectors {n}, portals {}, valid {}, degenerate {}, bad {}, components {}, isolated {}",
        graph.stats.portals,
        graph.stats.valid_portals,
        graph.stats.degenerate_portals,
        graph.stats.bad_sector_portals,
        graph.stats.components,
        graph.stats.isolated_sectors
    );
    let mut culler = PortalCuller::new(&graph);
    let mut frustum_vis: Vec<u32> = Vec::new();
    let mut portal_vis: Vec<u32> = Vec::new();
    let mut sum_frustum_tris = 0u64;
    let mut sum_portal_tris = 0u64;
    let mut queries = 0u32;
    let picks = top_sectors(&bounds, 5);
    for &sector in &picks {
        let sb = &bounds.sectors[sector as usize];
        let pos = sb.center;
        for yaw in [0.0f32, 90.0, 180.0, 270.0] {
            for fov in [68.0f32, 24.0] {
                let camera = yaw_cam(pos, yaw, fov);
                let sectors = culler.visible_sectors(&camera).to_vec();
                let st = culler.stats();
                assert!(!sectors.is_empty(), "{name}: empty visible set");
                assert_eq!(st.sectors_visible as usize, sectors.len());
                assert_eq!(st.start_sector, Some(sector));
                assert!(sectors.contains(&sector), "{name}: start sector missing");
                assert!(
                    sectors.windows(2).all(|w| w[0] < w[1]),
                    "{name}: sectors not sorted/unique"
                );
                assert!(sectors.iter().all(|&s| s < n));
                assert!(sectors.len() <= n as usize);
                // Determinism.
                let again = culler.visible_sectors(&camera).to_vec();
                assert_eq!(sectors, again);
                let _ = st;

                let frustum = Frustum::from_camera(
                    camera.position,
                    camera.forward,
                    camera.up,
                    camera.fov_y_deg,
                    camera.aspect,
                    camera.near,
                    camera.far,
                );
                let fst = cull_visuals(&bounds.visuals, &frustum, &mut frustum_vis);
                let pst = visible_visuals(
                    &graph,
                    &bounds,
                    &sectors,
                    Some(&frustum),
                    &mut portal_vis,
                );
                assert!(
                    pst.visible <= fst.visible,
                    "{name}: portal visuals {} > frustum-only {}",
                    pst.visible,
                    fst.visible
                );
                assert!(
                    pst.triangles <= fst.visible_triangles,
                    "{name}: portal triangles {} > frustum-only {}",
                    pst.triangles,
                    fst.visible_triangles
                );
                // Every portal-selected visual passed the frustum as well.
                for &v in &portal_vis {
                    assert!(
                        frustum_vis.binary_search(&v).is_ok(),
                        "{name}: visual {v} not in frustum-only set"
                    );
                }
                sum_frustum_tris += fst.visible_triangles;
                sum_portal_tris += pst.triangles;
                queries += 1;
            }
        }
    }
    eprintln!(
        "{name}: {queries} queries | frustum-only tris {} | portal+frustum tris {} | reduction {:.1}%",
        sum_frustum_tris,
        sum_portal_tris,
        100.0 * (1.0 - sum_portal_tris as f64 / sum_frustum_tris.max(1) as f64)
    );
    if expect_reduction {
        assert!(
            sum_portal_tris < sum_frustum_tris,
            "{name}: portal culling should cut triangles vs frustum-only"
        );
    }
    // Camera far outside every sector box falls back to all sectors.
    let camera = yaw_cam([1.0e6, 1.0e6, 1.0e6], 0.0, 68.0);
    let all = culler.visible_sectors(&camera).to_vec();
    assert_eq!(all, (0..n).collect::<Vec<u32>>());
    assert!(culler.stats().fallback_all);
    // Same from below the level for labx8-style maps: conservative set must
    // contain the frustum-visible triangles of every sector.
    true
}

#[test]
fn real_labx8_portal_culling() {
    check_real_level("labx8", true);
}

#[test]
fn real_factory_portal_culling() {
    check_real_level("factory", false);
}
