//! G1: checked static proxies for the audited LabX8 models.
//! Bake into the level mesh so all world queries share one terrain BVH.
use gwe_assets::{AssetRoot, LtxDocument};
use gwe_assets_xray::{
    ogf::{self, BonePrimitive, OgfFile},
    vegetation::{CformSurface, CformTrimesh, GameMaterials},
};

pub fn append(root: &AssetRoot, level: &str, mesh: &mut CformTrimesh) {
    append_with_materials(root, level, mesh, None)
}

/// Reuse the level's effective material table for physical impact queries.
pub fn append_with_materials(
    root: &AssetRoot,
    level: &str,
    mesh: &mut CformTrimesh,
    materials: Option<&GameMaterials>,
) {
    if !level.eq_ignore_ascii_case("labx8") || mesh.indices.is_empty() {
        return;
    }
    if let Err(e) = load(root, level, mesh, materials) {
        eprintln!("spawn collision skipped: {e}");
    }
}

fn load(
    root: &AssetRoot,
    level: &str,
    mesh: &mut CformTrimesh,
    materials: Option<&GameMaterials>,
) -> Result<(), String> {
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
        ("balon", "balon_01"),
        ("balon", "balon_02"),
        ("balon", "balon_02a"),
        ("balon", "balon_02link"),
        ("balon", "gaz_balon"),
        ("balon", "bidon"),
        ("box", "box_bottle_1"),
        ("firestation", "ognetushitel"),
        ("el_tehnika", "komp_block"),
        ("el_tehnika", "komp_monitor"),
        ("el_tehnika", "transiver"),
        ("kitchen_room", "freezer"),
        ("stul", "stul_school_01"),
        ("stul", "stul_school_01_br"),
        ("stul", "stul_wood_01"),
    ] {
        let objects = spawn
            .objects
            .iter()
            .filter(|o| o.parent == u16::MAX && o.section == section);
        if objects.clone().next().is_none() {
            continue;
        }
        let local = match proxy(root, &doc, folder, section, materials) {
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
            for (tri, &material) in local.indices.iter().zip(&local.materials) {
                mesh.indices.push(tri.map(|i| base + i));
                mesh.surfaces.push(CformSurface {
                    face: u32::MAX,
                    material,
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
    materials: Vec<u16>,
}

// Validate and tessellate once per model. Never infer solid walls from visual bounds.
fn proxy(
    root: &AssetRoot,
    doc: &LtxDocument,
    folder: &str,
    section: &str,
    materials: Option<&GameMaterials>,
) -> Result<Proxy, String> {
    let path = doc
        .get(section, "visual")
        .unwrap_or("")
        .trim()
        .replace('\\', "/");
    let visual = match section {
        "komp_block" => "komp_blok",
        "balon_02link" => "balon_02",
        _ => section,
    };
    if !path.eq_ignore_ascii_case(&format!("dynamics/{folder}/{visual}.ogf")) {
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

    let skeleton = gwe_anim::Skeleton::from_ogf(&file).map_err(|e| e.to_string())?;
    if skeleton.bind_source() != gwe_anim::BindPoseSource::IkData
        || skeleton.bone_count() != shapes.len()
        || shapes.len() > 128
    {
        return Err("unusable spawn bind pose".into());
    }
    let mut model = Proxy::default();
    for (i, (shape, flags)) in shapes.into_iter().enumerate() {
        // Only include shapes that permit both physical contact and picking.
        if flags != 0 || shape == BonePrimitive::None {
            continue;
        }
        let local = primitive(shape)?;
        let base = model.vertices.len() as u32;
        let bind = skeleton.bind_global(i);
        for v in local.vertices {
            let world = bind.transform_point3(v.into());
            if !world.is_finite() || world.abs().max_element() > 5. {
                return Err("invalid bind extent".into());
            }
            model.vertices.push(world.to_array());
        }
        let name = file.ikdata[i].game_mtl.trim().replace('/', "\\");
        let material = materials
            .and_then(|table| {
                table
                    .materials
                    .iter()
                    .find(|m| m.name.eq_ignore_ascii_case(&name))
            })
            .and_then(|m| u16::try_from(m.id).ok())
            .unwrap_or(u16::MAX);
        model
            .materials
            .extend(std::iter::repeat_n(material, local.indices.len()));
        model
            .indices
            .extend(local.indices.into_iter().map(|tri| tri.map(|k| base + k)));
    }
    if model.indices.is_empty() {
        return Err("no shared collision shapes".into());
    }
    Ok(model)
}

fn primitive(shape: BonePrimitive) -> Result<Proxy, String> {
    if !shape.valid() {
        return Err("invalid spawn shape".into());
    }
    let mut m = Proxy::default();
    match shape {
        BonePrimitive::Cylinder {
            center,
            axis,
            height,
            radius,
        } if radius <= 1. && height <= 3. => {
            let rotation = glam::Quat::from_rotation_arc(
                glam::Vec3::Y,
                glam::Vec3::from_array(axis).normalize(),
            );
            const N: u32 = 24;
            for sign in [-0.5, 0.5] {
                for i in 0..N {
                    let (s, c) = (std::f32::consts::TAU * i as f32 / N as f32).sin_cos();
                    let point = rotation * glam::Vec3::new(radius * c, height * sign, radius * s);
                    m.vertices
                        .push((glam::Vec3::from_array(center) + point).to_array());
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
        } if half.iter().all(|&h| h <= 2.) => {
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
    let table = root
        .read("gamemtl.xr")
        .ok()
        .and_then(|data| gwe_assets_xray::vegetation::parse_gamemtl_lenient(&data));
    load(&root, "labx8", &mut m, table.as_ref()).unwrap();
    assert_eq!(m.indices.len(), m.surfaces.len());
    assert_eq!(m.indices.len(), 10184);
    if table.is_some() {
        assert!(m.surfaces.iter().any(|s| s.material != u16::MAX));
    }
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

/// Installs the authored liquid faces separately so the offline player's
/// queries can pass through them while ordinary world queries still see them.
pub fn install_liquid_sheet(
    world: &mut gwe_physics_rapier::RapierPhysicsWorld,
    water: CformTrimesh,
    materials: Option<&GameMaterials>,
) -> Result<(), String> {
    use gwe_physics::{BodyDesc, ColliderShape, PhysicsWorld, Vec3};

    if !water.indices.is_empty() {
        let vertices = water.vertices.into_iter().map(|[x, y, z]| Vec3::new(x, y, z)).collect();
        let body = world.add_body(
            &BodyDesc::static_body(ColliderShape::trimesh(vertices, water.indices))
                .with_material(0.9, 0.0),
        ).map_err(|e| format!("liquid trimesh rejected: {e}"))?;
        world.mark_liquid_sheet(body).map_err(|e| e.to_string())?;
        if let Some(table) = materials {
            world.set_triangle_materials(
                body,
                water.surfaces.iter().map(|s| s.material),
                table.materials.iter().map(|m| (m.id, m.name.as_str())),
            );
        }
    }
    world.enable_local_ice();
    Ok(())
}
