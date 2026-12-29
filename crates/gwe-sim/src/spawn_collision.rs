//! G1: checked static proxies for the audited LabX8 models.
//! Bake into the level mesh so all world queries share one terrain BVH.
use gwe_assets::{AssetRoot, LtxDocument};
use gwe_assets_xray::{
    ogf::{self, BonePrimitive, OgfFile},
    vegetation::{CformSurface, CformTrimesh},
};

pub fn append(root: &AssetRoot, level: &str, mesh: &mut CformTrimesh) {
    if !level.eq_ignore_ascii_case("labx8") || mesh.indices.is_empty() {
        return;
    }
    if let Err(e) = load(root, level, mesh) {
        eprintln!("spawn collision skipped: {e}");
    }
}

fn load(root: &AssetRoot, level: &str, mesh: &mut CformTrimesh) -> Result<(), String> {
    let data = root
        .read(&format!("levels/{level}/level.spawn"))
        .map_err(|e| e.to_string())?;
    let spawn = gwe_alife::spawn::SpawnFile::parse_level_spawn(&data).map_err(|e| e.to_string())?;
    let doc =
        LtxDocument::load(root, "configs/models/dynamic_objects.ltx").map_err(|e| e.to_string())?;
    for (folder, section) in [
        ("balon", "bochka_close_1"),
        ("balon", "bochka_close_2"),
        ("balon", "bochka_close_3"),
        ("balon", "bochka_close_4"),
        ("box", "box_1a"),
        ("box", "box_metall_01"),
        ("box", "box_paper"),
        ("fence", "wood_fence_1"),
    ] {
        let objects = spawn
            .objects
            .iter()
            .filter(|o| o.parent == u16::MAX && o.section == section);
        if objects.clone().next().is_none() {
            continue;
        }
        let local = match proxy(root, &doc, folder, section) {
            Ok(m) => m,
            Err(e) => {
                eprintln!("spawn collision skipped for {section}: {e}");
                continue;
            }
        };
        for o in objects {
            if !o.angle.iter().chain(&o.position).all(|x| x.is_finite()) {
                continue;
            }
            let (sh, ch) = o.angle[1].sin_cos();
            let (sp, cp) = o.angle[0].sin_cos();
            let (sb, cb) = o.angle[2].sin_cos();
            let [x, y, z] = o.position;
            let base = mesh.vertices.len() as u32;
            for &[a, b, d] in &local.vertices {
                mesh.vertices.push([
                    x + (ch * cb - sp * sh * sb) * a + (sp * sh * cb + ch * sb) * b - cp * sh * d,
                    y - cp * sb * a + cp * cb * b + sp * d,
                    z + (sp * ch * sb + sh * cb) * a + (sh * sb - sp * ch * cb) * b + cp * ch * d,
                ]);
            }
            for tri in &local.indices {
                mesh.indices.push(tri.map(|i| base + i));
                mesh.surfaces.push(CformSurface {
                    face: u32::MAX,
                    material: u16::MAX,
                    sector: u16::MAX,
                    suppress_shadows: false,
                    suppress_wm: true,
                });
            }
        }
    }
    Ok(())
}

#[derive(Default)]
struct Proxy {
    vertices: Vec<[f32; 3]>,
    indices: Vec<[u32; 3]>,
}

// Validate and tessellate once per model. Never infer solid walls from visual bounds.
fn proxy(
    root: &AssetRoot,
    doc: &LtxDocument,
    folder: &str,
    section: &str,
) -> Result<Proxy, String> {
    let path = doc
        .get(section, "visual")
        .unwrap_or("")
        .trim()
        .replace('\\', "/");
    if !path.eq_ignore_ascii_case(&format!("dynamics/{folder}/{section}.ogf")) {
        return Err("unexpected spawn visual".into());
    }
    let bytes = root
        .read(&format!("meshes/{path}"))
        .map_err(|e| e.to_string())?;
    let file = OgfFile::parse(&bytes).map_err(|e| e.to_string())?;
    let raw = gwe_assets_xray::chunk::chunk_data(&bytes, ogf::chunk_id::OGF_S_IKDATA, "spawn")
        .map_err(|e| e.to_string())?
        .ok_or("missing IK")?;
    let shapes = ogf::bone_primitives(raw, file.bones.len()).map_err(|e| e.to_string())?;

    let &(shape, 0) = shapes.first().ok_or("missing primitive")? else {
        return Err("unsupported flags".into());
    };
    let bind = file.ikdata.first().ok_or("missing root")?;
    if !shape.valid()
        || bind.rest_rotate != [0.; 3]
        || !file.bones[0].parent.is_empty()
        || !bind
            .rest_translate
            .iter()
            .all(|v| v.is_finite() && v.abs() < 1.)
    {
        return Err("invalid root pose".into());
    }
    let mut m = Proxy::default();
    match shape {
        BonePrimitive::Cylinder {
            center,
            axis,
            height,
            radius,
        } if folder == "balon" && axis == [0., 1., 0.] && radius <= 1. && height <= 3. => {
            const N: u32 = 24;
            for sign in [-0.5, 0.5] {
                for i in 0..N {
                    let (s, c) = (std::f32::consts::TAU * i as f32 / N as f32).sin_cos();
                    m.vertices.push([
                        center[0] + radius * c,
                        center[1] + height * sign,
                        center[2] + radius * s,
                    ]);
                }
            }
            for a in 0..N {
                let b = (a + 1) % N;
                m.indices.extend([[a, a + N, b], [b, a + N, b + N]]);
                if a > 0 && a + 1 < N {
                    m.indices.extend([[0, a, b], [N, b + N, a + N]]);
                }
            }
        }
        BonePrimitive::Box {
            center,
            basis,
            half,
        } if folder != "balon" && half.iter().all(|&h| h <= 2.) => {
            for bits in 0..8 {
                let mut v = center;
                for i in 0..3 {
                    let scale = if bits & (1 << i) == 0 {
                        -half[i]
                    } else {
                        half[i]
                    };
                    for j in 0..3 {
                        v[j] += scale * basis[i][j];
                    }
                }
                m.vertices.push(v);
            }
            for [a, b, c, d] in [
                [0, 2, 3, 1],
                [4, 5, 7, 6],
                [0, 1, 5, 4],
                [2, 6, 7, 3],
                [0, 4, 6, 2],
                [1, 3, 7, 5],
            ] {
                m.indices.extend([[a, b, c], [a, c, d]]);
            }
        }
        _ => return Err("unexpected shape".into()),
    }
    for v in &mut m.vertices {
        for (x, t) in v.iter_mut().zip(bind.rest_translate) {
            *x += t;
        }
    }
    Ok(m)
}

#[test]
fn barrel_302_blocks_the_review_ray() {
    use gwe_physics::{BodyDesc, ColliderShape, PhysicsWorld, Vec3};
    use gwe_physics_rapier::RapierPhysicsWorld;
    let Ok(dir) = std::env::var("GWE_ROOT") else {
        return;
    };
    let root = AssetRoot::open(&dir).unwrap();
    let mut m = CformTrimesh::default();
    load(&root, "labx8", &mut m).unwrap();
    assert_eq!(m.indices.len(), m.surfaces.len());
    assert_eq!(m.indices.len(), 11 * 92 + 16 * 12);
    let mut world = RapierPhysicsWorld::new();
    let verts = m
        .vertices
        .iter()
        .map(|v| Vec3::new(v[0], v[1], v[2]))
        .collect();
    world
        .add_body(&BodyDesc::static_body(ColliderShape::trimesh(
            verts, m.indices,
        )))
        .unwrap();
    world.step(1. / 60.);
    let hit = world.cast_ray_world(
        Vec3::new(-49.34256, -19.83903, 79.03638),
        Vec3::new(1., 0., 0.),
        1.2,
    );
    assert!(hit.hit && (hit.distance - 0.247).abs() < 0.03, "{hit:?}");
}
