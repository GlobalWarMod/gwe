//! Real-asset test: OGF weapon/scope models from the read-only GlobalWar
//! `gamedata/meshes/dynamics/weapons/**` tree.
//!
//! The OGF files are parsed with `gwe-assets-xray`, the rest-pose skeleton is
//! built with `gwe-anim` (`Skeleton::from_ogf` + `LocalPose::bind` +
//! `compute_global_matrices`), and the resulting bone matrices feed the solver.
//! If the read-only asset root is not present on this machine the tests print a
//! `skip:` notice and pass (they must never fail on a machine without assets).
//!
//! Measured numbers are printed with `--nocapture` and recorded in
//! `docs/viewmodel.md`.

use glam::{Mat4, Quat, Vec3};
use gwe_anim::{compute_global_matrices, LocalPose, Skeleton};
use gwe_assets_xray::ogf::OgfFile;
use gwe_viewmodel::{
    aim_offset_to_center, applied_item_root, project_after_offset, AimOffset, AimParams, AimSlot,
    AimStatus, BoneTable, BoneTransforms, EmptyBones, HudCamera, ScopeMount, ViewModelRig,
};

/// Read-only GlobalWar asset roots to try, in order.
const WEAPON_ROOTS: &[&str] = &[
    r"C:\Games\stalker\GW\GlobalWar\gamedata\meshes\dynamics\weapons",
    r"C:\Games\stalker\GW\GlobalWar\meshes\dynamics\weapons",
    r"D:\Games\GlobalWarRust\gamedata\meshes\dynamics\weapons",
];

const NDC_EPS: f32 = 1e-4;

fn weapon_root() -> Option<&'static str> {
    WEAPON_ROOTS
        .iter()
        .copied()
        .find(|root| std::path::Path::new(root).is_dir())
}

/// Load an OGF, build its rest-pose skeleton and return the bone table.
fn load_bones(path: &std::path::Path) -> Option<(BoneTable, Skeleton)> {
    let bytes = std::fs::read(path).ok()?;
    let ogf = OgfFile::parse(&bytes).ok()?;
    let skeleton = Skeleton::from_ogf(&ogf).ok()?;
    let pose = LocalPose::bind(&skeleton);
    let mut globals = vec![Mat4::IDENTITY; skeleton.bone_count()];
    compute_global_matrices(&skeleton, &pose, &mut globals);
    let mut table = BoneTable::new();
    for (i, bone) in skeleton.bones().iter().enumerate() {
        table.push(bone.name.clone(), globals[i]);
    }
    Some((table, skeleton))
}

fn camera() -> HudCamera {
    HudCamera::identity(60.0_f32.to_radians(), 16.0 / 9.0)
}

/// Rig placed in HUD (camera) space: slightly right/below the eye, tilted.
fn hud_rig() -> ViewModelRig {
    ViewModelRig::new(Mat4::from_rotation_translation(
        Quat::from_euler(glam::EulerRot::YXZ, -0.06, 0.04, 0.03),
        Vec3::new(0.12, -0.10, -0.32),
    ))
}

#[allow(clippy::too_many_arguments)]
fn assert_centered(
    label: &str,
    cam: &HudCamera,
    rig: &ViewModelRig,
    mount: &ScopeMount,
    weapon: &dyn BoneTransforms,
    addon: &dyn BoneTransforms,
    params: &AimParams,
) -> AimOffset {
    let aim = aim_offset_to_center(cam, rig, mount, weapon, addon, params);
    assert_eq!(aim.status, AimStatus::Solved, "{label}: {:?}", aim.status);
    assert!(
        aim.applied_ndc.length() <= NDC_EPS,
        "{label}: applied_ndc = {:?}",
        aim.applied_ndc
    );
    // Independent re-evaluation of the chain with the offset applied.
    let projected = project_after_offset(
        cam,
        rig,
        mount,
        weapon,
        addon,
        params.rotation_mode,
        params.slot,
        aim.offset,
    )
    .expect("chain with offset");
    assert!(projected.length() <= NDC_EPS, "{label}: project_after_offset = {projected:?}");
    // Translate the rig root and re-project + re-solve: no drift.
    let root = applied_item_root(cam, rig, mount, params.rotation_mode, aim.offset);
    let rig2 = ViewModelRig {
        item_root: root,
        ..rig.clone()
    };
    let aim2 = aim_offset_to_center(cam, &rig2, mount, weapon, addon, params);
    assert_eq!(aim2.status, AimStatus::Solved, "{label}: re-solve");
    assert!(aim2.applied_ndc.length() <= NDC_EPS, "{label}: re-solve ndc {:?}", aim2.applied_ndc);
    assert!(
        aim2.offset.length() <= 2e-4,
        "{label}: re-solve residual offset {:?}",
        aim2.offset
    );
    println!(
        "[{label}] bone={} scope_world=({:.5},{:.5},{:.5}) ndc_before=({:+.5},{:+.5}) \
         offset=({:+.5},{:+.5},{:+.5}) rot=({:+.5},{:+.5},{:+.5}) \
         depth_after={:.5} ndc_after=({:+.2e},{:+.2e}) residual={:.2e}",
        mount.bone_name(params.slot).unwrap_or("?"),
        aim.scope_world.x,
        aim.scope_world.y,
        aim.scope_world.z,
        aim.ndc.x,
        aim.ndc.y,
        aim.offset.x,
        aim.offset.y,
        aim.offset.z,
        aim.rot.x,
        aim.rot.y,
        aim.rot.z,
        aim.target_depth,
        aim.applied_ndc.x,
        aim.applied_ndc.y,
        aim2.offset.length(),
    );
    aim
}

/// HUD weapon models that carry an integrated scope: the aim bone `wpn_scope`
/// lives on the weapon model itself (monolithic HUD, no separate addon model).
const WEAPON_HUD_WITH_SCOPE: &[&str] = &[
    r"wpn_bas\wpn_ak74u_isg\wpn_ak74u_isg_aimpoint_hud.ogf",
    r"wpn_bas\wpn_ak74_isg\wpn_ak74_isg_hud.ogf",
    r"wpn_9a91\wpn_9a91.ogf",
];

#[test]
fn real_hud_weapon_scope_bone_is_centred() {
    let Some(root) = weapon_root() else {
        eprintln!(
            "skip: read-only weapons asset root not present (tried {})",
            WEAPON_ROOTS.join(", ")
        );
        return;
    };
    let cam = camera();
    let rig = hud_rig();
    let mount = ScopeMount::new();
    let params = AimParams::default();
    let mut tested = 0usize;
    for rel in WEAPON_HUD_WITH_SCOPE {
        let path = std::path::Path::new(root).join(rel);
        if !path.is_file() {
            eprintln!("skip {rel}: file not present");
            continue;
        }
        let Some((bones, skeleton)) = load_bones(&path) else {
            eprintln!("skip {rel}: OGF/skeleton parse failed");
            continue;
        };
        let Some(scope_id) = skeleton.find_bone("wpn_scope") else {
            eprintln!("skip {rel}: no `wpn_scope` bone");
            continue;
        };
        let bind = skeleton.bind_global(scope_id).transform_point3(Vec3::ZERO);
        println!(
            "[{rel}] bones={} bind_source={:?} wpn_scope bind_global=({:.5},{:.5},{:.5})",
            skeleton.bone_count(),
            skeleton.bind_source(),
            bind.x,
            bind.y,
            bind.z
        );
        // Monolithic HUD: the addon table is the weapon model itself, no parent bone.
        let aim = assert_centered(
            rel,
            &cam,
            &rig,
            &mount,
            &EmptyBones,
            &bones,
            &params,
        );
        assert!(aim.offset.length() > 1e-4, "{rel}: expected a non-trivial offset");
        tested += 1;
    }
    if tested == 0 {
        eprintln!("skip: none of the weapon HUD models with `wpn_scope` was usable");
    } else {
        println!("real weapon HUD models tested: {tested}");
    }
}

/// Real addon models with `wpn_scope_2` (second zoom) and `dot` (laser), mounted
/// through a real weapon bone (`slot` bone of a weapon skeleton) plus a
/// synthesised `addon_item_pos`.
const ADDON_MODELS: &[(&str, &str)] = &[
    (r"wpn_addon_world_models\wpn_scope_bossxe_world.ogf", "wpn_scope_2+dot"),
    (r"wpn_addon_world_models\wpn_scope_aimpoint_world.ogf", "wpn_scope_2"),
];
const WEAPON_FOR_PARENT: &str = r"wpn_9a91\wpn_9a91.ogf";

#[test]
fn real_scope_addon_secondary_and_laser_bones_are_centred() {
    let Some(root) = weapon_root() else {
        eprintln!(
            "skip: read-only weapons asset root not present (tried {})",
            WEAPON_ROOTS.join(", ")
        );
        return;
    };
    let cam = camera();
    // Synthesised slot/additional transform of the addon in the parent bone space.
    let addon_item_pos = Mat4::from_rotation_translation(
        Quat::from_euler(glam::EulerRot::YXZ, 0.03, -0.02, 0.05),
        Vec3::new(0.0, 0.018, -0.045),
    );
    let mount = ScopeMount::new().with_addon_pos(addon_item_pos).with_aim_z_rot(0.12);

    let weapon_path = std::path::Path::new(root).join(WEAPON_FOR_PARENT);
    if !weapon_path.is_file() {
        eprintln!("skip: weapon model {WEAPON_FOR_PARENT} not present");
        return;
    }
    let Some((weapon_bones, weapon_skeleton)) = load_bones(&weapon_path) else {
        eprintln!("skip: weapon model {WEAPON_FOR_PARENT} failed to parse");
        return;
    };
    // Real parent bone of the weapon model: the root bone of the skeleton.
    let root_bone = weapon_skeleton
        .root()
        .map(|i| weapon_skeleton.bone_name(i).to_owned())
        .unwrap_or_default();
    println!(
        "[{WEAPON_FOR_PARENT}] bones={} parent_bone={root_bone:?}",
        weapon_skeleton.bone_count()
    );
    let rig = hud_rig().with_parent_bone(root_bone);
    let mut tested = 0usize;

    for (rel, what) in ADDON_MODELS {
        let path = std::path::Path::new(root).join(rel);
        if !path.is_file() {
            eprintln!("skip {rel}: file not present");
            continue;
        }
        let Some((addon_bones, addon_skeleton)) = load_bones(&path) else {
            eprintln!("skip {rel}: OGF/skeleton parse failed");
            continue;
        };
        println!("[{rel}] bones={} aim bones={what}", addon_skeleton.bone_count());
        for slot in [AimSlot::Secondary, AimSlot::Laser] {
            let bone = match slot {
                AimSlot::Secondary => "wpn_scope_2",
                AimSlot::Laser => "dot",
                AimSlot::Primary => "wpn_scope",
            };
            if addon_skeleton.find_bone(bone).is_none() {
                eprintln!("skip {rel} slot {slot:?}: no `{bone}` bone");
                continue;
            }
            let params = AimParams::default().with_slot(slot);
            let label = format!("{rel} [{slot:?}]");
            let aim = assert_centered(
                &label,
                &cam,
                &rig,
                &mount,
                &weapon_bones,
                &addon_bones,
                &params,
            );
            assert!(aim.parent_bone_found, "{label}: parent bone was not resolved");
            tested += 1;
        }
    }
    if tested == 0 {
        eprintln!("skip: no real addon model with a second/laser aim bone was usable");
    } else {
        println!("real addon aim bones tested: {tested}");
    }
}

#[test]
fn real_asset_with_rotated_hud_camera() {
    let Some(root) = weapon_root() else {
        eprintln!(
            "skip: read-only weapons asset root not present (tried {})",
            WEAPON_ROOTS.join(", ")
        );
        return;
    };
    let rel = r"wpn_bas\wpn_ak74u_isg\wpn_ak74u_isg_aimpoint_hud.ogf";
    let path = std::path::Path::new(root).join(rel);
    if !path.is_file() {
        eprintln!("skip: {rel} not present");
        return;
    }
    let Some((bones, skeleton)) = load_bones(&path) else {
        eprintln!("skip: {rel} failed to parse");
        return;
    };
    if skeleton.find_bone("wpn_scope").is_none() {
        eprintln!("skip: {rel} has no `wpn_scope` bone");
        return;
    }
    // Arbitrary HUD camera pose (yaw/pitch/roll + offset) with the rig placed in
    // camera space, like the real HUD pass.
    let cam = HudCamera::from_pose(
        Vec3::new(1.5, -0.7, 2.25),
        Quat::from_euler(glam::EulerRot::YXZ, 1.1, -0.35, 0.22),
        75.0_f32.to_radians(),
        21.0 / 9.0,
    );
    let local_root = Mat4::from_rotation_translation(
        Quat::from_euler(glam::EulerRot::YXZ, -0.08, 0.05, -0.04),
        Vec3::new(0.13, -0.11, -0.34),
    );
    let rig = ViewModelRig::new(cam.world * local_root)
        .with_correction(Vec3::new(0.004, -0.003, 0.002), Vec3::new(0.01, -0.015, 0.02));
    let mount = ScopeMount::new().with_aim_z_rot(-0.18);
    let params = AimParams::default();
    let aim = assert_centered(
        &format!("{rel} rotated camera"),
        &cam,
        &rig,
        &mount,
        &EmptyBones,
        &bones,
        &params,
    );
    assert!(aim.rotation_shift.length() > 1e-4);
    // Same rig with RotationMode::Off (no aim rotation in the chain).
    let off_params = params.with_rotation_mode(gwe_viewmodel::RotationMode::Off);
    let aim_off = assert_centered(
        &format!("{rel} rotated camera, rotation off"),
        &cam,
        &rig,
        &mount,
        &EmptyBones,
        &bones,
        &off_params,
    );
    assert_eq!(aim_off.rotation_shift, Vec3::ZERO);
}
