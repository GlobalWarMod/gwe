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
