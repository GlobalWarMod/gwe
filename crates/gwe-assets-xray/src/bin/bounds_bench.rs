//! `gwe-assets-xray` bounds / sector / frustum-culling bench (`R-1` prep).
//!
//! ```text
//! cargo run --release -p gwe-assets-xray --bin bounds_bench -- [gamedata_root] [level ...]
//! ```
//!
//! Default root: `D:\Games\GlobalWarRust\gamedata`, default levels: `factory`,
//! `labx8`. For every level it prints: visuals by type, sector assignment
//! (sector / sectorless / shared), portals, per-sector boxes, bounds
//! computation time, vertex cross-check of the OGF header boxes (`level.geom`)
//! and the share of visuals/triangles/material keys surviving a 4-direction
//! frustum cull from the middle of the level (FOV 68°, 16:9) and from the
//! renderer's Primary-like orbit camera (FOV 58°).

use std::collections::BTreeMap;
use std::path::Path;
use std::time::Instant;

use gwe_assets_xray::bounds::{
    cull_visuals, cull_visuals_sphere, visible_batch_count, Frustum, LevelBounds, VisualBounds,
};
use gwe_assets_xray::level::{LevelFile, LevelGeom};

const DEFAULT_ROOT: &str = r"D:\Games\GlobalWarRust\gamedata";
/// Eye height above the floor for the "player standing in the level" camera.
const EYE_HEIGHT: f32 = 1.7;
const ASPECT: f32 = 16.0 / 9.0;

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
    println!("gwe-assets-xray bounds bench | root: {root}");
    for lvl in &levels {
        if let Err(e) = run_level(Path::new(&root), lvl) {
            println!("== {lvl}: skipped ({e})");
        }
    }
}

fn run_level(root: &Path, name: &str) -> Result<(), String> {
    let dir = root.join("levels").join(name);
    let level_path = dir.join("level");
    let bytes =
        std::fs::read(&level_path).map_err(|e| format!("read {}: {e}", level_path.display()))?;
    println!("\n== {name} ==");
    println!("level file: {} bytes", bytes.len());
    let t = Instant::now();
    let level = LevelFile::parse(&bytes).map_err(|e| format!("parse: {e}"))?;
    println!("level parse: {:.2} ms", ms(t.elapsed()));

    // --- visuals / sectors / portals --------------------------------------
    let mut vtypes: BTreeMap<u8, u32> = BTreeMap::new();
    let mut links = 0u32;
    let mut with_container = 0u32;
    let mut geometry_visuals = 0u32;
    for v in &level.visuals {
        *vtypes.entry(v.vtype).or_default() += 1;
        if !v.ogf.children_links.is_empty() {
            links += 1;
        }
        if v.container.is_some() {
            with_container += 1;
        }
        if v.index_count >= 3 {
            geometry_visuals += 1;
        }
    }
    let vtypes_txt: Vec<String> = vtypes
        .iter()
        .map(|(t, n)| format!("{}={n}", gwe_assets_xray::ogf::mt_type_name(*t)))
        .collect();
    println!(
        "visuals: {} ({}) | geometry visuals {} | with GCONTAINER {} | with OGF_CHILDREN_L {}",
        level.visuals.len(),
        vtypes_txt.join(", "),
        geometry_visuals,
        with_container,
        links
    );
    println!(
        "sectors: {} | portals: {} (chunk {} bytes, {} records of {})",
        level.sectors.len(),
        level.portals.len(),
        level.portals_len.unwrap_or(0),
        level.portals.len(),
        gwe_assets_xray::LevelPortal::RECORD_SIZE
    );
    let mut portal_vc: BTreeMap<u8, u32> = BTreeMap::new();
    let mut portal_radius_sum = 0.0f64;
    let mut portal_bad_sector = 0u32;
    let nsec = level.sectors.len();
    for p in &level.portals {
        *portal_vc.entry(p.vertex_count).or_default() += 1;
        portal_radius_sum += p.radius as f64;
        if p.sector_front as usize >= nsec || p.sector_back as usize >= nsec {
            portal_bad_sector += 1;
        }
    }
    if !level.portals.is_empty() {
        println!(
            "portals: vertex counts [{}] | avg radius {:.2} m | sectors out of range: {portal_bad_sector}",
            portal_vc
                .iter()
                .map(|(k, v)| format!("{k}:{v}"))
                .collect::<Vec<_>>()
                .join(", "),
            portal_radius_sum / level.portals.len() as f64
        );
    }

    // --- bounds (OGF header boxes) -----------------------------------------
    let t = Instant::now();
    let mut lb = LevelBounds::compute(&level);
    let bounds_ms = ms(t.elapsed());
    println!(
        "bounds (OGF header boxes): {:.2} ms | sector-reachable {} / sectorless {} (shared links {}) | missing sector roots {} | no bounds {}",
        bounds_ms,
        lb.visuals.len() - lb.sectorless_visuals as usize,
        lb.sectorless_visuals,
        lb.shared_visuals,
        lb.missing_sector_roots,
        lb.no_bounds_visuals
    );
    print_bounds_stats(&lb);
    print_sector_table(&lb, 10);

    // --- vertex cross-check (`level.geom`) ---------------------------------
    let geom_path = dir.join("level.geom");
    match std::fs::read(&geom_path) {
        Ok(gbytes) => {
            let t = Instant::now();
            match LevelGeom::parse(&gbytes) {
                Ok(geom) => {
                    let parse_ms = ms(t.elapsed());
                    let t = Instant::now();
                    let st = lb.verify_with_vertices(&level, &geom);
                    let verify_ms = ms(t.elapsed());
                    println!(
                        "level.geom: {} bytes, {} VB ({} verts), parse {:.1} ms | vertex check: {:.2} ms | checked {}, header box ok {}, replaced {}, skipped {} ({} trees in local space), vertices read {}",
                        gbytes.len(),
                        geom.vertex_buffers.len(),
                        geom.total_vertices(),
                        parse_ms,
                        verify_ms,
                        st.checked,
                        st.header_ok,
                        st.replaced,
                        st.skipped,
                        st.local_space,
                        st.vertices
                    );
                    print_bounds_stats(&lb);
                    print_replaced_samples(&level, &lb);
                }
                Err(e) => println!("level.geom: parse failed ({e})"),
            }
        }
        Err(e) => println!("level.geom: not readable ({e})"),
    }

    // --- frustum culling ---------------------------------------------------
    let Some((umin, umax)) = lb.union_aabb() else {
        println!("no bounds — culling skipped");
        return Ok(());
    };
    let r = 0.5
        * ((umax[0] - umin[0]).powi(2) + (umax[1] - umin[1]).powi(2) + (umax[2] - umin[2]).powi(2))
            .sqrt();
    let far = (r * 12.0).max(300.0);
    let near = (r * 0.002).max(0.05);
    let mid = [
        (umin[0] + umax[0]) * 0.5,
        umin[1] + EYE_HEIGHT,
        (umin[2] + umax[2]) * 0.5,
    ];
    println!(
        "level radius {r:.1} m | union AABB centre ({:.1}, {:.1}, {:.1}) | far {far:.0} m, near {near:.2} m | geometry visuals {geometry_visuals}, triangles {}",
        (umin[0] + umax[0]) * 0.5,
        (umin[1] + umax[1]) * 0.5,
        (umin[2] + umax[2]) * 0.5,
        lb.total_triangles
    );

    // Material key per visual: base texture of its `level` shader (what the app
    // batches by), `None` = shared stub (no usable base texture).
    let (key_of, keys) = material_keys(&level);
    let batch_count = level.material_groups().len();
    let stub_extra = usize::from(key_of.iter().any(|k| k.is_none()));
    let key_slots = keys.len() + stub_extra;
    let mut scratch: Vec<u8> = Vec::new();
    let mut visible: Vec<u32> = Vec::new();

    println!("\n-- frustum cull: camera at level centre, eye height {EYE_HEIGHT} m, FOV 68 deg, 16:9 --");
    println!(
        "   totals: base-texture keys {} (stub included), shader batches {}",
        key_slots, batch_count
    );
    cull_directions(
        &lb,
        &key_of,
        key_slots,
        batch_count,
        mid,
        68.0,
        near,
        far,
        false,
        &mut visible,
        &mut scratch,
    );
    println!("  (same camera, bounding-sphere test instead of the AABB test)");
    cull_directions(
        &lb,
        &key_of,
        key_slots,
        batch_count,
        mid,
        68.0,
        near,
        far,
        true,
        &mut visible,
        &mut scratch,
    );

    // Renderer-like orbit cameras (`gwe-render/view.rs`: Primary fov 58,
    // orbit 0.72 r, height 0.11 r above the focus centre), with the far plane
    // of the current renderer and with a bounded 300 m far plane.
    let center = [
        (umin[0] + umax[0]) * 0.5,
        (umin[1] + umax[1]) * 0.5,
        (umin[2] + umax[2]) * 0.5,
    ];
    for (title, orbit_far) in [
        ("far plane = (r * 12).max(300)", far),
        ("far plane = 300 m", 300.0f32),
    ] {
        println!(
            "\n-- frustum cull, gwe-render Primary-like orbit (FOV 58 deg, orbit 0.72 r, height 0.11 r, {title}), 4 azimuths --"
        );
        let mut vis_sum = 0u64;
        let mut tris_sum = 0u64;
        let mut keys_sum = 0u64;
        for az in [0.0f32, 0.25, 0.5, 0.75] {
            let a = az * std::f32::consts::TAU;
            let orbit = r * 0.72;
            let eye = [
                center[0] + a.cos() * orbit,
                center[1] + r * 0.11,
                center[2] + a.sin() * orbit,
            ];
            let fwd = [
                center[0] - eye[0],
                center[1] + r * 0.02 - eye[1],
                center[2] - eye[2],
            ];
            let (st, keys_vis) = run_cull(
                &lb,
                &key_of,
                key_slots,
                batch_count,
                cull_visuals,
                &format!("az {:>3} deg", (az * 360.0) as u32),
                Frustum::from_camera(eye, fwd, [0.0, 1.0, 0.0], 58.0, ASPECT, near, orbit_far),
                &mut visible,
                &mut scratch,
            );
            vis_sum += st.visible as u64;
            tris_sum += st.visible_triangles;
            keys_sum += keys_vis as u64;
        }
        println!(
            "   avg: visuals {:.0} ({:.1}% of {geometry_visuals}), triangles {:.0} ({:.1}% of {}), base-texture keys {:.0} ({:.1}% of {key_slots})",
            vis_sum as f64 / 4.0,
            vis_sum as f64 / 4.0 / geometry_visuals.max(1) as f64 * 100.0,
            tris_sum as f64 / 4.0,
            tris_sum as f64 / 4.0 / lb.total_triangles.max(1) as f64 * 100.0,
            lb.total_triangles,
            keys_sum as f64 / 4.0,
            keys_sum as f64 / 4.0 / key_slots.max(1) as f64 * 100.0
        );
    }
    Ok(())
}

fn print_bounds_stats(lb: &LevelBounds) {
    let mut radius_sum = 0.0f64;
    let mut radius_max = 0.0f32;
    let mut volume = 0.0f64;
    let mut valid = 0u32;
    for v in &lb.visuals {
        if !v.is_valid() {
            continue;
        }
        valid += 1;
        radius_sum += v.radius as f64;
        radius_max = radius_max.max(v.radius);
        volume += v.volume() as f64;
    }
    let sectors_valid = lb.sectors.iter().filter(|s| s.valid).count();
    let (umin, umax) = lb.union_aabb().unwrap_or(([0.0; 3], [0.0; 3]));
    println!(
        "  bounds stats: valid {valid} | radius avg {:.2} m, max {:.1} m | sum AABB volume {:.3e} m^3 | union [{:.1}, {:.1}, {:.1}]..[{:.1}, {:.1}, {:.1}]",
        if valid > 0 {
            radius_sum / valid as f64
        } else {
            0.0
        },
        radius_max,
        volume,
        umin[0],
        umin[1],
        umin[2],
        umax[0],
        umax[1],
        umax[2]
    );
    println!(
        "  sectors with a valid box: {sectors_valid} / {} | triangles {}",
        lb.sectors.len(),
        lb.total_triangles
    );
}

fn print_sector_table(lb: &LevelBounds, max_rows: usize) {
    println!("  sector | root visual | visuals | triangles | portals | radius | centre");
    for (i, s) in lb.sectors.iter().enumerate() {
        if i >= max_rows {
            println!("  ... ({} sectors total)", lb.sectors.len());
            break;
        }
        println!(
            "  {:>6} | {:>11} | {:>7} | {:>9} | {:>7} | {:>6.1} | ({:.1}, {:.1}, {:.1})",
            s.sector,
            s.root_visual
                .map(|v| v.to_string())
                .unwrap_or_else(|| "-".into()),
            s.visual_count,
            s.triangle_count,
            s.portal_count,
            s.radius,
            s.center[0],
            s.center[1],
            s.center[2]
        );
    }
    let valid = lb.sectors.iter().filter(|s| s.valid).count();
    let nonempty = lb.sectors.iter().filter(|s| s.visual_count > 0).count();
    let empty: Vec<u32> = lb
        .sectors
        .iter()
        .filter(|s| s.visual_count == 0)
        .map(|s| s.sector)
        .collect();
    println!(
        "  sectors: {} total, {valid} with a valid box, {nonempty} with visuals, {} empty {:?}",
        lb.sectors.len(),
        empty.len(),
        &empty[..empty.len().min(8)]
    );
}

/// Base-texture key (lowercased) per visual; `None` = shared stub batch.
fn material_keys(level: &LevelFile) -> (Vec<Option<u32>>, Vec<String>) {
    let mut keys: Vec<String> = Vec::new();
    let mut index: BTreeMap<String, u32> = BTreeMap::new();
    let mut out = Vec::with_capacity(level.visuals.len());
    for v in &level.visuals {
        let key = level
            .shader(v.shader_id)
            .map(|s| s.texture.trim().to_ascii_lowercase())
            .filter(|s| !s.is_empty() && !gwe_assets_xray::is_lightmap_name(s));
        let slot = match key {
            Some(k) => {
                let id = match index.get(&k) {
                    Some(&i) => i,
                    None => {
                        let i = keys.len() as u32;
                        keys.push(k.clone());
                        index.insert(k, i);
                        i
                    }
                };
                Some(id)
            }
            None => None,
        };
        out.push(slot);
    }
    (out, keys)
}

/// Per-pass material counters (`key_of` / `batch`), zero-alloc scratch reuse.
fn count_batches(
    lb: &LevelBounds,
    key_of: &[Option<u32>],
    key_slots: usize,
    batch_count: usize,
    visible: &[u32],
    scratch: &mut Vec<u8>,
) -> (u32, u32) {
    let stub_slot = key_slots.saturating_sub(1);
    scratch.clear();
    scratch.resize(key_slots, 0);
    let mut keys_visible = 0u32;
    for &vi in visible {
        let slot = key_of
            .get(vi as usize)
            .copied()
            .flatten()
            .map(|k| k as usize)
            .unwrap_or(stub_slot);
        if slot < scratch.len() && scratch[slot] == 0 {
            scratch[slot] = 1;
            keys_visible += 1;
        }
    }
    let groups_visible = visible_batch_count(&lb.visuals, visible, batch_count, scratch);
    (keys_visible, groups_visible)
}

#[allow(clippy::too_many_arguments)]
fn cull_directions(
    lb: &LevelBounds,
    key_of: &[Option<u32>],
    key_slots: usize,
    batch_count: usize,
    eye: [f32; 3],
    fov: f32,
    near: f32,
    far: f32,
    sphere: bool,
    visible: &mut Vec<u32>,
    scratch: &mut Vec<u8>,
) {
    let mut vis_sum = 0u64;
    let mut tris_sum = 0u64;
    let mut keys_sum = 0u64;
    for yaw in [0.0f32, 90.0, 180.0, 270.0] {
        let a = yaw.to_radians();
        let fwd = [a.cos(), 0.0, a.sin()];
        let frustum = Frustum::from_camera(eye, fwd, [0.0, 1.0, 0.0], fov, ASPECT, near, far);
        let cull: fn(&[VisualBounds], &Frustum, &mut Vec<u32>) -> gwe_assets_xray::CullStats =
            if sphere {
                cull_visuals_sphere
            } else {
                cull_visuals
            };
        let (st, keys_vis) = run_cull(
            lb,
            key_of,
            key_slots,
            batch_count,
            cull,
            &format!("yaw {yaw:>5.1} deg"),
            frustum,
            visible,
            scratch,
        );
        vis_sum += st.visible as u64;
        tris_sum += st.visible_triangles;
        keys_sum += keys_vis as u64;
    }
    let geo = lb.visuals.iter().filter(|v| v.index_count >= 3).count().max(1);
    println!(
        "   avg: visuals {:.0} ({:.1}% of {geo}), triangles {:.0} ({:.1}% of {}), base-texture keys {:.0} ({:.1}% of {key_slots})",
        vis_sum as f64 / 4.0,
        vis_sum as f64 / 4.0 / geo as f64 * 100.0,
        tris_sum as f64 / 4.0,
        tris_sum as f64 / 4.0 / lb.total_triangles.max(1) as f64 * 100.0,
        lb.total_triangles,
        keys_sum as f64 / 4.0,
        keys_sum as f64 / 4.0 / key_slots.max(1) as f64 * 100.0
    );
}

#[allow(clippy::too_many_arguments)]
fn run_cull(
    lb: &LevelBounds,
    key_of: &[Option<u32>],
    key_slots: usize,
    batch_count: usize,
    cull: fn(&[VisualBounds], &Frustum, &mut Vec<u32>) -> gwe_assets_xray::CullStats,
    label: &str,
    frustum: Frustum,
    visible: &mut Vec<u32>,
    scratch: &mut Vec<u8>,
) -> (gwe_assets_xray::CullStats, u32) {
    let st = cull(&lb.visuals, &frustum, visible);
    let (keys_vis, groups_vis) = count_batches(lb, key_of, key_slots, batch_count, visible, scratch);
    // Average over 50 passes (the `Vec` keeps its capacity: zero-alloc).
    let iters = 50u32;
    let t = Instant::now();
    let mut st_last = st;
    for _ in 0..iters {
        st_last = cull(&lb.visuals, &frustum, visible);
    }
    let per_pass = ms(t.elapsed()) / iters as f64;
    let geo = lb.visuals.iter().filter(|v| v.index_count >= 3).count().max(1);
    let groups_total = lb
        .visuals
        .iter()
        .filter_map(|v| v.batch)
        .max()
        .map(|m| m + 1)
        .unwrap_or(0);
    println!(
        "  {label}: visible {:>5} ({:>4.1}% of {geo}) | tris {:>9} ({:>4.1}%) | texture keys {:>3}/{:<3} | groups {:>3}/{:<3} | empty {} unbounded {} | cull {:.3} ms",
        st_last.visible,
        st_last.visible as f64 / geo as f64 * 100.0,
        st_last.visible_triangles,
        st_last.visible_triangles as f64 / lb.total_triangles.max(1) as f64 * 100.0,
        keys_vis,
        key_slots,
        groups_vis,
        groups_total,
        st_last.empty,
        st_last.unbounded,
        per_pass
    );
    (st, keys_vis)
}

/// Diagnostic: how far the OGF header boxes are from the real geometry.
fn print_replaced_samples(level: &LevelFile, lb: &LevelBounds) {
    use gwe_assets_xray::bounds::BoundsSource;
    let mut shown = 0;
    let mut growth: Vec<f32> = Vec::new();
    for (i, b) in lb.visuals.iter().enumerate() {
        if b.source != BoundsSource::Vertices {
            continue;
        }
        let h = &level.visuals[i].ogf.header;
        let hr = 0.5
            * ((h.bbox_max[0] - h.bbox_min[0]).powi(2)
                + (h.bbox_max[1] - h.bbox_min[1]).powi(2)
                + (h.bbox_max[2] - h.bbox_min[2]).powi(2))
            .sqrt();
        growth.push(if hr > 0.0 { b.radius / hr } else { f32::INFINITY });
        if shown < 5 {
            shown += 1;
            println!(
                "    replaced visual {i} (vtype {} shader {} tris {}): header [{:.1},{:.1},{:.1}]..[{:.1},{:.1},{:.1}] r={:.1} -> verified [{:.1},{:.1},{:.1}]..[{:.1},{:.1},{:.1}] r={:.1}",
                b.vtype,
                b.shader_id,
                b.triangles(),
                h.bbox_min[0],
                h.bbox_min[1],
                h.bbox_min[2],
                h.bbox_max[0],
                h.bbox_max[1],
                h.bbox_max[2],
                hr,
                b.min[0],
                b.min[1],
                b.min[2],
                b.max[0],
                b.max[1],
                b.max[2],
                b.radius
            );
        }
    }
    if !growth.is_empty() {
        growth.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
        let med = growth[growth.len() / 2];
        let p90 = growth[(growth.len() * 9) / 10];
        println!(
            "    replaced bbox radius growth (verified / header): median x{med:.2}, p90 x{p90:.2}, max x{:.2} ({} visuals)",
            growth[growth.len() - 1],
            growth.len()
        );
    }
}
