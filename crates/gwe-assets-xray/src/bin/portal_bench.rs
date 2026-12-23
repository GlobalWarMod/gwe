//! Sector / portal culling bench (`R-1`): `gwe-assets-xray`.
//!
//! ```text
//! cargo run --release -p gwe-assets-xray --bin portal_bench -- [gamedata_root] [level ...]
//! ```
//!
//! For every level prints: parse / bounds / sector-graph build times and
//! diagnostics, then per camera position (sector centres for `labx8`,
//! outdoor + room positions for `factory`, 4 yaws, FOV 68° and 24°) the
//! visible sector/visual/triangle counts of frustum-only vs
//! portal+frustum culling, and the µs/query of `PortalCuller::visible_sectors`
//! (alone and combined with `visible_visuals`), p95 over 1000 queries, plus
//! an allocation count (`0` expected after warm-up).

use std::alloc::{GlobalAlloc, Layout, System};
use std::hint::black_box;
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Instant;

use gwe_assets_xray::bounds::{cull_visuals, Frustum, LevelBounds};
use gwe_assets_xray::level::LevelFile;
use gwe_assets_xray::portal::{
    visible_visuals, PortalCamera, PortalCuller, SectorGraph,
};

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

const DEFAULT_ROOT: &str = r"D:\Games\GlobalWarRust\gamedata";
const ASPECT: f32 = 16.0 / 9.0;
const NEAR: f32 = 0.05;
const FAR: f32 = 500.0;
const EYE_HEIGHT: f32 = 1.7;

fn ms(t: std::time::Duration) -> f64 {
    t.as_secs_f64() * 1000.0
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let root = args
        .first()
        .cloned()
        .unwrap_or_else(|| DEFAULT_ROOT.to_string());
    let levels: Vec<String> = if args.len() > 1 {
        args[1..].to_vec()
    } else {
        vec!["factory".to_string(), "labx8".to_string()]
    };
    println!("gwe-assets-xray portal bench | root: {root}");
    for lvl in &levels {
        if let Err(e) = run_level(Path::new(&root), lvl) {
            println!("== {lvl}: skipped ({e})");
        }
    }
}

fn run_level(root: &Path, name: &str) -> Result<(), String> {
    let level_path = root.join("levels").join(name).join("level");
    let bytes = std::fs::read(&level_path)
        .map_err(|e| format!("read {}: {e}", level_path.display()))?;
    println!("\n== {name} ==");
    let t = Instant::now();
    let level = LevelFile::parse(&bytes).map_err(|e| format!("parse: {e}"))?;
    let parse_ms = ms(t.elapsed());
    let t = Instant::now();
    let bounds = LevelBounds::compute(&level);
    let bounds_ms = ms(t.elapsed());
    let t = Instant::now();
    let graph = SectorGraph::build(&level, &bounds);
    let graph_ms = ms(t.elapsed());
    println!(
        "level {} bytes: parse {parse_ms:.2} ms | bounds {bounds_ms:.2} ms | sector graph {graph_ms:.3} ms",
        bytes.len()
    );
    let s = graph.stats;
    println!(
        "graph: {} sectors, {} portals (valid {} / degenerate {} / bad sectors {}) | portal_ids out-of-range {} mismatch {} dup {} | unlisted {} | components {} isolated {} | sectorless visuals {}",
        s.sectors,
        s.portals,
        s.valid_portals,
        s.degenerate_portals,
        s.bad_sector_portals,
        s.sector_portal_ids_out_of_range,
        s.sector_portal_ids_mismatch,
        s.duplicate_portal_refs,
        s.unlisted_portals,
        s.components,
        s.isolated_sectors,
        s.sectorless_visuals
    );
    let geo = bounds.visuals.iter().filter(|v| v.index_count >= 3).count();
    println!(
        "visuals {} (geometry {geo}) | total triangles {} | sectors with a valid box {}",
        bounds.visuals.len(),
        bounds.total_triangles,
        bounds.sectors.iter().filter(|x| x.valid).count()
    );

    // --- camera positions ------------------------------------------------
    let picks = pick_positions(name, &bounds);
    let mut cameras: Vec<(String, PortalCamera)> = Vec::new();
    for (label, pos, sector_hint) in &picks {
        for yaw in [0.0f32, 90.0, 180.0, 270.0] {
            for fov in [68.0f32, 24.0] {
                let a = yaw.to_radians();
                cameras.push((
                    format!("{label} | yaw {yaw:.0} fov {fov:.0} | sector_hint {sector_hint:?}"),
                    PortalCamera {
                        position: *pos,
                        forward: [a.sin(), 0.0, -a.cos()],
                        up: [0.0, 1.0, 0.0],
                        fov_y_deg: fov,
                        aspect: ASPECT,
                        near: NEAR,
                        far: FAR,
                    },
                ));
            }
        }
    }

    let mut culler = PortalCuller::new(&graph);
    let mut frustum_vis: Vec<u32> = Vec::new();
    let mut portal_vis: Vec<u32> = Vec::new();

    // --- per query measurement -------------------------------------------
    let mut f_tris = 0u64;
    let mut p_tris = 0u64;
    let mut f_vis = 0u64;
    let mut p_vis = 0u64;
    let mut sec_sum = 0u64;
    let mut sec_min = u32::MAX;
    let mut sec_max = 0u32;
    let mut queries = 0u32;
    let mut fallbacks = 0u32;

    println!(
        "\n-- {} queries: {} positions x 4 yaw x FOV 68/24 --",
        cameras.len(),
        picks.len()
    );
    println!("  pos (hint)                          | start sectors avg/min..max | frustum visuals/tris        | portal visuals/tris        | saved tris |");
    let mut rows: Vec<(String, Vec<String>)> = Vec::new();
    for (label, _pos, hint) in &picks {
        let mut r_sec = 0u64;
        let mut r_se_min = u32::MAX;
        let mut r_se_max = 0u32;
        let mut r_f_vis = 0u64;
        let mut r_p_vis = 0u64;
        let mut r_f_tris = 0u64;
        let mut r_p_tris = 0u64;
        let mut r_n = 0u32;
        for (cam_label, camera) in &cameras {
            if !cam_label.starts_with(label.as_str()) {
                continue;
            }
            let sectors = culler.visible_sectors(camera).to_vec();
            let st = culler.stats();
            if st.fallback_all {
                fallbacks += 1;
            }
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
            let pst = visible_visuals(&graph, &bounds, &sectors, Some(&frustum), &mut portal_vis);
            f_tris += fst.visible_triangles;
            p_tris += pst.triangles;
            f_vis += fst.visible as u64;
            p_vis += pst.visible as u64;
            sec_sum += sectors.len() as u64;
            sec_min = sec_min.min(sectors.len() as u32);
            sec_max = sec_max.max(sectors.len() as u32);
            queries += 1;
            r_sec += sectors.len() as u64;
            r_se_min = r_se_min.min(sectors.len() as u32);
            r_se_max = r_se_max.max(sectors.len() as u32);
            r_f_vis += fst.visible as u64;
            r_p_vis += pst.visible as u64;
            r_f_tris += fst.visible_triangles;
            r_p_tris += pst.triangles;
            r_n += 1;
            let _ = hint;
        }
        if r_n == 0 {
            continue;
        }
        let n = r_n as f64;
        let saved = 100.0 * (1.0 - r_p_tris as f64 / r_f_tris.max(1) as f64);
        let row = format!(
            "  {label:<34} | {:>5.1} {:>3}..{:<3}              | {:>5.0} / {:>7.0}          | {:>5.0} / {:>7.0}          | {:>5.1}%   |",
            r_sec as f64 / n,
            r_se_min,
            r_se_max,
            r_f_vis as f64 / n,
            r_f_tris as f64 / n,
            r_p_vis as f64 / n,
            r_p_tris as f64 / n,
            saved
        );
        rows.push((label.clone(), vec![row]));
    }
    for (_, v) in &rows {
        for l in v {
            println!("{l}");
        }
    }
    println!(
        "  totals: {} queries | visible sectors avg {:.2} / {} (min {}, max {}) | frustum-only visuals {} tris {} | portal+frustum visuals {} tris {} | triangle reduction {:.1}% | fallback(all sectors) {}",
        queries,
        sec_sum as f64 / queries as f64,
        s.sectors,
        sec_min,
        sec_max,
        f_vis,
        f_tris,
        p_vis,
        p_tris,
        100.0 * (1.0 - p_tris as f64 / f_tris.max(1) as f64),
        fallbacks
    );

    // --- timing: 1000 queries cycling over the cameras -------------------
    let iters = 1000usize;
    let n_cam = cameras.len().max(1);
    // Warm-up.
    for i in 0..64 {
        let cam = &cameras[i % n_cam].1;
        black_box(culler.visible_sectors(cam));
    }
    for i in 0..64 {
        let cam = &cameras[i % n_cam].1;
        let sectors = culler.visible_sectors(cam);
        let _ = visible_visuals(&graph, &bounds, sectors, None, &mut portal_vis);
    }
    let mut samples: Vec<u64> = Vec::with_capacity(2 * iters);
    let alloc_before = ALLOCS.load(Ordering::SeqCst);
    for i in 0..iters {
        let cam = &cameras[i % n_cam].1;
        let t = Instant::now();
        let sec = culler.visible_sectors(cam);
        black_box(sec.len());
        samples.push(t.elapsed().as_nanos() as u64);
    }
    let alloc_after = ALLOCS.load(Ordering::SeqCst);
    print_timing("visible_sectors", &mut samples, alloc_after - alloc_before);

    let alloc_before = ALLOCS.load(Ordering::SeqCst);
    for i in 0..iters {
        let cam = &cameras[i % n_cam].1;
        let t = Instant::now();
        let sec = culler.visible_sectors(cam);
        let frustum = Frustum::from_camera(
            cam.position, cam.forward, cam.up, cam.fov_y_deg, cam.aspect, cam.near, cam.far,
        );
        let st = visible_visuals(&graph, &bounds, sec, Some(&frustum), &mut portal_vis);
        black_box(st.visible);
        samples.push(t.elapsed().as_nanos() as u64);
    }
    let alloc_after = ALLOCS.load(Ordering::SeqCst);
    print_timing(
        "visible_sectors + visible_visuals(frustum)",
        &mut samples,
        alloc_after - alloc_before,
    );
    // Restore: only the second loop's samples are in `samples`.
    let _ = samples;
    Ok(())
}

fn print_timing(label: &str, samples: &mut Vec<u64>, allocs: usize) {
    // `samples` holds the last `iters` timings; take the tail of length iters/2
    let iters = 1000usize;
    let start = samples.len().saturating_sub(iters);
    let mut v: Vec<f64> = samples[start..].iter().map(|&n| n as f64 / 1000.0).collect();
    // NOTE: the second call pushes on top of the previous samples; keep this
    // simple by measuring only the freshly pushed tail of 1000 entries.
    if v.len() > iters {
        let tail = v.len() - iters;
        v.drain(..tail);
    }
    v.sort_by(|a, b| a.partial_cmp(b).unwrap());
    let avg = v.iter().sum::<f64>() / v.len() as f64;
    let p95 = v[(v.len() as f64 * 0.95) as usize % v.len()];
    let max = *v.last().unwrap_or(&0.0);
    println!(
        "timing {label}: {iters} queries | avg {avg:.2} us | p95 {p95:.2} us | max {max:.2} us | allocations {allocs}"
    );
}

fn pick_positions(name: &str, bounds: &LevelBounds) -> Vec<(String, [f32; 3], Option<u32>)> {
    let mut out = Vec::new();
    let mut top: Vec<u32> = bounds
        .sectors
        .iter()
        .filter(|s| s.valid && s.visual_count > 0 && s.radius > 0.5)
        .map(|s| s.sector)
        .collect();
    top.sort_by(|&a, &b| {
        bounds.sectors[b as usize]
            .triangle_count
            .cmp(&bounds.sectors[a as usize].triangle_count)
            .then(a.cmp(&b))
    });
    let is_small = name == "labx8";
    let mut sector_hint = Vec::new();
    if is_small {
        // Interior rooms: the busiest sectors.
        for &sect in top.iter().take(5) {
            let sb = &bounds.sectors[sect as usize];
            sector_hint.push((format!("room sector {sect} centre"), sb.center, Some(sect)));
        }
    } else {
        // Big outdoor map: sector 0 centre, level centre at eye height, a
        // corner of the union box at eye height, plus the busiest room.
        if let Some((umin, umax)) = bounds.union_aabb() {
            let mid = [
                (umin[0] + umax[0]) * 0.5,
                umin[1] + EYE_HEIGHT,
                (umin[2] + umax[2]) * 0.5,
            ];
            let corner = [umin[0] + 5.0, umin[1] + EYE_HEIGHT, umin[2] + 5.0];
            out.push(("level centre (eye 1.7)".to_string(), mid, None));
            out.push(("union corner (eye 1.7)".to_string(), corner, None));
        }
        if let Some(s0) = bounds.sectors.first() {
            if s0.valid {
                out.push(("sector 0 centre (outdoor)".to_string(), s0.center, Some(0)));
            }
        }
        if let Some(&sect) = top.first() {
            if !(sect == 0 && out.iter().any(|p| p.2 == Some(0))) {
                let sb = &bounds.sectors[sect as usize];
                out.push((format!("busiest sector {sect} centre"), sb.center, Some(sect)));
            }
        }
    }
    out.extend(sector_hint);
    // Resolve which sector each position starts in (for the table label).
    out
}
