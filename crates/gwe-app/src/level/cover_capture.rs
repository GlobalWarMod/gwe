use glam::Vec3;
use gwe_configs::cover_profiles::CoverProfile;
use gwe_headless::sim::WorldSim;
use gwe_physics::ColliderShape;
use gwe_render::{scene, MaterialBatch, ViewFocus, WorldMesh, WorldTexture};

use super::LevelAssets;

pub(crate) fn profile(level: &str) -> Result<Option<CoverProfile>, String> {
    let Ok(value) = std::env::var("GWE_COVER_CAPTURE_PROFILE") else {
        return Ok(None);
    };
    if level != "labx8" {
        return Err("GWE_COVER_CAPTURE_PROFILE requires --level labx8".into());
    }
    CoverProfile::ALL.into_iter()
        .find(|candidate| format!("{candidate:?}").eq_ignore_ascii_case(&value))
        .map(Some)
        .ok_or_else(|| format!("unknown GWE_COVER_CAPTURE_PROFILE '{value}'"))
}

pub(super) fn assets(profile: CoverProfile, registry: gwe_items::ItemRegistry) -> LevelAssets {
    let floor = WorldSim::cover_capture_floor();
    let mut mesh = WorldMesh::default();
    for &[x, y, z] in &floor.vertices {
        mesh.vertices.extend([x, y, z, x, z, 0., 1., 0., 0., 0.]);
    }
    mesh.indices.extend(floor.faces.iter().flat_map(|face| face.v));
    let first_obstacle_index = mesh.indices.len() as u32;
    let (shape, center) = WorldSim::cover_capture_obstacle(profile);
    let center = Vec3::from_array(center.to_array());
    match shape {
        ColliderShape::Box { half_extents } => {
            let source = scene::cube_mesh();
            for vertex in source.vertices.chunks_exact(8) {
                let position = center + Vec3::from_slice(vertex) * (2. * Vec3::from_array(half_extents.to_array()));
                mesh.vertices.extend(position.to_array());
                mesh.vertices.extend_from_slice(&vertex[3..]);
                mesh.vertices.extend([0., 0.]);
            }
            mesh.indices.extend(source.indices.into_iter().map(|index| index + 4));
        }
        ColliderShape::Capsule { half_height, radius } => {
            append_capsule(&mut mesh, center, half_height, radius);
        }
        _ => unreachable!("cover fixture uses only boxes and capsules"),
    }
    LevelAssets {
        level_name: "labx8".into(),
        underground: false,
        indoor_lamps: Vec::new(),
        primary_texture: 0,
        collision: Some((floor, 0)),
        registry: Some(registry),
        spawn: None,
        npc_openable_doors: Default::default(),
        door_boxes: Default::default(),
        textures: vec![
            WorldTexture::rgba8(1, 1, vec![111, 121, 106, 255]),
            WorldTexture::rgba8(1, 1, vec![146, 111, 80, 255]),
        ],
        batches: vec![
            MaterialBatch { index_count: first_obstacle_index, ..Default::default() },
            MaterialBatch {
                index_start: first_obstacle_index,
                index_count: mesh.indices.len() as u32 - first_obstacle_index,
                texture: 1,
                ..Default::default()
            },
        ],
        mesh,
        visuals: Vec::new(),
        bounds: Default::default(),
        moving_prop: None,
        static_visuals: Vec::new(),
        water: Default::default(),
        rain_cover: None,
        focus: ViewFocus { center: Vec3::new(-6., 0.9, -4.), radius: 4. },
        report: vec![format!("cover capture arena: {profile:?}")],
    }
}

fn append_capsule(mesh: &mut WorldMesh, center: Vec3, half_height: f32, radius: f32) {
    const SIDES: u32 = 24;
    const HEMISPHERE_RINGS: u32 = 6;
    let base = mesh.vertex_count() as u32;
    for hemisphere in [-1., 1.] {
        for ring in 0..=HEMISPHERE_RINGS {
            let fraction = ring as f32 / HEMISPHERE_RINGS as f32;
            let latitude = if hemisphere < 0. { fraction - 1. } else { fraction };
            let (sin, cos) = (latitude * std::f32::consts::FRAC_PI_2).sin_cos();
            for side in 0..SIDES {
                let (x, z) = (side as f32 * std::f32::consts::TAU / SIDES as f32).sin_cos();
                let normal = Vec3::new(x * cos, sin, z * cos);
                let position = center + hemisphere * half_height * Vec3::Y + radius * normal;
                mesh.vertices.extend(position.to_array());
                mesh.vertices.extend([0., 0.]);
                mesh.vertices.extend(normal.to_array());
                mesh.vertices.extend([0., 0.]);
            }
        }
    }
    for ring in 0..(2 * HEMISPHERE_RINGS + 1) {
        for side in 0..SIDES {
            let lower = base + ring * SIDES + side;
            let next = base + ring * SIDES + (side + 1) % SIDES;
            mesh.indices.extend([lower, next, next + SIDES, lower, next + SIDES, lower + SIDES]);
        }
    }
}

/// The real lab's CFORM and underground spawn lie outside the test arena.
pub(crate) fn server(
    profile: CoverProfile,
    config: crate::player::PlayerConfig,
    assets: &LevelAssets,
) -> Result<crate::net_app::players::ServerPlayers, String> {
    use gwe_physics::{BodyDesc, PhysicsWorld};
    let mut world = gwe_physics_rapier::RapierPhysicsWorld::new();
    let floor = WorldSim::cover_capture_floor();
    let [x, _, z, max_x, _, max_z] = floor.aabb;
    let slab = ColliderShape::cuboid((max_x - x) * 0.5, 0.5, (max_z - z) * 0.5);
    let center = gwe_physics::Vec3::new((x + max_x) * 0.5, -0.5, (z + max_z) * 0.5);
    for (shape, at) in [(slab, center), WorldSim::cover_capture_obstacle(profile)] {
        world.add_body(&BodyDesc::static_body(shape).at(at))
            .map_err(|e| format!("cover arena physics: {e:?}"))?;
    }
    world.step(1.0 / 60.0);
    Ok(crate::net_app::players::ServerPlayers::from_world(
        world, config, assets.focus, gwe_assets_xray::FoliageField::empty(), assets.water.clone(),
    ))
}
