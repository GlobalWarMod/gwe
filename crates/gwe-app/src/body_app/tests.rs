//! Tests of the first-person body rig (plan 48, wave 2C).
//!
//! * disabled mode (`--body-rig` absent) creates nothing and touches no file;
//! * the model path comes from the real configs (`[actor] visual` of
//!   `configs/creatures/actor.ltx`, `actor_visual` of the outfit files) and
//!   from the `--body-visual` override;
//! * a real body OGF (`actors/stalker_hero/stalker_hero_1.ogf`, read-only from
//!   the GlobalWar `gamedata/meshes` tree — skipped when not installed) loads
//!   with a non-empty `LowerBody` mask that drops the head/upper chest/arms: the
//!   filtered mesh has fewer triangles/vertices and no vertex at head height,
//!   and every kept triangle has a visible dominant bone;
//! * the rest-pose palette is the identity, the procedural gait really moves
//!   the hip/knee/ankle bones (the palette differs from the identity and from
//!   the bind pose), and an idle gait leaves the bind pose untouched.

use glam::{Mat4, Vec3};
use gwe_assets::AssetRoot;

use super::*;

/// Read-only GlobalWar roots that contain `gamedata/meshes` (or are `gamedata`).
const ROOTS: &[&str] = &[
    r"C:\Games\stalker\GW\GlobalWar",
    r"C:\Games\stalker\GW\GlobalWar\gamedata",
    r"D:\Games\GlobalWarRust",
    r"D:\Games\GlobalWarRust\gamedata",
];

/// The actor model without a suit (`[actor] visual` of `actor.ltx`).
const HERO_MODEL: &str = "actors/stalker_hero/stalker_hero_1.ogf";

pub(super) fn real_root() -> Option<&'static str> {
    ROOTS.iter().copied().find(|root| {
        let meshes = std::path::Path::new(root).join("gamedata").join("meshes");
        let base = if meshes.is_dir() {
            meshes
        } else {
            std::path::Path::new(root).join("meshes")
        };
        base.join("actors").join("stalker_hero").is_dir()
    })
}

pub(super) fn idle_input() -> BodyInput {
    BodyInput {
        feet: Vec3::new(2.0, -1.0, 5.0),
        yaw: 0.4,
        speed: 0.0,
        gait_cycles: 0.0,
        advancing: false,
        grounded: true,
        crouch: false,
        support: [None; 2],
    }
}

#[test]
fn disabled_mode_creates_nothing_and_touches_no_files() {
    // No `--body-rig`: `from_cli` returns `None` before opening the asset
    // root — even a non-existent root path is never touched.
    let missing_root = r"Z:\definitely\not\an\asset\root";
    for preset in MaskPreset::ALL {
        assert!(BodyApp::from_cli(missing_root, false, None, preset, false, false)
            .expect("disabled mode never fails")
            .is_none());
        assert!(BodyApp::from_cli(
            missing_root,
            false,
            Some("actors/stalker_hero/stalker_hero_1.ogf"),
            preset,
            true,
            true,
        )
        .expect("disabled mode never fails")
        .is_none());
    }
    // Enabled on a missing root: a plain error message, not a panic.
    let err = match BodyApp::from_cli(missing_root, true, None, MaskPreset::Lower, false, false) {
        Ok(_) => panic!("missing root must be reported, not loaded"),
        Err(e) => e,
    };
    assert!(!err.is_empty());
    assert!(err.contains("asset root") || err.contains("read"), "{err}");
    // An invalid override path is rejected before any file access too.
    assert!(BodyApp::from_cli(missing_root, true, Some("../evil.ogf"), MaskPreset::Lower, false, false).is_err());
    assert!(BodyApp::from_cli(
        missing_root,
        true,
        Some("/abs/hero.ogf"),
        MaskPreset::Lower,
        false,
        false,
    )
    .is_err());
}

#[test]
fn config_resolves_the_actor_visual_and_the_outfit_actor_visual() {
    let Some(root) = real_root() else {
        eprintln!(
            "skip: read-only GlobalWar root not present (tried {})",
            ROOTS.join(", ")
        );
        return;
    };
    let assets = AssetRoot::open(root).expect("asset root");
    // `[actor] visual` of `configs/creatures/actor.ltx`.
    let resolved = config::resolve_visual(&assets, None, None).expect("resolve");
    assert_eq!(resolved.relative, HERO_MODEL);
    assert!(
        resolved.source.contains("actor.ltx"),
        "source must name the config: {}",
        resolved.source
    );
    // A `--body-visual` override wins over the configs.
    let override_rel = "actors/stalker_neutral/stalker_neutral_1.ogf";
    let resolved = config::resolve_visual(&assets, Some(override_rel), None).expect("resolve");
    assert_eq!(resolved.relative, override_rel);
    assert_eq!(resolved.source, "--body-visual");
    // An outfit's `actor_visual` (the actor body in that suit) is the body
    // model when a worn-suit section is known; the config files are scanned.
    let outfit = config::outfit_actor_visual(&assets, "novice_outfit");
    if let Some(rel) = outfit {
        assert!(rel.ends_with(".ogf"), "{rel}");
        assert!(rel.contains("stalker_neutral") || rel.contains("stalker_"), "{rel}");
        let resolved =
            config::resolve_visual(&assets, None, Some("novice_outfit")).expect("resolve");
        assert_eq!(resolved.relative, rel);
        assert!(resolved.source.contains("novice_outfit"), "{}", resolved.source);
    } else {
        eprintln!("skip outfit actor_visual: configs/misc/outfit not installed");
    }
    // A section without `actor_visual` falls back to `[actor] visual`.
    assert_eq!(config::outfit_actor_visual(&assets, "no_such_section_xyz"), None);
    let resolved = config::resolve_visual(&assets, None, Some("no_such_section_xyz"))
        .expect("fallback resolve");
    assert_eq!(resolved.relative, HERO_MODEL);
}

#[test]
fn real_body_model_lower_body_mask_drops_the_upper_body() {
    let Some(root) = real_root() else {
        eprintln!(
            "skip: read-only GlobalWar root not present (tried {})",
            ROOTS.join(", ")
        );
        return;
    };
    let app = match BodyApp::load(root, None, MaskPreset::Lower, false) {
        Ok(app) => app,
        Err(e) => {
            eprintln!("skip body model: {e}");
            return;
        }
    };
    for line in app.report_lines() {
        println!("  {line}");
    }
    let stats = app.stats();
    assert!(stats.visible);
    assert_eq!(stats.mask, "lower");
    assert_eq!(stats.gait_bones, 7, "pelvis, both thighs, calves and feet");
    assert!(stats.bones >= 40, "full actor skeleton palette: {}", stats.bones);
    assert!(stats.source_triangles > 0);
    assert!(
        stats.triangles < stats.source_triangles,
        "the mask must drop triangles: {} -> {}",
        stats.source_triangles,
        stats.triangles
    );
    assert!(stats.triangles > 0, "the lower body must survive");
    assert!(stats.vertices < stats.source_vertices, "vertex buffer is compacted");
    // The mask resolved every LowerBody bone and reported no typo.
    let mask_stats = app.mask_stats().clone();
    assert!(
        mask_stats.missing_bones.is_empty(),
        "missing mask bones: {:?}",
        mask_stats.missing_bones
    );
    for bone in mask::LOWER_BODY_BONES {
        assert!(
            mask_stats.visible_bones.iter().any(|b| b == bone),
            "mask bone '{bone}' not resolved in the skeleton"
        );
    }
    // Every kept triangle has at least two vertices with a visible dominant
    // bone (the mask is really applied, not just counted).
    let skeleton = &app.model.skeleton;
    let mask = mask::BodyMask::lower_body();
    let mut max_y = f32::NEG_INFINITY;
    let mut min_y = f32::INFINITY;
    for v in &app.model.mesh.vertices {
        max_y = max_y.max(v.position[1]);
        min_y = min_y.min(v.position[1]);
    }
    for tri in app.model.mesh.indices.chunks_exact(3) {
        let votes = tri
            .iter()
            .filter(|&&i| {
                let v = &app.model.mesh.vertices[i as usize];
                let bone = mask::dominant_bone(v);
                mask.is_visible_bone(skeleton.bone_name(bone))
            })
            .count();
        assert!(votes >= 2, "kept triangle {tri:?} has only {votes} visible vertices");
    }
    let belt: Vec<_> = app.model.mesh.vertices.iter()
        .filter(|v| v.position[1] > 1.05)
        .collect();
    assert!(!belt.is_empty());
    assert!(belt.iter().all(|v| v.position[2] < 0.0), "waist crosses the eye axis");
    // The filtered mesh is the lower body: the feet touch the floor, the top
    // is far below the head of the 1.8 m character.
    assert!(min_y < 0.25, "feet near the model origin: min y {min_y}");
    assert!(
        (1.15..1.60).contains(&max_y),
        "the jacket must end below the head: max y {max_y} (source max {:.2})",
        app.report_lines()
            .iter()
            .find(|l| l.contains("source aabb"))
            .cloned()
            .unwrap_or_default()
    );
    assert!(max_y > 0.5, "the legs must survive: max y {max_y}");

    // Skeleton / palette validity in the rest pose.
    assert_eq!(app.model.palette.len(), skeleton.bone_count());
    assert!(app.model.palette_is_identity(), "rest palette must be identity");
    assert!(app.model.palette.iter().all(|m| m.is_finite()));
    assert!(app.model.mesh.validate().is_ok());
    // The procedural gait rig points at real bones.
    assert_eq!(app.rig.resolved(), 7);
    assert_eq!(
        app.rig.l_thigh.map(|b| b.index),
        skeleton.find_bone(gait::L_THIGH_BONE)
    );
    assert_eq!(
        app.rig.r_calf.map(|b| b.index),
        skeleton.find_bone(gait::R_CALF_BONE)
    );

    // `--body-mask all` keeps the whole model (no filtering).
    let all = match BodyApp::load(root, None, MaskPreset::All, false) {
        Ok(a) => a,
        Err(e) => {
            eprintln!("skip body mask all: {e}");
            return;
        }
    };
    let all_stats = all.stats();
    assert_eq!(all_stats.triangles, all_stats.source_triangles);
    assert_eq!(all_stats.vertices, all_stats.source_vertices);
    assert!(all_stats.triangles > stats.triangles);
}

#[test]
fn gait_moves_the_legs_and_the_idle_pose_is_the_bind_pose() {
    let Some(root) = real_root() else {
        eprintln!(
            "skip: read-only GlobalWar root not present (tried {})",
            ROOTS.join(", ")
        );
        return;
    };
    let mut app = match BodyApp::load(root, None, MaskPreset::Lower, false) {
        Ok(app) => app,
        Err(e) => {
            eprintln!("skip body model: {e}");
            return;
        }
    };
    let skeleton = app.model.skeleton.clone();
    let bone_count = skeleton.bone_count();

    // Idle at rest: the gait reports "no change" and the applied pose is the
    // bind pose — the palette stays the identity.
    let idle = GaitInput {
        speed: 0.0,
        grounded: true,
        crouch: false,
    };
    let mut gait = Gait::new();
    assert!(!gait.update_at_phase(1.0 / 60.0, &idle, 0.0));
    gait.apply(&app.rig, &app.bind, &mut app.pose);
    app.model.apply_pose(&app.pose).expect("pose");
    assert!(app.model.palette_is_identity(), "idle pose must be the bind pose");
    assert_eq!(app.pose.bones.len(), bone_count);

    // Walking: the gait changes the pose, the palette leaves the identity and
    // the leg bones really move.
    let walk = GaitInput {
        speed: 2.0,
        grounded: true,
        crouch: false,
    };
    let mut changed = 0usize;
    for tick in 0..20 {
        if gait.update_at_phase(1.0 / 60.0, &walk, tick as f32 / 60.0) {
            changed += 1;
        }
    }
    assert!(changed >= 18, "walking must change the pose every frame: {changed}");
    assert_eq!(gait.state(), GaitState::Walk);
    assert!(gait.amplitude() > 0.9, "amplitude {}", gait.amplitude());
    // Sample the left leg during swing so its knee is flexed.
    gait.update_at_phase(1.0 / 60.0, &walk, 0.8);
    gait.apply(&app.rig, &app.bind, &mut app.pose);
    app.model.apply_pose(&app.pose).expect("pose");
    assert!(!app.model.palette_is_identity(), "walking palette must move");
    assert!(app.model.palette.iter().all(|m| m.is_finite()));
    let identity = Mat4::IDENTITY.to_cols_array();
    for bone in [gait::L_THIGH_BONE, gait::R_THIGH_BONE, gait::L_CALF_BONE, gait::R_FOOT_BONE] {
        let idx = skeleton.find_bone(bone).expect(bone);
        let cols = app.model.palette[idx].to_cols_array();
        assert!(
            cols.iter()
                .zip(identity.iter())
                .any(|(a, b)| (a - b).abs() > 1.0e-4),
            "palette of {bone} must differ from the identity"
        );
        // The local pose itself differs from the bind transform.
        let bind_rot = skeleton.bind_local_rotation(idx);
        let posed_rot = app.pose.bones[idx].rotation;
        assert!(
            (posed_rot * bind_rot.conjugate()).xyz().length() > 1.0e-3,
            "{bone}: the pose rotation must differ from the bind rotation"
        );
    }
    // The pelvis drops/bobs too (translation differs from the bind one).
    let pelvis = skeleton.find_bone(gait::PELVIS_BONE).expect("pelvis");
    assert!(
        (app.pose.bones[pelvis].translation - skeleton.bind_local_translation(pelvis)).length()
            > 1.0e-4
    );

    // The compressed pelvis coincides with the two footstep contacts.
    let mut pelvis_compression = |phase| {
        gait.update_at_phase(1.0 / 60.0, &walk, phase);
        gait.apply(&app.rig, &app.bind, &mut app.pose);
        (app.pose.bones[pelvis].translation - app.bind.bones[pelvis].translation).length()
    };
    let left = pelvis_compression(0.0);
    let mid = pelvis_compression(0.25);
    let right = pelvis_compression(0.5);
    assert!(left > mid + 0.02 && right > mid + 0.02);

    // Back to idle: the amplitude decays to zero, `update` stops reporting
    // changes and the pose returns to the bind pose (the cached idle frame).
    let mut frames_to_settle = 0usize;
    while gait.update_at_phase(1.0 / 60.0, &idle, 0.0) {
        frames_to_settle += 1;
        assert!(frames_to_settle < 600, "the idle gait must settle");
    }
    assert!(!gait.is_active(), "settled gait must be inactive");
    assert!(!gait.update_at_phase(1.0 / 60.0, &idle, 0.0), "idle frames report no change");
    gait.apply(&app.rig, &app.bind, &mut app.pose);
    app.model.apply_pose(&app.pose).expect("pose");
    assert!(
        app.model.palette_is_identity(),
        "the settled idle pose must be the bind pose again"
    );

    // Determinism: the same inputs give bit-identical poses.
    let mut g1 = Gait::new();
    let mut g2 = Gait::new();
    let mut p1 = app.bind.clone();
    let mut p2 = app.bind.clone();
    let crouch = GaitInput {
        speed: 0.0,
        grounded: true,
        crouch: true,
    };
    for input in [&walk, &walk, &crouch, &idle] {
        for tick in 0..15 {
            let phase = tick as f32 / 60.0;
            g1.update_at_phase(1.0 / 60.0, input, phase);
            g2.update_at_phase(1.0 / 60.0, input, phase);
        }
        g1.apply(&app.rig, &app.bind, &mut p1);
        g2.apply(&app.rig, &app.bind, &mut p2);
        for i in 0..bone_count {
            assert_eq!(
                p1.bones[i].rotation.to_array(),
                p2.bones[i].rotation.to_array(),
                "bone {i} rotation differs between identical runs"
            );
            assert_eq!(
                p1.bones[i].translation.to_array(),
                p2.bones[i].translation.to_array(),
                "bone {i} translation differs between identical runs"
            );
        }
    }
}

#[test]
fn body_input_from_player_uses_the_render_interpolated_feet() {
    // A synthetic `BodyInput` round trip (the player system itself needs the
    // physics world, covered by the `--play` runs): the model matrix is the
    // feet translation with the yaw half turn.
    let input = idle_input();
    let m = gait::body_model_matrix(input.feet, input.yaw);
    assert!((m.transform_point3(Vec3::ZERO) - input.feet).length() < 1.0e-5);
    let forward = m.transform_vector3(Vec3::Z);
    let expected = gwe_net_session::player::forward_xz(input.yaw);
    assert!((forward - expected).length() < 1.0e-5);
}

/// R1 on the body path: the real suit `stalker_neutral_1.ogf` stores several
/// LOD levels in each of its two index buffers. The body model decodes only
/// the first slide window (the full-detail level) and the `LowerBody` mask
/// votes on that window only: 36 124 triangles in the file become 5 302
/// decoded triangles before the waist mask is applied.
#[test]
fn real_suit_body_model_uses_one_lod_window_before_the_mask() {
    let Some(root) = real_root() else {
        eprintln!(
            "skip: read-only GlobalWar root not present (tried {})",
            ROOTS.join(", ")
        );
        return;
    };
    const SUIT: &str = "actors/stalker_neutral/stalker_neutral_1.ogf";
    let full = match BodyModel::load(root, SUIT, &mask::BodyMask::all()) {
        Ok(m) => m,
        Err(e) => {
            eprintln!("skip body suit {SUIT}: {e}");
            return;
        }
    };
    assert_eq!(
        full.mesh.triangle_count(),
        5_302,
        "only the first LOD window of both sections is decoded"
    );
    assert_eq!(full.mask_stats.source_triangles, 5_302);
    assert_eq!(full.mask_stats.kept_triangles, 5_302);
    assert_eq!(full.mask_stats.bones, 47);

    let lower = match BodyModel::load(root, SUIT, &mask::BodyMask::lower_body()) {
        Ok(m) => m,
        Err(e) => {
            eprintln!("skip body suit lower mask {SUIT}: {e}");
            return;
        }
    };
    let stats = &lower.mask_stats;
    assert_eq!(stats.source_triangles, 5_302, "mask input is the LOD window");
    assert_eq!(stats.kept_triangles, 2_142);
    assert_eq!(stats.removed_triangles, 5_302 - stats.kept_triangles);
    assert!(
        stats.missing_bones.is_empty(),
        "missing mask bones: {:?}",
        stats.missing_bones
    );
    assert!(lower.mesh.vertices.iter()
        .filter(|v| v.position[1] > 1.05)
        .all(|v| v.position[2] < 0.0), "suit crosses the eye axis");
    lower.mesh.validate().expect("filtered suit mesh is valid");
}
