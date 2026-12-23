//! Zero-allocation check of the portal culler: the test binary installs a
//! counting global allocator and asserts that `PortalCuller::visible_sectors`
//! and `visible_visuals` do not allocate after warm-up. Kept in its own test
//! file (single test per process) so no other test allocates concurrently.

use std::alloc::{GlobalAlloc, Layout, System};
use std::hint::black_box;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};

use gwe_assets_xray::bounds::{Frustum, LevelBounds};
use gwe_assets_xray::level::{LevelFile, LevelPortal, LevelSector, LevelVisual};
use gwe_assets_xray::ogf::{mt_type, OgfFile, OgfHeader};
use gwe_assets_xray::portal::{visible_visuals, PortalCamera, PortalCuller, SectorGraph};

struct Counting;
static ALLOCS: AtomicUsize = AtomicUsize::new(0);

unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        ALLOCS.fetch_add(1, Ordering::Relaxed);
        unsafe { System.alloc(layout) }
    }
    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        unsafe { System.dealloc(ptr, layout) }
    }
    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        ALLOCS.fetch_add(1, Ordering::Relaxed);
        unsafe { System.realloc(ptr, layout, new_size) }
    }
}

#[global_allocator]
static ALLOC: Counting = Counting;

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

fn quad_z(z: f32, x0: f32, x1: f32, y0: f32, y1: f32) -> LevelPortal {
    let verts = [
        [x0, y0, z],
        [x1, y0, z],
        [x1, y1, z],
        [x0, y1, z],
    ];
    let mut vertices = [[0.0f32; 3]; 6];
    vertices[..4].copy_from_slice(&verts);
    let center = [
        (x0 + x1) * 0.5,
        (y0 + y1) * 0.5,
        z,
    ];
    let radius = ((x1 - x0) * 0.5).hypot((y1 - y0) * 0.5);
    LevelPortal {
        sector_front: 0,
        sector_back: 1,
        vertices,
        vertex_count: 4,
        center,
        radius,
    }
}

fn synthetic() -> LevelFile {
    let mut portals = Vec::new();
    let mut sectors = Vec::new();
    let mut visuals = Vec::new();
    let n = 6usize;
    for s in 0..n {
        let root_id = visuals.len() as u32;
        let leaf_id = root_id + 1;
        visuals.push(root(vec![leaf_id]));
        let z0 = -10.0 * (s as f32 + 1.0);
        let z1 = -10.0 * s as f32;
        visuals.push(leaf([-3.0, -1.0, z0], [3.0, 3.0, z1], 30 + 30 * s as u32));
        let mut pids = Vec::new();
        if s > 0 {
            pids.push((s - 1) as u16);
        }
        if s + 1 < n {
            let mut p = quad_z(z0, -1.0, 1.0, 0.0, 2.0);
            p.sector_front = s as u16;
            p.sector_back = (s + 1) as u16;
            portals.push(p);
            pids.push((s) as u16);
        }
        sectors.push(LevelSector { root_id, portal_ids: pids });
    }
    LevelFile {
        visuals,
        sectors,
        portals,
        ..Default::default()
    }
}

fn measure(label: &str, level: &LevelFile, camera: &PortalCamera) {
    let bounds = LevelBounds::compute(level);
    let graph = SectorGraph::build(level, &bounds);
    let mut culler = PortalCuller::new(&graph);
    let mut out: Vec<u32> = Vec::new();
    let frustum = Frustum::from_camera(
        camera.position,
        camera.forward,
        camera.up,
        camera.fov_y_deg,
        camera.aspect,
        camera.near,
        camera.far,
    );
    // Warm up: fill scratch capacities (out grows to the visible set size).
    for _ in 0..4 {
        let sectors = culler.visible_sectors(camera);
        visible_visuals(&graph, &bounds, sectors, Some(&frustum), &mut out);
    }
    assert!(out.capacity() < usize::MAX);
    let before = ALLOCS.load(Ordering::SeqCst);
    let iters = 200u32;
    let mut acc = 0u64;
    for _ in 0..iters {
        let sectors = culler.visible_sectors(camera);
        acc += sectors.len() as u64;
        let st = visible_visuals(&graph, &bounds, sectors, Some(&frustum), &mut out);
        acc += st.visible as u64;
        acc += black_box(out.len()) as u64;
    }
    let after = ALLOCS.load(Ordering::SeqCst);
    black_box(acc);
    assert_eq!(
        after - before,
        0,
        "{label}: {} allocations in {iters} queries (visible_sectors + visible_visuals)",
        after - before
    );
}

#[test]
fn portal_cull_and_visible_visuals_do_not_allocate() {
    let level = synthetic();
    let camera = PortalCamera {
        position: [0.0, 1.0, -1.0],
        forward: [0.0, 0.0, -1.0],
        up: [0.0, 1.0, 0.0],
        fov_y_deg: 68.0,
        aspect: 16.0 / 9.0,
        near: 0.05,
        far: 500.0,
    };
    measure("synthetic", &level, &camera);

    // Same on a real level when present.
    let path = PathBuf::from(r"D:\Games\GlobalWarRust")
        .join("gamedata")
        .join("levels")
        .join("labx8")
        .join("level");
    if let Ok(bytes) = std::fs::read(&path) {
        if let Ok(real) = LevelFile::parse(&bytes) {
            // Camera at a sector centre (real graph, several levels deep).
            let bounds = LevelBounds::compute(&real);
            let center = bounds
                .sectors
                .iter()
                .find(|s| s.valid && s.visual_count > 0)
                .map(|s| s.center)
                .unwrap_or([0.0; 3]);
            let camera = PortalCamera {
                position: center,
                forward: [0.0, 0.0, -1.0],
                ..camera
            };
            measure("labx8", &real, &camera);
        }
    }
}
