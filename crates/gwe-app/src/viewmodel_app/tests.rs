//! Tests of the HUD weapon viewmodel (plan 48, wave 2B).
//!
//! * the camera world matrix matches the renderer's `Camera::view_proj` NDC;
//! * disabled mode (`--viewmodel` absent) creates nothing and touches no file;
//! * a real HUD weapon OGF (`wpn_ak74u_isg_aimpoint_hud.ogf`, read-only from
//!   the GlobalWar `gamedata/meshes` tree — skipped when not installed) loads
//!   with its `wpn_scope` bone and the aim solver puts that bone into the
//!   screen centre (NDC ≤ 1e-4), both through `AimOffset::applied_ndc` and an
//!   independent `project_after_offset` re-evaluation;
//! * the aim cache answers repeated identical queries without re-solving, and
//!   the hip (non-aim) path leaves the cache untouched (zero work).

use glam::{Mat4, Vec3};
use gwe_render::Camera;
use gwe_viewmodel::{project_after_offset, AimParams, AimStatus, EmptyBones, HudCamera, ScopeMount, ViewModelRig};

use super::*;

/// Read-only GlobalWar roots that contain `gamedata/meshes` (or are `gamedata`).
const ROOTS: &[&str] = &[
    r"C:\Games\stalker\GW\GlobalWar",
    r"C:\Games\stalker\GW\GlobalWar\gamedata",
    r"D:\Games\GlobalWarRust",
    r"D:\Games\GlobalWarRust\gamedata",
];

/// HUD weapon model with an integrated scope bone (`wpn_scope`).
const HUD_MODEL: &str = "dynamics/weapons/wpn_bas/wpn_ak74u_isg/wpn_ak74u_isg_aimpoint_hud.ogf";

/// NDC tolerance of the centred aim bone (plan 47/48).
const NDC_EPS: f32 = 1e-4;

fn real_root() -> Option<&'static str> {
    ROOTS.iter().copied().find(|root| {
        let meshes = std::path::Path::new(root).join("gamedata").join("meshes");
        let base = if meshes.is_dir() {
            meshes
        } else {
            std::path::Path::new(root).join("meshes")
        };
        base.join("dynamics").join("weapons").is_dir()
    })
}

fn test_camera() -> Camera {
    // Typical `--play` primary view: 68° FOV looking down -Z from the eye.
    Camera {
        position: Vec3::new(1.0, 1.7, -2.0),
        target: Vec3::new(1.0, 1.7, -12.0),
        up: Vec3::Y,
        fov_y_deg: 68.0,
        near: 0.05,
        far: 700.0,
    }
}

#[test]
fn camera_world_matches_render_projection() {
    let cam = Camera {
        position: Vec3::new(-3.0, 2.5, 4.0),
        target: Vec3::new(1.0, 1.0, -2.0),
        up: Vec3::new(0.2, 1.0, 0.1).normalize(),
        fov_y_deg: 68.0,
        near: 0.05,
        far: 500.0,
    };
    let aspect = 16.0 / 9.0;
    let fov = cam.fov_y_deg.to_radians();
    let hud_cam = HudCamera::new(camera_world(&cam), fov, aspect);
    let vp = cam.view_proj(aspect);
    let forward = (cam.target - cam.position).normalize();
    let right = forward.cross(cam.up.normalize()).normalize();
    let up = right.cross(forward);
    // Points in front of the camera in camera-local offsets.
    for (r, u, f) in [
        (0.0, 0.0, 3.0),
        (0.4, -0.25, 1.5),
        (-0.7, 0.35, 8.0),
        (0.05, 0.02, 0.6),
    ] {
        let world = cam.position + right * r + up * u + forward * f;
        let clip = vp * world.extend(1.0);
        let expected = glam::Vec2::new(clip.x / clip.w, clip.y / clip.w);
        let got = hud_cam.project(world).expect("in front of the camera");
        assert!(
            (got - expected).length() < 1e-4,
            "offset ({r},{u},{f}): hud {got:?} vs render {expected:?}"
        );
    }
    // A point straight ahead projects to the centre.
    let ahead = cam.position + forward * 5.0;
    assert!(hud_cam.project(ahead).expect("ahead").length() < 1e-5);
    // Degenerate cameras never produce NaN.
    let degenerate = Camera {
        position: Vec3::new(1.0, 2.0, 3.0),
        target: Vec3::new(1.0, 2.0, 3.0),
        up: Vec3::Y,
        fov_y_deg: 68.0,
        near: 0.05,
        far: 100.0,
    };
    assert!(camera_world(&degenerate).is_finite());
    let parallel_up = Camera {
        target: Vec3::new(1.0, 2.0, 4.0),
        ..degenerate
    };
    assert!(camera_world(&parallel_up).is_finite());
    assert!(primary_camera(&[]).is_none());
}

#[test]
fn disabled_mode_creates_nothing_and_touches_no_files() {
    // No `--viewmodel` flag: `from_cli` returns `None` before opening the asset
    // root — even a non-existent root path is never touched.
    let missing_root = r"Z:\definitely\not\an\asset\root";
    assert!(ViewModelApp::from_cli(missing_root, None, false)
        .expect("disabled mode never fails")
        .is_none());
    assert!(ViewModelApp::from_cli(missing_root, None, true)
        .expect("disabled mode never fails")
        .is_none());
    // A requested model on a missing root is a plain error message, not a
    // panic, and the app is not created.
    let err = match ViewModelApp::from_cli(missing_root, Some(HUD_MODEL), false) {
        Ok(_) => panic!("missing root must be reported, not loaded"),
        Err(e) => e,
    };
    assert!(!err.is_empty());
    assert!(err.contains("asset root") || err.contains("read"), "{err}");
    // An invalid path is rejected before any file access too.
    assert!(ViewModelApp::from_cli(missing_root, Some("../evil.ogf"), false).is_err());
}

#[test]
fn hip_rig_local_places_the_weapon_in_front_below_right() {
    let local = hud_rig_local();
    let p = local.transform_point3(Vec3::ZERO);
    assert!(p.x > 0.0, "weapon is right of the eye: {p:?}");
    assert!(p.y < 0.0, "weapon is below the eye: {p:?}");
    assert!(p.z < -0.1, "weapon is in front of the eye: {p:?}");
    assert!(local.is_finite());
    // The rig sits inside the 68° / 16:9 frustum: the origin of the weapon
    // projects to the screen (not behind the camera, not off-screen).
    let cam = test_camera();
    let hud_cam = HudCamera::new(camera_world(&cam), cam.fov_y_deg.to_radians(), 16.0 / 9.0);
    let ndc = hud_cam
        .project(camera_world(&cam).transform_point3(p))
        .expect("weapon origin is in front of the camera");
    assert!(ndc.x.abs() < 1.0 && ndc.y.abs() < 1.0, "ndc {ndc:?}");
    assert!(ndc.x > 0.0, "right half of the screen: {ndc:?}");
    assert!(ndc.y < 0.0, "lower half of the screen: {ndc:?}");
}

#[test]
fn real_hud_model_aim_centres_scope_bone() {
    let Some(root) = real_root() else {
        eprintln!(
            "skip: read-only GlobalWar meshes root not present (tried {})",
            ROOTS.join(", ")
        );
        return;
    };
    let app = match ViewModelApp::load(root, HUD_MODEL, true) {
        Ok(app) => app,
        Err(e) => {
            eprintln!("skip {HUD_MODEL}: {e}");
            return;
        }
    };
    for line in app.report_lines() {
        println!("  {line}");
    }
    let stats = app.stats();
    assert!(stats.has_scope_bone, "model must carry the `wpn_scope` bone");
    assert!(stats.bones > 0);
    assert!(stats.forced_aim);
    assert!(stats.visible);
    // Forced aim snaps to the full aim weight on the first `update`; before
    // any frame the blend is still idle.
    assert!(!app.aim_blend.is_active(), "no frames rendered yet");

    // Solve the aim offset for the real model through the app's own rig path
    // (`solve_aim` + AimCache), exactly as the frame update does.
    let cam = test_camera();
    let aspect = 16.0 / 9.0;
    let cam_world = camera_world(&cam);
    let hud_cam = HudCamera::new(cam_world, cam.fov_y_deg.to_radians(), aspect);
    let item_root = cam_world * hud_rig_local();
    let mut app = app;
    let (aim, applied) = app.solve_aim(&hud_cam, item_root, 1.0);
    assert_eq!(aim.status, AimStatus::Solved, "aim status {:?}", aim.status);
    assert!(
        aim.applied_ndc.length() <= NDC_EPS,
        "applied ndc {:?}",
        aim.applied_ndc
    );
    assert!(
        aim.offset.length() > 1e-3,
        "expected a non-trivial offset for the hip rig, got {:?}",
        aim.offset
    );
    // Independent verification: the bone through the chain of the *applied*
    // model transform (`model * bind_global`) must project to the centre.
    let scope = app.model.bones.get(SCOPE_BONE).expect("wpn_scope bind matrix");
    let scope_world = applied.transform_point3(scope.transform_point3(Vec3::ZERO));
    let ndc = hud_cam.project(scope_world).expect("scope in front of camera");
    assert!(
        ndc.length() <= NDC_EPS,
        "model * bind_global projection = {ndc:?}"
    );
    // The viewmodel crate's own re-evaluation agrees.
    let rig = ViewModelRig::new(item_root);
    let mount = ScopeMount::new();
    let params = AimParams::default();
    let projected = project_after_offset(
        &hud_cam,
        &rig,
        &mount,
        &EmptyBones,
        &app.model.bones,
        params.rotation_mode,
        params.slot,
        aim.offset,
    )
    .expect("chain with offset");
    assert!(
        projected.length() <= NDC_EPS,
        "project_after_offset = {projected:?}"
    );
    // The applied transform is the rig translated by the world offset:
    // `T(camera_rot * R * offset) * item_root`.
    let delta = hud_cam.cam_base_to_world_delta(
        params.rotation_mode.cam_base_rot(&mount),
        aim.offset,
    );
    let expected = Mat4::from_translation(delta) * item_root;
    for i in 0..16 {
        assert!(
            (applied.to_cols_array()[i] - expected.to_cols_array()[i]).abs() < 1e-5,
            "applied item_root differs at {i}"
        );
    }
    // The cache memoises: the same camera + parameters hit without solving.
    let (again, _) = app.solve_aim(&hud_cam, item_root, 1.0);
    assert_eq!(again, aim);
    let cache = app.stats();
    assert_eq!(cache.aim_solves, 1, "second identical solve must hit the cache");
    assert_eq!(cache.aim_hits, 1);
    assert_eq!(cache.last_status, AimStatus::Solved);
    assert!(cache.last_applied_ndc.length() <= NDC_EPS);

    // Add a distinct laser bone to the fixture and keep the selected sight.
    app.model.bones.push("dot", Mat4::from_translation(Vec3::new(0.10, 0.02, 0.03)));
    app.laser = Some(super::laser::LaserState::new(LaserConfig::dot("test")));
    app.aim_cache.invalidate();
    let (with_laser, applied_with_laser) = app.solve_aim(&hud_cam, item_root, 1.0);
    assert_eq!(with_laser.status, AimStatus::Solved);
    assert!(applied.abs_diff_eq(applied_with_laser, NDC_EPS));
}

#[test]
fn aim_fallback_without_scope_bone_keeps_the_hip_transform() {
    let Some(root) = real_root() else {
        eprintln!(
            "skip: read-only GlobalWar meshes root not present (tried {})",
            ROOTS.join(", ")
        );
        return;
    };
    // A real weapon model without a `wpn_scope` bone (the plain world AK),
    // when present, must stay at the hip transform with a MissingBone status.
    let rel = "dynamics/weapons/wpn_bas/wpn_ak74u_isg/wpn_ak74u_isg_world.ogf";
    let Ok(mut app) = ViewModelApp::load(root, rel, true) else {
        eprintln!("skip {rel}: not loadable");
        return;
    };
    if app.stats().has_scope_bone {
        eprintln!("skip {rel}: unexpectedly has `wpn_scope`");
        return;
    }
    let cam = test_camera();
    let cam_world = camera_world(&cam);
    let hud_cam = HudCamera::new(cam_world, cam.fov_y_deg.to_radians(), 16.0 / 9.0);
    let item_root = cam_world * hud_rig_local();
    let (aim, applied) = app.solve_aim(&hud_cam, item_root, 1.0);
    assert_eq!(aim.status, AimStatus::MissingBone);
    assert_eq!(aim.offset, Vec3::ZERO);
    assert_eq!(aim.applied_ndc, glam::Vec2::ZERO);
    for i in 0..16 {
        assert_eq!(
            applied.to_cols_array()[i],
            item_root.to_cols_array()[i],
            "fallback must keep the hip transform"
        );
    }
}

#[test]
fn aim_offset_is_solved_from_the_current_pose() {
    let Some(root) = real_root() else {
        eprintln!(
            "skip: read-only GlobalWar meshes root not present (tried {})",
            ROOTS.join(", ")
        );
        return;
    };
    let Ok(mut app) = ViewModelApp::load(root, HUD_MODEL, true) else {
        eprintln!("skip {HUD_MODEL}: not loadable");
        return;
    };
    if !app.stats().has_scope_bone {
        eprintln!("skip {HUD_MODEL}: no `wpn_scope` bone");
        return;
    }
    let cam = test_camera();
    let cam_world = camera_world(&cam);
    let hud_cam = HudCamera::new(cam_world, cam.fov_y_deg.to_radians(), 16.0 / 9.0);
    let item_root = cam_world * hud_rig_local();
    let (rest_aim, _) = app.solve_aim(&hud_cam, item_root, 1.0);
    assert_eq!(rest_aim.status, AimStatus::Solved);
    let rev_before = app.stats().pose_rev;
    let solves_before = app.stats().aim_solves;

    // A non-rest pose (like a future idle/reload animation frame): move the
    // `wpn_scope` bone and feed the pose through `set_pose`.
    let mut pose = app.bind_pose();
    let scope_id = app
        .skeleton()
        .find_bone(SCOPE_BONE)
        .expect("`wpn_scope` bone index");
    pose.bones[scope_id].translation += Vec3::new(0.05, 0.04, -0.03);
    app.set_pose(&pose).expect("pose update");

    let stats = app.stats();
    assert_eq!(stats.pose_rev, rev_before + 1, "pose revision must bump");
    // The skinning palette now really moves the scope bone (the rest pose
    // palette is the identity).
    let moved = app.model.palette[scope_id].to_cols_array();
    let identity = Mat4::IDENTITY.to_cols_array();
    assert!(
        moved
            .iter()
            .zip(identity.iter())
            .any(|(a, b)| (a - b).abs() > 1e-4),
        "pose palette must differ from the rest identity"
    );

    // The aim offset is re-solved from the current pose matrices (the cache
    // key changed with the pose revision — no stale idle/rest offset).
    let (pose_aim, applied) = app.solve_aim(&hud_cam, item_root, 1.0);
    assert_eq!(pose_aim.status, AimStatus::Solved);
    assert!(
        pose_aim.applied_ndc.length() <= NDC_EPS,
        "posed applied ndc {:?}",
        pose_aim.applied_ndc
    );
    assert!(
        (pose_aim.offset - rest_aim.offset).length() > 1e-3,
        "offset must follow the pose: rest {:?}, posed {:?}",
        rest_aim.offset,
        pose_aim.offset
    );
    assert!(
        app.stats().aim_solves > solves_before,
        "pose revision must invalidate the aim cache"
    );
    // Independent check: the *current pose* scope bone (`model.bones` rebuilt
    // by `set_pose`) through the applied model transform lands in the centre.
    let scope = app.model.bones.get(SCOPE_BONE).expect("posed wpn_scope");
    let ndc = hud_cam
        .project(applied.transform_point3(scope.transform_point3(Vec3::ZERO)))
        .expect("scope in front of camera");
    assert!(ndc.length() <= NDC_EPS, "posed model projection {ndc:?}");

    // Back to the rest pose: the rest offset returns and the palette is the
    // identity again.
    app.reset_pose();
    let (again, _) = app.solve_aim(&hud_cam, item_root, 1.0);
    assert_eq!(again.status, AimStatus::Solved);
    assert!(
        (again.offset - rest_aim.offset).length() < 1e-5,
        "reset_pose must restore the rest offset"
    );
    for m in &app.model.palette {
        let cols = m.to_cols_array();
        assert!(
            cols.iter()
                .zip(identity.iter())
                .all(|(a, b)| (a - b).abs() < 1e-5),
            "rest palette must be the identity"
        );
    }
}

// --- Laser sight (ЛЦУ, plan 48 §4.1) --------------------------------------

use gwe_items::hud::LaserConfig;
use gwe_physics::{BodyDesc, CharacterControllerDesc, ColliderShape, PhysicsWorld, Vec3 as PVec3};
use gwe_physics_rapier::RapierPhysicsWorld;
use gwe_render::LaserDot;

use super::laser::{
    cast_laser_ray, laser_dot_from_hit, laser_ray, solve_laser, LaserHit, LaserSolve, LaserWorld,
    HIT_BIAS_M,
};

/// Static wall at `z = z_wall` (facing the camera at the origin looking -Z),
/// 40 x 40 m, 1 m thick.
fn wall_world(z_wall: f32) -> RapierPhysicsWorld {
    let mut world = RapierPhysicsWorld::new();
    world
        .add_body(
            &BodyDesc::static_body(ColliderShape::cuboid(500.0, 500.0, 0.5))
                .at(PVec3::new(0.0, 0.0, z_wall - 0.5)),
        )
        .expect("wall body");
    world.step(1.0 / 60.0);
    world
}

#[test]
fn laser_disabled_mode_creates_nothing() {
    // `from_cli_with_laser(.., None)` never touches the asset root (even a
    // non-existent one) and creates no app / laser state.
    let missing_root = r"Z:\definitely\not\an\asset\root";
    assert!(ViewModelApp::from_cli_with_laser(missing_root, None, false, None)
        .expect("disabled mode never fails")
        .is_none());
    assert!(ViewModelApp::from_cli_with_laser(missing_root, None, true, None)
        .expect("disabled mode never fails")
        .is_none());
    // A model loaded without `--laser` has no laser state, no dot-mesh filter
    // and reports the disabled status (zero rays, zero renderer calls).
    let Some(root) = real_root() else {
        eprintln!("skip: read-only GlobalWar meshes root not present");
        return;
    };
    let Ok(app) = ViewModelApp::load(root, HUD_MODEL, false) else {
        eprintln!("skip {HUD_MODEL}: not loadable");
        return;
    };
    assert!(!app.laser_enabled(), "laser is off without --laser");
    assert!(app.model.dot_mesh.is_none(), "mesh is not filtered without --laser");
    let stats = app.stats();
    assert!(!stats.laser);
    assert_eq!(stats.laser_status, super::laser::LaserStatus::Disabled);
    assert_eq!(stats.laser_rays, 0);
    assert_eq!(stats.laser_hits, 0);
    assert_eq!(app.laser_stats(), super::laser::LaserStats::default());
    // `bone_world` needs a frame (`update`); before it there is no transform.
    assert!(app.bone_world("dot").is_none());
}

#[test]
fn laser_ray_hits_the_wall_and_projects_onto_the_dot_bone() {
    let cfg = LaserConfig::dot("test");
    let world = wall_world(-10.0);
    let lw = LaserWorld { world: &world, exclude_character: None };
    let cam = Vec3::new(0.0, 1.7, 0.0);
    let view = Camera {
        position: cam,
        target: cam + Vec3::new(0.0, 0.0, -10.0),
        up: Vec3::Y,
        fov_y_deg: 68.0,
        near: 0.05,
        far: 700.0,
    };
    let aspect = 16.0 / 9.0;
    let vp = view.view_proj(aspect);
    let ndc_of = |p: Vec3| -> glam::Vec2 {
        let c = vp * p.extend(1.0);
        glam::Vec2::new(c.x / c.w, c.y / c.w)
    };

    // The dot bone sits off-centre in front of the camera (hip pose).
    let dot = cam + Vec3::new(0.9, -0.5, -0.6);
    let solve = solve_laser(cam, dot, &cfg, &lw);
    let LaserSolve::Hit { dot: glow, point, distance, .. } = solve else {
        panic!("expected a hit on the wall, got {solve:?}");
    };
    // The wall is at z = -10 (front face): distance along the ray to z = -10.
    let expected_t = 10.0 / (dot - cam).normalize().z.abs();
    assert!((distance - expected_t).abs() < 1e-2, "distance {distance} vs {expected_t}");
    assert!((point.z + 10.0).abs() < 1e-2, "hit point {point:?} is not on the wall");
    // The biased dot position: 6 mm toward the camera from the hit.
    let biased = Vec3::from_array(glow.position);
    let to_cam = (cam - point).normalize();
    assert!((biased - (point + to_cam * HIT_BIAS_M)).length() < 1e-4, "{biased:?} vs {point:?}");
    assert!(((biased - point).length() - HIT_BIAS_M).abs() < 1e-4);
    // Colour / size / intensity come from the LaserConfig record.
    assert_eq!(glow.color, cfg.color);
    assert_eq!(glow.radius_m, cfg.glow_radius);
    assert_eq!(glow.min_px, cfg.min_pixels);
    assert_eq!(glow.max_px, cfg.max_pixels);
    assert!(glow.intensity > 0.0 && glow.intensity <= 6.0);
    assert!(glow.sanitized().is_some());
    // The screen projection of the hit and of the dot glow coincide with the
    // projection of the `dot` bone (same ray from the camera, NDC <= 1e-3).
    let ndc_dot = ndc_of(dot);
    let ndc_hit = ndc_of(point);
    let ndc_glow = ndc_of(biased);
    assert!((ndc_hit - ndc_dot).length() <= 1e-3, "hit {ndc_hit:?} vs bone {ndc_dot:?}");
    assert!((ndc_glow - ndc_dot).length() <= 1e-3, "glow {ndc_glow:?} vs bone {ndc_dot:?}");
    assert!(ndc_dot.x > 0.0 && ndc_dot.y < 0.0, "off-centre hip dot: {ndc_dot:?}");

    // A wall beyond the laser range is a miss (the glow is cleared).
    let far_world = wall_world(-30.0);
    let far = LaserWorld { world: &far_world, exclude_character: None };
    let short = cfg.clone().with_range(10.0);
    assert_eq!(solve_laser(cam, dot, &short, &far), LaserSolve::Miss);
    // And a different range hits the same wall.
    let hit = solve_laser(cam, dot, &cfg.clone().with_range(100.0), &far);
    assert!(matches!(hit, LaserSolve::Hit { .. }), "{hit:?}");

    // Moving the camera or the dot bone moves the hit.
    let cam2 = cam + Vec3::new(0.0, 0.0, -2.0);
    let solve2 = solve_laser(cam2, cam2 + Vec3::new(0.9, -0.5, -0.6), &cfg, &lw);
    let LaserSolve::Hit { point: point2, distance: dist2, .. } = solve2 else {
        panic!("expected a hit after moving the camera");
    };
    // Same direction, the camera moved 2 m closer along -Z: 8 m of wall
    // distance left along the ray direction (z component of the unit ray).
    let dir_z = (dot - cam).normalize().z.abs();
    assert!((dist2 - 8.0 / dir_z).abs() < 1e-2, "distance after moving {dist2}");
    assert!((point2 - point).length() > 0.1, "hit must follow the camera");
    let dot3 = cam + Vec3::new(-0.4, 0.6, -0.6);
    let LaserSolve::Hit { point: point3, .. } = solve_laser(cam, dot3, &cfg, &lw) else {
        panic!("expected a hit after moving the dot");
    };
    assert!((point3 - point).length() > 0.1, "hit must follow the dot bone");
    assert!((ndc_of(point3) - ndc_of(dot3)).length() <= 1e-3);

    // A dot bone at the camera is a degenerate ray (never NaN).
    assert_eq!(solve_laser(cam, cam, &cfg, &lw), LaserSolve::Degenerate);
    // Non-finite input never panics.
    assert!(laser_ray(Vec3::new(f32::NAN, 0.0, 0.0), dot, 100.0).is_none());
    assert_eq!(
        laser_dot_from_hit(cam, &LaserHit { point: Vec3::ZERO, distance: 1.0 }, &cfg),
        laser_dot_from_hit(cam, &LaserHit { point: Vec3::ZERO, distance: 1.0 }, &cfg)
    );
}

#[test]
fn laser_ray_excludes_the_players_own_capsule() {
    let cfg = LaserConfig::dot("test");
    let mut world = RapierPhysicsWorld::new();
    world
        .add_body(
            &BodyDesc::static_body(ColliderShape::cuboid(500.0, 500.0, 0.5))
                .at(PVec3::new(0.0, 0.0, -10.5)),
        )
        .expect("wall");
    // A capsule between the camera and the wall (like the player's own body).
    let character = world
        .create_character(&CharacterControllerDesc::human(PVec3::new(0.0, 1.7, -3.0)))
        .expect("character capsule");
    world.step(1.0 / 60.0);
    let cam = Vec3::new(0.0, 1.7, 0.0);
    let dot = cam + Vec3::new(0.0, 0.0, -1.0);
    // Excluding the character: the ray goes through and hits the wall.
    let own = LaserWorld { world: &world, exclude_character: Some(character) };
    let LaserSolve::Hit { point, distance, .. } = solve_laser(cam, dot, &cfg, &own) else {
        panic!("expected the wall behind the capsule");
    };
    assert!((point.z + 10.0).abs() < 1e-2, "hit {point:?}");
    assert!((distance - 10.0).abs() < 1e-2, "distance {distance}");
    // Without the exclusion the capsule itself stops the ray.
    let blocked = LaserWorld { world: &world, exclude_character: None };
    let LaserSolve::Hit { distance: d2, .. } = solve_laser(cam, dot, &cfg, &blocked) else {
        panic!("the capsule must block the ray");
    };
    assert!(d2 < 3.0, "capsule hit expected before the wall, got {d2}");
    // Sanity: the raw cast helper rejects invalid rays.
    let ray = laser_ray(cam, dot, 100.0).unwrap();
    assert!(cast_laser_ray(&own, &ray).is_some());
}

#[test]
fn real_laser_model_with_dot_bone_aims_and_traces() {
    let Some(root) = real_root() else {
        eprintln!("skip: read-only GlobalWar meshes root not present");
        return;
    };
    // HUD models with a `dot` bone (checked in order; skipped when not installed).
    let candidates = [
        HUD_MODEL,
        "dynamics/weapons/wpn_bas/wpn_ak74u_isg/wpn_ak74u_isg_hud.ogf",
        "dynamics/weapons/wpn_9a91/wpn_9a91.ogf",
        "dynamics/weapons/wpn_addon_world_models/wpn_scope_bossxe_world.ogf",
    ];
    let mut found: Option<(ViewModelApp, &'static str)> = None;
    for rel in candidates {
        let Ok(app) = ViewModelApp::load_with_laser(root, rel, true, Some(LaserConfig::dot("test")))
        else {
            continue;
        };
        if app.model.bones.get("dot").is_some() {
            found = Some((app, rel));
            break;
        }
    }
    let Some((mut app, rel)) = found else {
        eprintln!("skip: no installed HUD model with a `dot` bone");
        return;
    };
    for line in app.report_lines() {
        println!("  {line}");
    }
    assert!(app.laser_enabled());
    assert!(app.stats().laser);
    assert_eq!(app.stats().laser_status, super::laser::LaserStatus::Disabled, "no laser frame yet");
    // Dot mesh filter: the bone is there; a model with geometry on `dot` has
    // it stripped (compacted), a model without keeps its mesh whole.
    let dot_stats = app.model.dot_mesh.clone().expect("laser load records dot mesh stats");
    assert!(dot_stats.bone_found, "{rel}: dot bone missing in the filter stats");
    assert_eq!(dot_stats.bone, "dot");
    if dot_stats.applied {
        assert!(dot_stats.removed_triangles > 0);
        assert_eq!(
            dot_stats.kept_triangles + dot_stats.removed_triangles,
            dot_stats.source_triangles
        );
        assert_eq!(
            dot_stats.kept_vertices + dot_stats.removed_vertices,
            dot_stats.source_vertices
        );
        assert_eq!(app.model.mesh.indices.len() / 3, dot_stats.kept_triangles);
        assert_eq!(app.model.mesh.vertices.len(), dot_stats.kept_vertices);
        assert!(app.model.mesh.validate().is_ok());
    } else {
        assert_eq!(dot_stats.removed_triangles, 0);
        assert_eq!(app.model.mesh.indices.len() / 3, dot_stats.source_triangles);
    }
    // The laser can supply the aim target when there is no primary sight.
    let cam = test_camera();
    let aspect = 16.0 / 9.0;
    let cam_world = camera_world(&cam);
    let hud_cam = HudCamera::new(cam_world, cam.fov_y_deg.to_radians(), aspect);
    let item_root = cam_world * hud_rig_local();
    let (aim, applied) = app.solve_aim(&hud_cam, item_root, 1.0);
    assert_eq!(aim.status, AimStatus::Solved, "aim status {:?}", aim.status);
    assert!(aim.applied_ndc.length() <= NDC_EPS, "applied ndc {:?}", aim.applied_ndc);
    let dot_bone = app.model.bones.get("dot").expect("dot bone");
    let dot_world = applied.transform_point3(dot_bone.transform_point3(Vec3::ZERO));
    let ndc = hud_cam.project(dot_world).expect("dot in front of camera");
    let has_sight = app.model.has_scope_bone;
    if has_sight {
        let laser = app.laser.take();
        let (_, without_laser) = app.solve_aim(&hud_cam, item_root, 1.0);
        app.laser = laser;
        assert!(applied.abs_diff_eq(without_laser, NDC_EPS));
    } else {
        assert!(ndc.length() <= NDC_EPS, "applied * dot projection {ndc:?}");
    }
    // `bone_world` exposes the same world matrix of the current pose.
    app.set_applied_for_test(applied);
    let bw = app.bone_world("dot").expect("bone_world(dot)");
    assert!((bw.transform_point3(Vec3::ZERO) - dot_world).length() < 1e-4);
    // `aim.scope_world` is the bone *before* the offset; the applied matrix
    // moves it to the screen centre (offset is non-trivial for the hip rig).
    assert!(aim.offset.length() > 1e-3, "expected a non-trivial offset, got {:?}", aim.offset);

    // The wall hit projects to the laser bone, which can be off centre.
    let world = wall_world(-20.0);
    let lw = LaserWorld { world: &world, exclude_character: None };
    let cfg = LaserConfig::dot("test");
    let solve = solve_laser(cam.position, dot_world, &cfg, &lw);
    let LaserSolve::Hit { dot: glow, point, distance, .. } = solve else {
        panic!("expected a wall hit, got {solve:?}");
    };
    assert!((point.z + 20.0).abs() < 1e-2, "hit {point:?}");
    assert!(distance > 1.0 && distance < 25.0, "distance {distance}");
    let hit_ndc = hud_cam.project(point).expect("hit in front of camera");
    assert!((hit_ndc - ndc).length() <= 1e-3, "hit NDC {hit_ndc:?}, dot {ndc:?}");
    let glow_pos = Vec3::from_array(glow.position);
    assert!((glow_pos - (point + (cam.position - point).normalize() * HIT_BIAS_M)).length() < 1e-4);
    assert!(glow.sanitized().is_some());
    let _ = LaserDot::new(glow.position);

    // A pose change moves the dot bone (and the laser point with it): the
    // solver re-centres the new pose (cache invalidated by the pose revision).
    let mut pose = app.bind_pose();
    let dot_id = app.skeleton().find_bone("dot").expect("dot bone index");
    pose.bones[dot_id].translation += Vec3::new(0.05, 0.04, -0.03);
    let rev_before = app.stats().pose_rev;
    app.set_pose(&pose).expect("pose update");
    assert_eq!(app.stats().pose_rev, rev_before + 1);
    let (aim2, applied2) = app.solve_aim(&hud_cam, item_root, 1.0);
    assert_eq!(aim2.status, AimStatus::Solved);
    assert!(aim2.applied_ndc.length() <= NDC_EPS, "posed ndc {:?}", aim2.applied_ndc);
    let dot_bone2 = app.model.bones.get("dot").expect("posed dot bone");
    let dot_world2 = applied2.transform_point3(dot_bone2.transform_point3(Vec3::ZERO));
    let ndc2 = hud_cam.project(dot_world2).expect("posed dot in front");
    if !has_sight {
        assert!(ndc2.length() <= NDC_EPS, "posed projection {ndc2:?}");
    }
    app.set_applied_for_test(applied2);
    let bw2 = app.bone_world("dot").expect("posed bone_world(dot)");
    assert!((bw2.transform_point3(Vec3::ZERO) - dot_world2).length() < 1e-4);
    let LaserSolve::Hit { point: point2, .. } = solve_laser(cam.position, dot_world2, &cfg, &lw)
    else {
        panic!("posed ray must hit the wall");
    };
    let hit_ndc2 = hud_cam.project(point2).expect("posed hit in front");
    assert!((hit_ndc2 - ndc2).length() <= 1e-3, "posed hit {hit_ndc2:?}, dot {ndc2:?}");
    // Without aim (hip) the dot bone is off-centre and the hit follows it.
    app.reset_pose();
    let hip_dot = item_root.transform_point3(
        app.model
            .bones
            .get("dot")
            .expect("rest dot")
            .transform_point3(Vec3::ZERO),
    );
    let hip_ndc = hud_cam.project(hip_dot).expect("hip dot in front");
    assert!(hip_ndc.length() > 0.05, "hip dot must be off-centre: {hip_ndc:?}");
    let LaserSolve::Hit { point: hip_hit, .. } = solve_laser(cam.position, hip_dot, &cfg, &lw)
    else {
        panic!("hip ray must hit the wall");
    };
    let hip_hit_ndc = hud_cam.project(hip_hit).expect("hip hit in front");
    assert!(
        (hip_hit_ndc - hip_ndc).length() <= 1e-3,
        "hip hit {hip_hit_ndc:?} vs bone {hip_ndc:?}"
    );
}

// --- Left hand / offhand + HUD profiles (plan 48, wave 2C-2) --------------

use gwe_items::hud::HudSlot;

/// Real GlobalWar root that carries the game configs (`<game>/gamedata/...`).
fn real_config_root() -> Option<&'static str> {
    ROOTS.iter().copied().find(|root| {
        std::path::Path::new(root)
            .join("gamedata/configs/creatures/actor.ltx")
            .is_file()
    })
}

#[test]
fn offhand_disabled_mode_creates_nothing_and_touches_no_files() {
    // No left model: `from_cli` returns `None` before opening the asset root —
    // even a non-existent root path is never touched.
    let missing_root = r"Z:\definitely\not\an\asset\root";
    assert!(OffhandApp::from_cli(missing_root, None, None)
        .expect("disabled mode never fails")
        .is_none());
    // A requested model on a missing root is a plain error message, not a
    // panic, and no app is created.
    let err = match OffhandApp::from_cli(missing_root, Some(HUD_MODEL), None) {
        Ok(_) => panic!("missing root must be reported, not loaded"),
        Err(e) => e,
    };
    assert!(!err.is_empty());
    // Invalid paths are rejected before any file access too.
    assert!(OffhandApp::from_cli(missing_root, Some("../evil.ogf"), None).is_err());
    // Detector / item classification is a pure path heuristic.
    assert_eq!(
        classify_offhand("dynamics/devices/dev_detector_2/dev_diolator_detector_2_hud.ogf"),
        OffhandKind::Detector
    );
    assert_eq!(
        classify_offhand("dynamics/weapons/wpn_9a91/wpn_9a91.ogf"),
        OffhandKind::Item
    );
    assert_eq!(OffhandKind::Detector.as_str(), "detector");
}

#[test]
fn left_rig_constant_places_the_offhand_left_below_and_in_front() {
    let local = hud_rig_local_left();
    let p = local.transform_point3(Vec3::ZERO);
    assert!(p.x < 0.0, "offhand is left of the eye: {p:?}");
    assert!(p.y < 0.0, "offhand is below the eye: {p:?}");
    assert!(p.z < -0.1, "offhand is in front of the eye: {p:?}");
    assert!(local.is_finite());
    // The rig sits inside the 68° / 16:9 frustum on the left / lower side.
    let cam = test_camera();
    let hud_cam = HudCamera::new(camera_world(&cam), cam.fov_y_deg.to_radians(), 16.0 / 9.0);
    let ndc = hud_cam
        .project(camera_world(&cam).transform_point3(p))
        .expect("offhand origin is in front of the camera");
    assert!(ndc.x.abs() < 1.0 && ndc.y.abs() < 1.0, "ndc {ndc:?}");
    assert!(ndc.x < 0.0, "left half of the screen: {ndc:?}");
    assert!(ndc.y < 0.0, "lower half of the screen: {ndc:?}");
}

#[test]
fn real_offhand_model_loads_and_reports_anchor_fallback() {
    let Some(root) = real_root() else {
        eprintln!("skip: read-only GlobalWar meshes root not present");
        return;
    };
    let rel = "dynamics/weapons/wpn_9a91/wpn_9a91.ogf";
    let app = match OffhandApp::load(root, rel, None) {
        Ok(app) => app,
        Err(e) => {
            eprintln!("skip {rel}: {e}");
            return;
        }
    };
    for line in app.report_lines() {
        println!("  {line}");
    }
    let stats = app.stats();
    assert!(stats.visible);
    assert!(stats.bones > 0);
    assert_eq!(stats.kind, OffhandKind::Item);
    assert!(!stats.detector);
    assert_eq!(stats.anchor_bone, "l_hand");
    // A weapon HUD model has no `l_hand` hands bone: safe fallback (reported,
    // never a panic) and the rig still sits on the left.
    assert!(!stats.anchor_found, "wpn_9a91 must not have the hands anchor bone");
    assert!(!stats.profile_applied);
    assert!(stats.rig_offset[0] < 0.0 && stats.rig_offset[1] < 0.0 && stats.rig_offset[2] < 0.0);
    assert_eq!(stats.frames, 0);
    assert_eq!(app.model_path(), rel);
    // A detector HUD model loads into the same left slot and is classified as
    // a detector (no inventory logic behind it — H2 hook only).
    let det = "dynamics/devices/dev_detector_2/dev_diolator_detector_2_hud.ogf";
    match OffhandApp::load(root, det, None) {
        Ok(app) => {
            for line in app.report_lines() {
                println!("  {line}");
            }
            let stats = app.stats();
            assert_eq!(stats.kind, OffhandKind::Detector);
            assert!(stats.detector);
            assert!(stats.bones > 0);
        }
        Err(e) => eprintln!("skip {det}: {e}"),
    }
}

#[test]
fn both_hands_load_together_with_independent_state() {
    let Some(root) = real_root() else {
        eprintln!("skip: read-only GlobalWar meshes root not present");
        return;
    };
    let Ok(right) = ViewModelApp::load(root, HUD_MODEL, true) else {
        eprintln!("skip {HUD_MODEL}: not loadable");
        return;
    };
    let left_rel = "dynamics/weapons/wpn_9a91/wpn_9a91.ogf";
    let Ok(offhand) = OffhandApp::load(root, left_rel, None) else {
        eprintln!("skip {left_rel}: not loadable");
        return;
    };
    let rs = right.stats();
    let ls = offhand.stats();
    assert!(rs.visible && rs.forced_aim && rs.has_scope_bone && rs.bones > 0);
    assert!(ls.visible && ls.bones > 0);
    assert_ne!(right.model_path(), offhand.model_path());
    // Right-hand aim/laser state stays untouched by the offhand: no laser
    // without `--laser`, no frames before the first update.
    assert!(!right.laser_enabled());
    assert_eq!(rs.laser_rays, 0);
    assert_eq!(ls.frames, 0);
    let mut offhand = offhand;
    offhand.set_visible(false);
    assert!(!offhand.stats().visible);
    assert!(!offhand.is_visible());
}

#[test]
fn hud_profiles_resolve_real_configs_and_apply_measures() {
    let Some(root) = real_config_root() else {
        eprintln!("skip: no real configs at {}", ROOTS.join(", "));
        return;
    };
    let req = HudProfileRequest {
        suit: Some("outfit_novice_base"),
        right_item: Some("wpn_ak74u_isg"),
        left_item: Some("wpn_eft_9a91"),
    };
    let profiles = HudProfiles::from_configs(std::path::Path::new(root), &req);
    for line in &profiles.report {
        println!("  {line}");
    }
    assert!(profiles.counts.slot_profiles > 80, "{:?}", profiles.counts);
    assert!(profiles.counts.hands_bindings > 100);
    assert!(profiles.counts.rigs > 250);
    assert!(profiles.counts.lasers > 20);
    // Two independent item slots (H2 hook) resolved from the real configs.
    assert_eq!(profiles.rig_state.active_slots(), 2);
    assert_eq!(profiles.rig_state.right().item_section(), Some("wpn_ak74u_isg"));
    assert_eq!(profiles.rig_state.left().item_section(), Some("wpn_eft_9a91"));
    assert_eq!(profiles.rig_state.snapshot().active_slots(), 2);

    let right = profiles.right.as_ref().expect("right profile");
    assert_eq!(right.hands_section.as_deref(), Some("actor_hud_05"));
    assert_eq!(right.item_section.as_deref(), Some("wpn_ak74u_isg"));
    assert_eq!(right.hud_section.as_deref(), Some("wpn_ak74u_isg_hud"));
    assert_eq!(
        right.visual.as_deref(),
        Some("dynamics/weapons/wpn_bas/wpn_ak74u_isg/wpn_ak74u_isg_hud.ogf")
    );
    let measures = right.measures.as_ref().expect("ak74u measures");
    assert!(measures.widescreen, "16:9 variant selected by the parser");
    assert!(measures.has_16x9);
    assert!((measures.hands_attach.pos[0] - 0.0562).abs() < 1e-4, "{:?}", measures.hands_attach.pos);
    assert!((measures.hands_attach.pos[1] + 0.04094).abs() < 1e-4);
    assert!((measures.hands_attach.pos[2] + 0.03).abs() < 1e-4);
    assert!((right.fov.expect("ak74u hud_fov") - 0.78).abs() < 1e-4);
    assert_eq!(right.anchor_for_slot(HudSlot::Right), Some("lead_gun"));
    assert_eq!(right.anchor_for_slot(HudSlot::Left), Some("l_hand"));
    // The measures + hud_fov move the right rig from the built-in constant.
    let base_right = hud_rig_local().transform_point3(Vec3::ZERO);
    let prof_right = profiles.rig_local(HudSlot::Right).transform_point3(Vec3::ZERO);
    assert!(
        (prof_right - base_right).length() > 1e-3,
        "{prof_right:?} vs {base_right:?}"
    );
    assert!(prof_right.is_finite());

    let left = profiles.left.as_ref().expect("left profile");
    assert_eq!(left.hands_section.as_deref(), Some("actor_hud_05"));
    assert_eq!(left.item_section.as_deref(), Some("wpn_eft_9a91"));
    assert_eq!(left.hud_section.as_deref(), Some("wpn_eft_9a91_hud"));
    assert_eq!(
        left.visual.as_deref(),
        Some("dynamics/weapons/wpn_eft_9a91/wpn_eft_9a91_hud.ogf")
    );
    let left_measures = left.measures.as_ref().expect("9a91 measures");
    assert!((left_measures.hands_attach.pos[2] - 0.177461).abs() < 1e-4);
    assert!(left.fov.is_none(), "9a91 has no hud_fov key");
    // The left slot mirrors the X delta of its own profile.
    let base_left = hud_rig_local_left().transform_point3(Vec3::ZERO);
    let prof_left = profiles.rig_local(HudSlot::Left).transform_point3(Vec3::ZERO);
    assert!(
        (prof_left - base_left).length() > 1e-3,
        "{prof_left:?} vs {base_left:?}"
    );
    assert!(prof_left.is_finite());
    // The offhand rig uses the left profile (measures + fov) and reports the
    // anchor bone check against its own skeleton.
    let offhand = match OffhandApp::load(root, left.visual.as_deref().unwrap(), Some(left.clone()))
    {
        Ok(app) => app,
        Err(e) => {
            eprintln!("skip offhand with profile: {e}");
            return;
        }
    };
    let stats = offhand.stats();
    assert!(stats.profile_applied);
    assert!((stats.rig_offset[0] - prof_left.x).abs() < 1e-4, "{:?}", stats.rig_offset);
    assert!((stats.rig_offset[1] - prof_left.y).abs() < 1e-4);
    assert!((stats.rig_offset[2] - prof_left.z).abs() < 1e-4);
}

#[test]
fn hud_profiles_fall_back_safely_on_missing_sections_and_roots() {
    // Missing root: empty registries, no panic, built-in rig constants.
    let missing = std::path::Path::new(r"Z:\definitely\not\an\asset\root");
    let req = HudProfileRequest {
        suit: Some("actor_hud"),
        right_item: Some("wpn_groza"),
        left_item: Some("wpn_9a91"),
    };
    let empty = HudProfiles::from_configs(missing, &req);
    assert_eq!(empty.counts.slot_profiles, 0);
    assert_eq!(empty.counts.rigs, 0);
    assert_eq!(empty.rig_state.active_slots(), 0);
    assert_eq!(
        empty.rig_local(HudSlot::Right).to_cols_array(),
        hud_rig_local().to_cols_array()
    );
    assert_eq!(
        empty.rig_local(HudSlot::Left).to_cols_array(),
        hud_rig_local_left().to_cols_array()
    );
    assert!(empty.right_visual().is_none());
    assert!(empty.left_visual().is_none());

    let Some(root) = real_config_root() else {
        eprintln!("skip: no real configs at {}", ROOTS.join(", "));
        return;
    };
    // Unknown suit + unknown item section: the profile resolves the default
    // hands section (actor_hud) and falls back to the constants for the rig.
    let req = HudProfileRequest {
        suit: Some("no_such_outfit_xyz"),
        right_item: Some("no_such_weapon_xyz"),
        left_item: None,
    };
    let fallback = HudProfiles::from_configs(std::path::Path::new(root), &req);
    assert!(fallback.counts.slot_profiles > 0);
    assert_eq!(fallback.rig_state.active_slots(), 0, "unknown item is not in the rig state");
    let right = fallback.right.as_ref().expect("right profile");
    assert_eq!(right.hands_section.as_deref(), Some("actor_hud"));
    assert!(right.visual.is_none(), "hands cannot replace an unresolved item");
    assert!(right.measures.is_none(), "actor_hud has no measures");
    assert_eq!(
        fallback.rig_local(HudSlot::Right).to_cols_array(),
        hud_rig_local().to_cols_array(),
        "unknown item section falls back to the built-in constants"
    );
    // A suit section that names another hands profile (outfit binding) is
    // resolved through `HudHandsBindingRegistry`.
    let req = HudProfileRequest {
        suit: Some("outfit_novice_base"),
        right_item: None,
        left_item: None,
    };
    let suit = HudProfiles::from_configs(std::path::Path::new(root), &req);
    let right = suit.right.as_ref().expect("right profile");
    assert_eq!(right.hands_section.as_deref(), Some("actor_hud_05"));
    assert_eq!(
        right.visual.as_deref(),
        Some("dynamics/weapons/wpn_hand/wpn_hand_no_outfit.ogf")
    );
    assert!(right.anchors.iter().any(|a| a.bone == "lead_gun"));
    assert!(right.anchors.iter().any(|a| a.bone == "l_hand"));
}

#[test]
fn depth_adjustment_tracks_the_camera_axis_for_both_slots() {
    let hud = Framing { fov: 60.0, offset: -0.04, laser_zero: false, grip_lock: false };
    for rig in [hud_rig_local(), hud_rig_local_left()] {
        let shifted = hud.place(rig);
        let delta = shifted.transform_point3(Vec3::ZERO) - rig.transform_point3(Vec3::ZERO);
        assert!((delta - Vec3::Z * 0.04).length() < 1e-6);
        assert_eq!(shifted.transform_vector3(Vec3::Z), rig.transform_vector3(Vec3::Z));
        assert_eq!(Framing { fov: 80.0, ..hud }.place(rig), shifted);
    }
}
