//! Plan 111 / 5W. Offline atlas audit. No world, renderer or physics scene is created.
use gwe_alife::game_graph::GameGraph;
use gwe_assets::{AssetRoot, LtxDocument};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs::{self, File},
    io::{Read, Write},
    path::Path,
};
type Rect = [f64; 4];
fn rect(raw: &str) -> Option<Rect> {
    let a: Rect = raw
        .split(',')
        .map(|s| s.trim().trim_end_matches('f').parse().ok())
        .collect::<Option<Vec<_>>>()?
        .try_into()
        .ok()?;
    (a.iter().all(|v| v.is_finite()) && a[2] > a[0] && a[3] > a[1]).then_some(a)
}
fn bounds(path: &Path) -> Option<Rect> {
    let mut data = [0; 36];
    let mut f = File::open(path).ok()?;
    f.read_exact(&mut data).ok()?;
    let word = |i: usize| u32::from_le_bytes(data[i * 4..i * 4 + 4].try_into().unwrap());
    if word(0) != 4
        || f.metadata().ok()?.len() < 36 + 12 * u64::from(word(1)) + 16 * u64::from(word(2))
    {
        return None;
    }
    let b = std::array::from_fn(|i| f32::from_bits(word(3 + i)));
    gwe_assets_xray::level::validate_cform_aabb(&b).ok()?;
    Some([b[0], b[2], b[3], b[5]].map(f64::from))
}
fn center(r: Rect) -> [f64; 2] {
    [(r[0] + r[2]) * 0.5, (r[1] + r[3]) * 0.5]
}
struct Placement {
    anchor: [f64; 2],
    origin: [f64; 2],
    angle: f64,
}
impl Placement {
    fn world(&self, p: [f64; 2]) -> [f64; 2] {
        let (s, c) = self.angle.sin_cos();
        let (x, z) = (p[0] - self.anchor[0], p[1] - self.anchor[1]);
        [
            self.origin[0] + c * x - s * z,
            self.origin[1] + s * x + c * z,
        ]
    }
    fn local(&self, world: [f64; 2]) -> [f64; 2] {
        let (s, c) = self.angle.sin_cos();
        let x = world[0] - self.origin[0];
        let z = world[1] - self.origin[1];
        [
            self.anchor[0] + c * x + s * z,
            self.anchor[1] - s * x + c * z,
        ]
    }
    fn extent(&self, b: Rect) -> Rect {
        let mut out = [
            f64::INFINITY,
            f64::INFINITY,
            f64::NEG_INFINITY,
            f64::NEG_INFINITY,
        ];
        for x in [b[0], b[2]] {
            for z in [b[1], b[3]] {
                let p = self.world([x, z]);
                for k in 0..2 {
                    out[k] = out[k].min(p[k]);
                    out[k + 2] = out[k + 2].max(p[k]);
                }
            }
        }
        out
    }
}
fn overlap(a: Rect, b: Rect) -> bool {
    (0..2).all(|k| a[k] < b[k + 2] && b[k] < a[k + 2])
}
fn main() -> Result<(), Box<dyn std::error::Error>> {
    let dir = std::env::var("GWE_ROOT")?;
    let root = AssetRoot::open(&dir)?;
    let data = Path::new(&dir).join("gamedata");
    let output = std::env::args().nth(1).ok_or("missing output directory")?;
    let out = Path::new(&output);
    fs::create_dir_all(out)?;
    let maps = LtxDocument::load(&root, "configs/game_maps_single.ltx")?;
    let start = std::time::Instant::now();
    let (graph, info) = GameGraph::load_from_spawn_file(&data.join("spawns/all.spawn"))?;
    let mut names: BTreeSet<_> = graph
        .levels()
        .iter()
        .map(|l| l.name.to_lowercase())
        .collect();
    for d in fs::read_dir(data.join("levels"))? {
        let d = d?;
        if d.file_type()?.is_dir() {
            names.insert(d.file_name().to_string_lossy().to_lowercase());
        }
    }
    for (key, _) in &maps
        .section("level_maps_single")
        .ok_or("missing level list")?
        .items
    {
        names.insert(key.to_lowercase());
    }
    let mut levels = Vec::new();
    let mut ratios = Vec::new();
    for name in names {
        if name.is_empty()
            || !name
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
        {
            return Err("invalid level name".into());
        }
        let local = LtxDocument::load(&root, &format!("levels/{name}/level.ltx"))
            .ok()
            .and_then(|d| rect(d.get("level_map", "bound_rect")?));
        let global = maps.get(&name, "global_rect").and_then(rect);
        let angle = maps
            .get(&name, "pda_map_heading")
            .unwrap_or("0")
            .trim()
            .parse::<f64>()?;
        if !angle.is_finite() {
            return Err("nonfinite heading".into());
        }
        // Underground cards have independent texture adjustments.
        if maps.get(&name, "pda_map_heading").is_none() {
            if let (Some(a), Some(b)) = (local, global) {
                for k in 0..2 {
                    ratios.push((a[k + 2] - a[k]) / (b[k + 2] - b[k]));
                }
            }
        }
        levels.push((name, local, global, angle));
    }
    ratios.sort_by(f64::total_cmp);
    if ratios.is_empty() {
        return Err("no calibration points".into());
    }
    let scale = (ratios[ratios.len() / 2] + ratios[(ratios.len() - 1) / 2]) * 0.5;
    let mut rows = File::create(out.join("levels.csv"))?;
    writeln!(
        rows,
        "level,id,ai,spawn,heading_deg,pda_u,pda_v,x_m,z_m,xmin,zmin,xmax,zmax,status"
    )?;
    let mut transforms = BTreeMap::new();
    let mut placed = BTreeMap::new();
    for (name, local, global, angle) in &levels {
        let folder = data.join("levels").join(name);
        let id = graph
            .level_by_name(name)
            .map(|l| l.id.to_string())
            .unwrap_or_default();
        let ai = folder.join("level.ai").is_file();
        let spawn = folder.join("level.spawn").is_file();
        write!(rows, "{name},{id},{ai},{spawn},{angle},")?;
        let cform = bounds(&folder.join("level.cform"));
        if let (Some(a), Some(b), Some(c)) = (*local, *global, cform) {
            let [u, v] = center(b);
            let projection = Placement {
                anchor: center(a),
                origin: [u * scale, -v * scale],
                angle: angle.to_radians(),
            };
            let [x, z] = projection.origin;
            let [l, t, r, d] = projection.extent(c);
            writeln!(
                rows,
                "{u:.3},{v:.3},{x:.2},{z:.2},{l:.2},{t:.2},{r:.2},{d:.2},candidate"
            )?;
            placed.insert(name, projection.extent(c));
            transforms.insert(name.as_str(), projection);
        } else {
            writeln!(
                rows,
                ",,,,,,,,{}",
                if global.is_none() {
                    "missing_pda"
                } else if local.is_none() {
                    "missing_local"
                } else {
                    "invalid_cform"
                }
            )?;
        }
    }
    let mut overlaps = File::create(out.join("overlaps.csv"))?;
    writeln!(overlaps, "a,b")?;
    let mut count = 0;
    for (a, ra) in &placed {
        for (b, rb) in &placed {
            if a < b && overlap(*ra, *rb) {
                count += 1;
                writeln!(overlaps, "{a},{b}")?;
            }
        }
    }
    let mut links = BTreeMap::new();
    for (i, v) in graph.vertices().iter().enumerate() {
        for edge in graph.neighbors(i as u32) {
            let w = graph.vertex(edge.to).ok_or("bad destination")?;
            if v.level_id != w.level_id {
                links
                    .entry((v.level_id, w.level_id))
                    .or_insert_with(Vec::new)
                    .push((i, edge.to));
            }
        }
    }
    let mut points = File::create(out.join("endpoints.csv"))?;
    writeln!(
        points,
        "level_id,level,vertex,local_x,local_y,local_z,world_x,world_z,pda_u,pda_v"
    )?;
    let mut seen = std::collections::BTreeSet::new();
    for pairs in links.values() {
        for &(i, j) in pairs {
            for id in [i as u32, j] {
                if !seen.insert(id) {
                    continue;
                }
                let v = graph.vertex(id).ok_or("missing endpoint")?;
                let name = &graph.level(v.level_id).ok_or("missing level")?.name;
                let [x, y, z] = v.level_point.map(f64::from);
                write!(points, "{},{name},{id},{x},{y},{z},", v.level_id)?;
                if let Some(t) = transforms.get(name.as_str()) {
                    let [wx, wz] = t.world([x, z]);
                    let [lx, lz] = t.local([wx, wz]);
                    if !((lx - x).hypot(lz - z) < 1e-8) {
                        return Err("invalid endpoint projection".into());
                    }
                    writeln!(
                        points,
                        "{wx:.6},{wz:.6},{:.6},{:.6}",
                        wx / scale,
                        -wz / scale
                    )?;
                } else {
                    writeln!(points, ",,,")?;
                }
            }
        }
    }
    let mut edges = File::create(out.join("routes.csv"))?;
    writeln!(
        edges,
        "source,destination,from_vertex,to_vertex,reverse_level_link"
    )?;
    for (&(a, b), pairs) in &links {
        for (i, j) in pairs {
            writeln!(
                edges,
                "{},{},{i},{j},{}",
                graph.level(a).ok_or("missing source")?.name,
                graph.level(b).ok_or("missing destination")?.name,
                links.contains_key(&(b, a))
            )?;
        }
    }
    println!("levels={} graph={} placed={} scale={scale:.5} range={:.2}..{:.2} overlaps={count} directed={} bytes={} elapsed_ms={:.2}",levels.len(),graph.levels().len(),placed.len(),ratios[0],ratios.last().unwrap(),links.len(),info.bytes_read,start.elapsed().as_secs_f64()*1000.);
    Ok(())
}
#[test]
fn atlas_keeps_meters() {
    let p = Placement {
        anchor: [5., 7.],
        origin: [21000., -7000.],
        angle: 90_f64.to_radians(),
    };
    assert_eq!(p.world([5., 7.]), p.origin);
    assert_eq!(p.world([8., 7.]), [21000., -6997.]);
    for angle in [0_f64, 37., -90., 179.] {
        let t = Placement {
            angle: angle.to_radians(),
            origin: [1e6, -1e6],
            ..p
        };
        for x in [0., 0.001, 341.] {
            let [u, v] = t.local(t.world([x, 42.]));
            assert!((u - x).hypot(v - 42.) < 1e-8);
        }
    }
    assert!(rect("1,1,1,5").is_none());
    assert!(rect("0,0,nan,1").is_none());
    assert!(!overlap([0., 0., 1., 1.], [1., 0., 2., 1.]));
}
