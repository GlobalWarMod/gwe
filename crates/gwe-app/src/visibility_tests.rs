//! Plan 61/H0, H1 and H7. Shared visibility semantics and real-level comparison routes.

use super::*;
use std::sync::Arc;
use crate::{save_app, Config};
use gwe_assets_xray::{BoundsSource, LevelBounds};
use gwe_render::renderer::visibility_probe::{Capture, VisibilityProbe};
use gwe_render::{MaterialBatch, RendererConfig, ShadowSettings, WorldMesh, WorldTexture};
use gwe_rhi::{DeviceDesc, RhiInstance};

pub(super) fn game_root() -> String {
    std::env::var("GWE_TEST_ROOT").unwrap_or_else(|_| crate::DEFAULT_ROOT.to_owned())
}

/// Two walls, a two-part pickup in front of them, a side wall and a distant
/// wall. The missing pickup leaves a real gap inside one material batch.
fn room() -> LevelAssets {
    let mut bounds = LevelBounds::default();
    let mut mesh = WorldMesh::default();
    let mut visuals = Vec::new();
    for (x, z) in [
        (-0.75, -4.0),
        (-0.25, -1.0),
        (0.25, -1.0),
        (0.75, -4.0),
        (20.0, -2.0),
        (0.0, -400.0),
    ] {
        let visual = visuals.len() as u32;
        let h = if z == -1.0 { 0.23 } else { 0.75 };
        let base = mesh.vertex_count() as u32;
        for (u, v) in [(0.0, 0.0), (1.0, 0.0), (1.0, 1.0), (0.0, 1.0)] {
            mesh.vertices.extend([
                x + (2.0 * u - 1.0) * h,
                (2.0 * v - 1.0) * h,
                z,
                u,
                v,
                0.0,
                0.0,
                1.0,
                0.0,
                0.0,
            ]);
        }
        mesh.indices
            .extend([base, base + 1, base + 2, base, base + 2, base + 3]);
        visuals.push(VisualDrawRef {
            visual,
            batch: 0,
            index_start: visual * 6,
            index_count: 6,
        });
        bounds.visuals.push(VisualBounds {
            visual,
            vtype: 1,
            shader_id: 0,
            min: [x - h, -h, z - 0.01],
            max: [x + h, h, z + 0.01],
            center: [x, 0.0, z],
            radius: h * 1.5,
            sector: None,
            batch: Some(0),
            index_count: 6,
            source: BoundsSource::OgfHeader,
        });
    }
    let texture = WorldTexture::rgba8(1, 1, vec![220, 180, 90, 255]);
    LevelAssets {
        indoor_lamps: Vec::new(),
        level_name: "testlevel".into(),
        underground: false,
        batches: vec![MaterialBatch {
            index_count: mesh.indices.len() as u32,
            ..Default::default()
        }],
        mesh,
        bounds,
        visuals,
        textures: vec![texture],
        primary_texture: 0,
        collision: None,
        registry: None,
        spawn: None,
        npc_openable_doors: Default::default(),
        door_boxes: Default::default(),
        moving_prop: None,
        static_visuals: vec![(7, 1), (7, 2)],
        water: Default::default(),
        rain_cover: None,
        focus: Default::default(),
        report: Vec::new(),
    }
}

fn items(a: &LevelAssets) -> ItemsApp {
    ItemsApp::from_parts(
        gwe_items::ItemRegistry::empty(),
        vec![gwe_items::WorldItem {
            spawn_id: 7,
            section: "medkit".into(),
            count: 1,
            position: [0.0, 0.0, -1.0],
            visual_index: None,
            taken: false,
        }],
        &a.static_visuals,
    )
}

fn check_mask(ctx: &CullContext, hidden: bool) {
    let cam = Camera::look_at(glam::Vec3::ZERO, -glam::Vec3::Z, 68.0);
    let cascades = compute_shadow_cascades(
        &cam,
        16.0 / 9.0,
        glam::Vec3::new(0.45, 0.85, 0.35),
        ShadowSettings {
            enabled: true,
            ..Default::default()
        },
    );
    let has_item = |ranges: &[WorldBatchRange]| {
        ranges
            .iter()
            .any(|r| r.index_start < 18 && r.index_start + r.index_count > 6)
    };
    let snapshot = &ctx.world.visibility;
    assert_eq!(ctx.hidden_visuals(), if hidden { 2 } else { 0 });
    assert_eq!(has_item(&snapshot.ranges), !hidden);
    for id in [1, 2] {
        assert_eq!(snapshot.allowed.contains(&id), !hidden);
    }
    let mut cache = ViewCache::new(1);
    cache.range_budget = ctx.views[0].range_budget;
    let count = if ctx.spatial {
        let stats = cull_view(&ctx.world, &cam, 16.0 / 9.0, true, &mut cache);
        assert_eq!(stats.culled_far, 1);
        assert_eq!(stats.culled_frustum, 1);
        shadow_cascade_ranges(&ctx.world, &cascades, &mut cache)
    } else {
        full_view(snapshot, &mut cache);
        full_cascades(snapshot, cascades.count, &mut cache)
    };
    assert!(count > 0);
    assert!(cache.visible.contains(&0) && cache.visible.contains(&3));
    for id in [4, 5] {
        assert_eq!(cache.visible.contains(&id), !ctx.spatial);
    }
    assert_eq!(has_item(&cache.ranges), !hidden);
    assert_eq!(
        cache.shadow_ranges[..count as usize]
            .iter()
            .any(|r| has_item(r)),
        !hidden
    );
}

/// One mesh with different imported sector tables, including a disconnected
/// room and broken references. Only the diagnostic importer resolves roots.
#[test]
fn frustum_lists_do_not_depend_on_the_sector_or_portal_tables() {
    use gwe_assets_xray::{LevelFile, LevelPortal, LevelSector, LevelVisual, OgfFile};

    let mut a = room();
    let mut level = LevelFile::default();
    for b in &a.bounds.visuals {
        let mut ogf = OgfFile::default();
        ogf.header.bbox_min = b.min;
        ogf.header.bbox_max = b.max;
        level.visuals.push(LevelVisual {
            vtype: b.vtype,
            shader_id: b.shader_id,
            vertex_count: 4,
            index_count: b.index_count,
            container: None,
            swi_count: 0,
            ogf,
        });
    }
    level.visuals[0].ogf.children_links = vec![1, 4];
    level.visuals[3].ogf.children_links = vec![2, 5];
    let sector = |root_id, portal_ids| LevelSector { root_id, portal_ids };
    let portal = LevelPortal {
        sector_front: 0,
        sector_back: 1,
        vertices: [
            [0., -1., -3.], [0., 1., -3.], [0., 1., -1.], [0., -1., -1.],
            [0.; 3], [0.; 3],
        ],
        vertex_count: 4,
        center: [0., 0., -2.],
        radius: 2f32.sqrt(),
    };
    let bad = LevelPortal { sector_back: u16::MAX, ..portal };
    let views = gwe_render::default_views((320, 180));
    let cam = Camera::look_at(glam::Vec3::ZERO, -glam::Vec3::Z, 68.);
    for (sectors, portals) in [
        (vec![], vec![]),
        (vec![sector(0, vec![]), sector(3, vec![])], vec![]),
        (vec![sector(0, vec![0]), sector(3, vec![0])], vec![portal]),
        (vec![sector(0, vec![0]), sector(0, vec![0])], vec![portal]),
        (vec![sector(u32::MAX, vec![1]), sector(3, vec![0])], vec![bad]),
    ] {
        level.sectors = sectors;
        level.portals = portals;
        a.bounds = LevelBounds::for_render(&level);
        assert!(a.bounds.sectors.is_empty());
        assert!(a.bounds.visuals.iter().all(|v| v.sector.is_none()));
        let mut ctx = CullContext::from_scene(Some(&a), &views, None, &Config::default()).unwrap();
        assert!(ctx.spatial);
        let cache = &mut ctx.views[0];
        cull_view(&ctx.world, &cam, 16. / 9., true, cache);
        assert_eq!(cache.visible, vec![0, 1, 2, 3]);
        assert_eq!(cache.ranges, vec![WorldBatchRange {
            batch: 0,
            index_start: 0,
            index_count: 24,
        }]);
        CullContext::picked(Some(&mut ctx), &[1, 2]);
        check_mask(&ctx, true);
    }
}

#[test]
fn pickup_deltas_are_idempotent_and_invalidate_camera_and_shadow_keys() {
    let a = room();
    let views = gwe_render::default_views((320, 180));
    for no_cull in [false, true] {
        for budget in [0, 2] {
            let cfg = Config {
                no_cull,
                cull_budget: budget,
                ..Default::default()
            };
            let mut ctx = CullContext::from_scene(Some(&a), &views, None, &cfg).unwrap();
            check_mask(&ctx, false);
            let pickup = items(&a).selftest_pickup().expect("two-part pickup");
            CullContext::picked(Some(&mut ctx), &pickup.visual_ids);
            check_mask(&ctx, true);
            let revision = ctx.world.visibility.revision;
            assert_ne!(revision, 0);
            CullContext::picked(Some(&mut ctx), &[2, 1, 2, u32::MAX]);
            assert_eq!(revision, ctx.world.visibility.revision);
            check_mask(&ctx, true);
            ctx.restore_items(&items(&a));
            check_mask(&ctx, false);
        }
    }
}

/// Use the actual quick-slot save/load code, including its identity checks,
/// without accessing a player's saves.
struct QuickSlot {
    store: save_app::SaveStore,
    root: std::path::PathBuf,
}

impl QuickSlot {
    fn new(a: &LevelAssets) -> Self {
        let root = save_app::tests::fake_level_root("visibility");
        let mut store = save_app::SaveStore::new(&root.to_string_lossy(), Some("testlevel"));
        let mut picked = items(a);
        picked.selftest_pickup().unwrap();
        let cvars = crate::cvars_app::new_registry();
        save_app::save_to_slot(
            &mut store,
            save_app::QUICK_SLOT,
            &save_app::SaveInputs {
                renderer: None,
                props: None,
                items: Some(&picked),
                sim: None,
                player: None,
                ui_lua: None,
                cvars: &cvars,
            },
        )
        .expect("F5");
        Self { root, store }
    }

    fn load(&mut self, a: &LevelAssets, cull: Option<&mut CullContext>) -> ItemsApp {
        let mut restored = items(a);
        let cvars = crate::cvars_app::new_registry();
        save_app::load_slot(
            &mut self.store,
            save_app::QUICK_SLOT,
            &mut save_app::LoadTargets {
                props: None,
                items: Some(&mut restored),
                sim: None,
                player: None,
                ui_lua: None,
                cull,
                cvars: &cvars,
            },
        )
        .expect("F9");
        assert_eq!(restored.taken(), 1);
        restored
    }
}

impl Drop for QuickSlot {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

#[test]
fn first_frame_of_the_same_slot_matches_warm_load_and_cold_start() {
    let a = room();
    let mut slot = QuickSlot::new(&a);
    let views = gwe_render::default_views((320, 180));
    for headless in [true, false] {
        for no_cull in [false, true] {
            for cull_budget in [0, 2] {
                let cfg = Config {
                    headless,
                    no_cull,
                    cull_budget,
                    ..Default::default()
                };
                let restored = slot.load(&a, None);
                let cold =
                    CullContext::from_scene(Some(&a), &views, Some(&restored), &cfg).unwrap();
                check_mask(&cold, true);
                let mut warm =
                    CullContext::from_scene(Some(&a), &views, Some(&items(&a)), &cfg).unwrap();
                CullContext::picked(Some(&mut warm), &[0, 3]);
                slot.load(&a, Some(&mut warm));
                check_mask(&warm, true);
                assert_eq!(cold.world.visibility.ranges, warm.world.visibility.ranges);
            }
        }
    }
}

struct Pose {
    name: &'static str,
    camera: [f32; 5],
    fov: f32,
    near: f32,
    landmarks: &'static [u32],
}

fn routes(level: &str) -> Vec<Pose> {
    let mut poses = Vec::new();
    let mut add = |name, camera, fov, near, landmarks: &'static [u32]| {
        poses.push(Pose {
            name,
            camera,
            fov,
            near,
            landmarks,
        });
    };
    match level {
        "factory" => {
            add("F0", [-23., 215., -222., 0., -46.], 68., 0.05, &[]);
            add("F1", [120., 12., 62., 137.4, -8.4], 68., 0.05, &[]);
            add("F2", [222.49, 4.91, 95.72, 0., -20.5], 68., 0.05, &[]);
        }
        "labx8" => {
            for yaw in [0., 180.] {
                for z in if yaw == 0. {
                    [80.6, 82., 87.2]
                } else {
                    [87.2, 82., 80.6]
                } {
                    add("C1-corridor", [-88.13, -14.4, z, yaw, 0.], 68., 0.05, &[]);
                }
                add("C1", [-94., -14.4, 82., 0., 0.], 68., 0.05, &[459, 482]);
            }
            for fov in [24., 58., 68.] {
                add("C2", [-78., -14.4, 67.5, 0., 0.], fov, 0.05, &[654]);
            }
            for near in [0.05, 0.1] {
                let mut z_mm: Vec<i32> = (-20..=20).map(|i| 69_807 + 5 * i).collect();
                z_mm.extend([69_740, 69_780, 69_830]);
                z_mm.sort_unstable();
                for &z in z_mm.iter().chain(z_mm.iter().rev()) {
                    add(
                        "C3",
                        [-95.16, -18.71, z as f32 / 1000., 0., 0.],
                        68.,
                        near,
                        &[427],
                    );
                }
            }
        }
        _ => panic!("missing route for {level}"),
    }
    assert!(!poses.is_empty());
    poses
}

fn test_renderer(device: Arc<dyn gwe_rhi::Device>, a: &LevelAssets) -> (Renderer, VisibilityProbe) {
    let mut renderer = Renderer::new(
        device,
        RendererConfig {
            width: 640,
            height: 360,
            surface_format: None,
            hdr: true,
        },
    )
    .unwrap();
    renderer
        .set_world_batches(&a.mesh, &a.textures, &a.batches)
        .unwrap();
    renderer.set_shadows(ShadowSettings {
        enabled: true,
        resolution: 256,
        cascades: 2,
        ..Default::default()
    });
    assert!(renderer.shadows().enabled);
    renderer.set_time(1.0);
    let spans = a
        .visuals
        .iter()
        .map(|d| (d.index_start, d.index_end(), d.visual))
        .collect();
    let probe = VisibilityProbe::new(&renderer, spans).expect("ID/depth probe");
    (renderer, probe)
}

/// Independent reference: submit one draw per allowed ID directly from
/// the importer. No CullContext, camera test, merge, or shadow BVH.
fn reference(a: &LevelAssets, renderer: &mut Renderer, hidden: &[u32]) {
    let mut ranges: Vec<_> = a
        .visuals
        .iter()
        .filter(|d| !hidden.contains(&d.visual))
        .map(|d| WorldBatchRange {
            batch: d.batch as u32,
            index_start: d.index_start,
            index_count: d.index_count,
        })
        .collect();
    assert!(!ranges.is_empty(), "{}: empty allowed set", a.level_name);
    ranges.sort_unstable_by_key(|r| (a.batches[r.batch as usize].texture, r.batch, r.index_start));
    let cascades = vec![ranges.clone(); renderer.shadows().cascades as usize];
    for vi in 0..renderer.views().len() {
        renderer.set_world_view_batches(vi, &ranges).unwrap();
        renderer.set_world_shadow_cascades(vi, &cascades).unwrap();
    }
}

fn capture(renderer: &mut Renderer, probe: &VisibilityProbe) -> Capture {
    let frame = renderer.frame(None).expect("render visibility frame");
    assert_eq!(frame.views.len(), 3);
    assert!(
        frame.views.iter().all(|v| v.rendered),
        "stale view at frame {}",
        frame.frame_index
    );
    probe.capture(renderer).expect("read visibility frame")
}

fn compare(expected: &Capture, actual: &Capture, label: &str) {
    let same = |vi, name: &str, a: &[u8], b: &[u8]| {
        assert!(
            !a.is_empty() && a.len() == b.len(),
            "{label} view {vi} invalid {name} attachment"
        );
        if a != b {
            let first = a.iter().zip(b).position(|(x, y)| x != y).unwrap();
            let count = a.iter().zip(b).filter(|(x, y)| x != y).count();
            panic!(
                "{label} view {vi} {name}: {count} bytes differ, first at {first}: {} vs {}",
                a[first], b[first]
            );
        }
    };
    assert_eq!(actual.views.len(), expected.views.len());
    for (vi, (a, b)) in expected.views.iter().zip(&actual.views).enumerate() {
        same(vi, "ID", &a.ids, &b.ids);
        same(vi, "depth", &a.depth, &b.depth);
        assert_eq!(a.shadows.len(), 2);
        assert_eq!(a.shadows.len(), b.shadows.len());
        for (c, (x, y)) in a.shadows.iter().zip(&b.shadows).enumerate() {
            same(vi, &format!("CSM {c}"), x, y);
        }
        same(vi, "HDR", &a.scene, &b.scene);
    }
    same(0, "composite", &expected.composite, &actual.composite);
}

fn pixels(ids: &[u8], visual: u32) -> usize {
    let value = ((visual + 1) as f32).to_le_bytes();
    ids.chunks_exact(4).filter(|p| **p == value).count()
}

fn check_route(device: Arc<dyn gwe_rhi::Device>, level: &str) {
    let root = game_root();
    let a =
        crate::level::load(&root, Some(level)).unwrap_or_else(|e| panic!("{root}/{level}: {e}"));
    let (mut r, probe) = test_renderer(device, &a);
    for view in r.views_mut() {
        // All views must show the exact same camera tick for both renders.
        view.frame_interval = 1;
    }
    let mut contexts = [0, 2].map(|cull_budget| {
        let cfg = Config {
            cull_budget,
            ..Default::default()
        };
        let ctx =
            CullContext::from_scene(Some(&a), r.views(), None, &cfg).expect("no level visual map");
        assert!(ctx.spatial);
        ctx
    });
    let poses = routes(level);
    for (step, pose) in poses.iter().enumerate() {
        crate::apply_camera_override(r.views_mut(), Some(pose.camera));
        r.views_mut()[0].camera.fov_y_deg = pose.fov;
        for view in r.views_mut() {
            view.camera.near = pose.near;
            view.camera.far = 300.;
        }
        let label = format!(
            "{level} {} #{step} {:?} fov={} near={}",
            pose.name, pose.camera, pose.fov, pose.near
        );
        reference(&a, &mut r, &[]);
        let expected = capture(&mut r, &probe);
        let primary = &expected.views[0];
        assert!(
            primary.ids.iter().any(|&b| b != 0),
            "{label}: empty ID reference"
        );
        for &id in pose.landmarks {
            assert!(
                pixels(&primary.ids, id) > 0,
                "{label}: required visual {id} absent from full reference"
            );
        }
        if step == 0 {
            compare(&expected, &capture(&mut r, &probe), &format!("{label} A/A"));
        }
        for ctx in &mut contexts {
            // The previous run has overwritten the GPU lists. Reinstall
            // cached ranges too when the camera repeats at a turnaround.
            for cache in &mut ctx.views {
                cache.applied = false;
                cache.shadow_applied = false;
            }
            ctx.update(&mut r);
            for (vi, v) in ctx.views.iter().enumerate() {
                let shared = r.uses_primary_shadows(vi);
                assert!(v.applied && !v.shadow_failed, "{label}: view {vi}");
                assert_eq!(v.shadow_applied, !shared, "{label}: view {vi} shadow source");
                assert_eq!(v.shadow_cascades, if shared { 0 } else { 2 }, "{label}: view {vi}");
            }
            let actual = capture(&mut r, &probe);
            compare(
                &expected,
                &actual,
                &format!("{label} budget={}", ctx.views[0].range_budget),
            );
        }
        let crc = gwe_save::crc32;
        println!(
            "H0 {label} F=0/2 ids={:08x} depth={:08x} hdr={:08x} csm={:08x}/{:08x} final={:08x}",
            crc(&primary.ids),
            crc(&primary.depth),
            crc(&primary.scene),
            crc(&primary.shadows[0]),
            crc(&primary.shadows[1]),
            crc(&expected.composite)
        );
    }
    println!(
        "H0 {level}: {} poses, budgets 0/2, 3 views, 2 cascades, byte-identical",
        poses.len()
    );
}

fn check_pickup_frame(device: Arc<dyn gwe_rhi::Device>) {
    let a = room();
    let mut slot = QuickSlot::new(&a);
    let (mut r, probe) = test_renderer(device, &a);
    for view in r.views_mut() {
        view.camera = Camera::look_at(glam::Vec3::ZERO, -glam::Vec3::Z, 68.);
    }
    reference(&a, &mut r, &[]);
    let before = capture(&mut r, &probe);
    reference(&a, &mut r, &[1, 2]);
    let after = capture(&mut r, &probe);
    for (a, b) in before.views.iter().zip(&after.views) {
        for id in [1, 2] {
            assert!(pixels(&a.ids, id) > 0);
            assert_eq!(pixels(&b.ids, id), 0);
        }
        assert!(
            a.shadows != b.shadows,
            "fixture must cast a detectable shadow"
        );
    }
    for no_cull in [false, true] {
        for cull_budget in [0, 2] {
            let cfg = Config {
                no_cull,
                cull_budget,
                ..Default::default()
            };
            let mut ctx = CullContext::from_scene(Some(&a), r.views(), None, &cfg).unwrap();
            // Start on an even frame. F9 and pickup must refresh RearView
            // immediately on the following odd frame, ignoring its cadence.
            assert_eq!(r.frame_index() % 2, 0);
            ctx.update(&mut r);
            compare(&before, &capture(&mut r, &probe), "before load");
            let restored = slot.load(&a, Some(&mut ctx));
            ctx.update(&mut r);
            compare(&after, &capture(&mut r, &probe), "first frame after F9");
            ctx.restore_items(&items(&a));
            ctx.update(&mut r);
            compare(&before, &capture(&mut r, &probe), "before network pickup");
            CullContext::picked(Some(&mut ctx), &[1, 2]);
            ctx.update(&mut r);
            compare(
                &after,
                &capture(&mut r, &probe),
                "first frame after network pickup",
            );
            let mut cold =
                CullContext::from_scene(Some(&a), r.views(), Some(&restored), &cfg).unwrap();
            cold.update(&mut r);
            compare(
                &after,
                &capture(&mut r, &probe),
                "first frame after startup load",
            );
            cold.update(&mut r);
            let skipped = r.frame(None).unwrap();
            assert_eq!(skipped.views.iter().filter(|v| v.rendered).count(), 2);
        }
    }
    println!("H0 pickup: F9, network delta, cold start, 3 views including skipped RearView, 2 cascades OK");
}

#[test]
#[ignore = "requires a GPU and GWE_TEST_ROOT containing labx8 and factory"]
fn visibility_reference_routes() {
    let instance = gwe_rhi_wgpu::WgpuInstance::new().expect("GPU instance");
    let device: Arc<dyn gwe_rhi::Device> = Arc::from(
        instance
            .open_device(None, &DeviceDesc::default())
            .expect("GPU device"),
    );
    check_pickup_frame(device.clone());
    check_route(device.clone(), "labx8");
    check_route(device, "factory");
}

// Plan 5W.2: measure static GPU residency and a completed offscreen frame.
// Separate renderers share only the device. Never frame the inactive scene.
#[test]
#[ignore = "requires Vulkan and full GlobalWar data in GWE_TEST_ROOT"]
fn atlas_gpu_handoff() {
    atlas_handoff(false);
}

#[path = "../../gwe-headless/src/process_memory.rs"]
mod atlas_memory;

#[test]
#[ignore = "requires Vulkan and full GlobalWar data in GWE_TEST_ROOT"]
fn atlas_live_handoff() {
    atlas_handoff(true);
}

fn atlas_handoff(live: bool) {
    use std::time::Instant;
    let instance = gwe_rhi_wgpu::WgpuInstance::new().unwrap();
    let device: Arc<dyn gwe_rhi::Device> =
        Arc::from(instance.open_device(None, &DeviceDesc::default()).unwrap());
    let memory = || {
        device.poll(true);
        device.allocator_report().map(|r| r.allocated_bytes / 1048576)
    };
    let load = |name: &str, camera| {
        let start = Instant::now();
        let data = crate::level::load(&game_root(), Some(name)).unwrap();
        let cpu = start.elapsed();
        assert!(!data.batches.is_empty());
        let upload = Instant::now();
        let mut r = Renderer::new(device.clone(), RendererConfig {
            width: 1280, height: 720, surface_format: None, hdr: true,
        }).unwrap();
        r.set_world_batches(&data.mesh, &data.textures, &data.batches).unwrap();
        crate::apply_camera_override(r.views_mut(), Some(camera));
        for v in r.views_mut() { v.frame_interval = 1; }
        drop(data);
        device.poll(true);
        eprintln!("5W {name} cpu_ms={:.2} setup_ms={:.2} allocated_mib={:?}",
            cpu.as_secs_f64()*1000., upload.elapsed().as_secs_f64()*1000., memory());
        r
    };
    // Bound the wait to this submission even if the second scene submits
    // further transfers. A device-wide blocking poll can drain both queues.
    let complete = |dev: &dyn gwe_rhi::Device| {
        let marker = dev.submitted_work_done().expect("queue completion signal");
        let start = Instant::now();
        while !marker.load(std::sync::atomic::Ordering::Acquire) {
            dev.poll(false);
            assert!(start.elapsed().as_secs() < 30, "GPU completion timeout");
            std::thread::yield_now();
        }
    };
    let frame = |r: &mut Renderer| {
        let start = Instant::now();
        let report = r.frame(None).unwrap();
        assert!(report.views.first().is_some_and(|v| v.rendered));
        if live { complete(device.as_ref()); } else { device.poll(true); }
        start.elapsed().as_secs_f64()*1000.
    };
    for (a, ca, b, cb) in [
        ("l01_escape", [31.207,19.58,694.041,0.,0.], "l02_garbage", [30.431,2.089,-326.702,0.,0.]),
        ("pripyat", [-78.036,-5.441,100.685,0.,0.], "labx8", [-79.782,-14.403,71.925,0.,0.]),
    ] {
        if live {
            use gwe_headless::sim::{SimConfig, WorldSim};
            let sim = |level: &str| {
                let w = WorldSim::new(&SimConfig {
                    level: level.into(), root: game_root().into(), agents: 100,
                    plan_budget_us: 0, nav_budget_us: 0, ..Default::default()
                }).unwrap();
                assert_eq!(w.agent_count(), 100);
                w
            };
            std::thread::scope(|scope| {
                let mut src = load(a, ca);
                let mut current = sim(a);
                frame(&mut src);
                let before = atlas_memory::process_rss_kb();
                let (ready, wait) = std::sync::mpsc::sync_channel(0);
                let (go, commands) = std::sync::mpsc::sync_channel(0);
                let (done, results) = std::sync::mpsc::sync_channel(0);
                use std::sync::atomic::{AtomicUsize, Ordering};
                let phase = Arc::new(AtomicUsize::new(0));
                let progress = phase.clone();
                let (grant, permit) = std::sync::mpsc::sync_channel::<()>(0);
                let gpu = device.clone();
                let quota = std::env::var("GWE_ATLAS_UPLOAD_MIB").ok()
                    .and_then(|v| v.parse::<usize>().ok()).unwrap_or(2).clamp(1, 64) << 20;
                let frame = &frame;
                let start = Instant::now();
                let loader = scope.spawn(move || {
                    let mut next = sim(b);
                    progress.store(1, Ordering::Release);
                    let data = crate::level::load_background(&game_root(), b, &crate::startup::Cancel::default()).unwrap();
                    assert!(!data.batches.is_empty());
                    progress.store(2, Ordering::Release);
                    let mut dst = Renderer::new(gpu.clone(), RendererConfig {
                        width: 1280, height: 720, surface_format: None, hdr: true,
                    }).unwrap();
                    progress.store(3, Ordering::Release);
                    let mut used = 0usize;
                    let mut total = 0usize;
                    let mut rounds = 0usize;
                    let stats = dst.upload_world_paced(
                        &data.mesh, &data.textures, &data.batches, None, quota,
                        |dev, n| {
                            if used == 0 || n > quota.saturating_sub(used) {
                                if used != 0 { dev.submit(Vec::new())?; }
                                permit.recv().map_err(|_| gwe_rhi::RhiError::Backend(
                                    "active scene stopped".into()
                                ))?;
                                rounds += 1;
                                used = 0;
                            }
                            used += n;
                            total += n;
                            Ok(())
                        },
                    ).unwrap();
                    assert_eq!(stats.indices as usize, data.mesh.indices.len());
                    assert!(rounds > 1);
                    progress.store(4, Ordering::Release);
                    gpu.submit(Vec::new()).unwrap();
                    complete(gpu.as_ref());
                    crate::apply_camera_override(dst.views_mut(), Some(cb));
                    for v in dst.views_mut() { v.frame_interval = 1; }
                    drop(data);
                    eprintln!("5W-live upload {b} bytes={total} quota={quota} rounds={rounds}");
                    progress.store(5, Ordering::Release);
                    let initial = dst.frame_index();
                    if ready.send(()).is_err() { return; }
                    let mut count = 0;
                    while commands.recv().is_ok() {
                        assert_eq!(dst.frame_index(), initial + count);
                        assert_eq!(next.tick().move_errors, 0);
                        frame(&mut dst);
                        count += 1;
                        if done.send(()).is_err() { break; }
                    }
                });
                let mut active = Vec::new();
                let mut peaks = [0.0_f64; 6];
                let mut worst = (0.0,0.0,0usize);
                let mut over = [0usize; 6];
                loop {
                    let t = Instant::now();
                    assert_eq!(current.tick().move_errors, 0);
                    let tick_ms = t.elapsed().as_secs_f64()*1000.;
                    frame(&mut src);
                    let elapsed = t.elapsed().as_secs_f64()*1000.;
                    let stage = phase.load(Ordering::Acquire);
                    if elapsed > worst.0 + worst.1 { worst = (tick_ms, elapsed - tick_ms, stage); }
                    peaks[stage] = peaks[stage].max(elapsed);
                    over[stage] += usize::from(elapsed > 1000.0/60.0);
                    active.push(elapsed);
                    // No accumulated credits. At most one new batch per completed frame.
                    let _ = grant.try_send(());
                    match wait.try_recv() {
                        Ok(()) => break,
                        Err(std::sync::mpsc::TryRecvError::Empty) => (),
                        Err(_) => panic!("scene loader stopped"),
                    }
                }
                eprintln!("5W-live {b} end_phase=sim,assets,renderer,upload,finish,ready max_ms={peaks:.3?} over_16ms={over:?} worst_tick_frame_phase={worst:.3?}");
                let setup = start.elapsed().as_secs_f64()*1000.;
                let mut times = Vec::new();
                for _ in 0..101 {
                    let prev = src.frame_index();
                    let t = Instant::now();
                    go.send(()).unwrap();
                    results.recv().unwrap();
                    times.push(t.elapsed().as_secs_f64()*1000.);
                    assert_eq!(prev, src.frame_index());
                    assert_eq!(current.tick().move_errors, 0);
                    frame(&mut src);
                }
                let first = times.remove(0);
                times.sort_by(f64::total_cmp);
                active.sort_by(f64::total_cmp);
                eprintln!("5W-live {a}->{b} setup_ms={setup:.2} active_frames={} active_p95_ms={:.3} active_max_ms={:.3} first_ms={first:.3} warm_p95_ms={:.3} allocated_mib={:?} rss_before_kib={before:?} rss_both_kib={:?} process_peak_kib={:?}",
                    active.len(),active[(active.len()*95).div_ceil(100)-1],active.last().unwrap(),times[94],
                    memory(),atlas_memory::process_rss_kb(),atlas_memory::peak_rss_kb());
                drop(go);
                loader.join().unwrap();
            });
            eprintln!("5W-live released_mib={:?} released_rss_kib={:?}", memory(), atlas_memory::process_rss_kb());
            continue;
        }
        let mut src = load(a,ca);
        let cold = frame(&mut src);
        let single = memory();
        let mut dst = load(b,cb);
        let first = frame(&mut dst);
        let both = memory();
        let mut times = Vec::new();
        for _ in 0..100 {
            let prev = src.frame_index();
            times.push(frame(&mut dst));
            assert_eq!(src.frame_index(), prev);
            let prev = dst.frame_index();
            frame(&mut src);
            assert_eq!(dst.frame_index(), prev);
        }
        times.sort_by(f64::total_cmp);
        drop(src);
        let remaining = memory();
        drop(dst);
        eprintln!("5W {a}->{b} cold_a_ms={cold:.3} first_b_ms={first:.3} warm_b_p95_ms={:.3} single_mib={single:?} both_mib={both:?} b_mib={remaining:?} released_mib={:?}",times[94],memory());
    }
}
