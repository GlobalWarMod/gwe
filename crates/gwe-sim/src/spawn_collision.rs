//! G1: checked static proxies for the audited LabX8 barrel model.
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
    let path = doc
        .get("bochka_close_1", "visual")
        .unwrap_or("")
        .trim()
        .replace('\\', "/");
    if !path.eq_ignore_ascii_case("dynamics/balon/bochka_close_1.ogf") {
        return Err("unexpected barrel visual".into());
    }
    let bytes = root
        .read(&format!("meshes/{path}"))
        .map_err(|e| e.to_string())?;
    let file = OgfFile::parse(&bytes).map_err(|e| e.to_string())?;
    let raw = gwe_assets_xray::chunk::chunk_data(&bytes, ogf::chunk_id::OGF_S_IKDATA, "spawn")
        .map_err(|e| e.to_string())?
        .ok_or("missing IK")?;
    let shapes = ogf::bone_primitives(raw, file.bones.len()).map_err(|e| e.to_string())?;
    let Some(&(
        shape @ BonePrimitive::Cylinder {
            center,
            axis,
            height,
            radius,
        },
        0,
    )) = shapes.first()
    else {
        return Err("unsupported barrel shape".into());
    };
    let bind = file.ikdata.first().ok_or("missing root")?;
    if !shape.valid()
        || axis != [0., 1., 0.]
        || bind.rest_rotate != [0.; 3]
        || bind.rest_translate != [0.; 3]
        || !file.bones[0].parent.is_empty()
        || radius > 1.
        || height > 3.
    {
        return Err("invalid barrel pose".into());
    }
    for o in spawn
        .objects
        .iter()
        .filter(|o| o.parent == u16::MAX && o.section == "bochka_close_1")
    {
        if !o.angle.iter().chain(&o.position).all(|x| x.is_finite()) {
            continue;
        }
        let (sh, ch) = o.angle[1].sin_cos();
        let (sp, cp) = o.angle[0].sin_cos();
        let (sb, cb) = o.angle[2].sin_cos();
        let [x, y, z] = o.position;
        let base = mesh.vertices.len() as u32;
        const N: u32 = 24;
        for sign in [-0.5, 0.5] {
            for i in 0..N {
                let (s, c) = (std::f32::consts::TAU * i as f32 / N as f32).sin_cos();
                let a = center[0] + radius * c;
                let b = center[1] + height * sign;
                let d = center[2] + radius * s;
                mesh.vertices.push([
                    x + (ch * cb - sp * sh * sb) * a + (sp * sh * cb + ch * sb) * b - cp * sh * d,
                    y - cp * sb * a + cp * cb * b + sp * d,
                    z + (sp * ch * sb + sh * cb) * a + (sh * sb - sp * ch * cb) * b + cp * ch * d,
                ]);
            }
        }
        let mut face = |tri| {
            mesh.indices.push(tri);
            mesh.surfaces.push(CformSurface {
                face: u32::MAX,
                material: u16::MAX,
                sector: u16::MAX,
                suppress_shadows: false,
                suppress_wm: true,
            });
        };
        for i in 0..N {
            let a = base + i;
            let b = base + (i + 1) % N;
            face([a, a + N, b]);
            face([b, a + N, b + N]);
            if i > 0 && i + 1 < N {
                face([base, a, b]);
                face([base + N, b + N, a + N]);
            }
        }
    }
    Ok(())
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
