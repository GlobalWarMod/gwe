//! Synthetic chain tests for the `aim_offset_to_center` solver.
//!
//! Every solved case is verified three ways: the `applied_ndc` reported by the
//! solver, an independent re-evaluation of the chain with the offset applied
//! (`project_after_offset`), and a re-solve on the translated rig (the offset must
//! collapse to ~0 — no drift). The centre tolerance is `1e-4` NDC as required by
//! plan 47.

use glam::{Mat4, Quat, Vec2, Vec3};
use gwe_viewmodel::{
    aim_offset_to_center, aim_bone_world, applied_item_root, project_after_offset, AimOffset,
    AimParams, AimSlot, AimStatus, BoneTable, BoneTransforms, EmptyBones, HudCamera, LaserTrim,
    RotationMode, ScopeMount, ViewModelRig, MIN_DEPTH,
};

const NDC_EPS: f32 = 1e-4;
const FOV_Y: f32 = 60.0_f32.to_radians();
const ASPECT: f32 = 16.0 / 9.0;

/// Tiny deterministic PRNG (xorshift64*) so the tests need no extra crates.
struct Rng(u64);

impl Rng {
    fn new(seed: u64) -> Self {
        Self(seed | 1)
    }

    fn next_u64(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x >> 12;
        x ^= x << 25;
        x ^= x >> 27;
        self.0 = x;
        x.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }

    /// Uniform in `[-1, 1)`.
    fn signed(&mut self) -> f32 {
        let bits = (self.next_u64() >> 40) as u32; // 24 bits
        (bits as f32 / (1u32 << 23) as f32) - 1.0
    }

    /// Uniform in `[0, 1)`.
    fn unit(&mut self) -> f32 {
        0.5 * (self.signed() + 1.0)
    }

    fn range(&mut self, lo: f32, hi: f32) -> f32 {
        lo + (hi - lo) * self.unit()
    }

    fn vec3(&mut self, scale: f32) -> Vec3 {
        Vec3::new(self.signed(), self.signed(), self.signed()) * scale
    }

    /// Random rotation from a random axis and angle.
    fn quat(&mut self) -> Quat {
        let axis = Vec3::new(self.signed(), self.signed(), self.signed());
        let axis = if axis.length_squared() < 1e-4 {
            Vec3::Y
        } else {
            axis.normalize()
        };
        Quat::from_axis_angle(axis, self.range(-std::f32::consts::PI, std::f32::consts::PI))
    }

    fn hpb(&mut self) -> Vec3 {
        Vec3::new(self.signed(), self.signed(), self.signed()) * 0.5
    }
}

fn camera() -> HudCamera {
    HudCamera::identity(FOV_Y, ASPECT)
}

fn rig_at(pos: Vec3, rot: Quat) -> ViewModelRig {
    ViewModelRig::new(Mat4::from_rotation_translation(rot, pos))
}

/// `Mat4` from a random translation + rotation.
fn rand_mat(rng: &mut Rng, scale: f32) -> Mat4 {
    Mat4::from_rotation_translation(rng.quat(), rng.vec3(scale))
}

fn addon_scope(pos: Vec3, rot: Quat) -> BoneTable {
    BoneTable::from_pairs([("wpn_scope", Mat4::from_rotation_translation(rot, pos))])
}

/// Verify the solver output three ways.
fn assert_centered(
    label: &str,
    cam: &HudCamera,
    rig: &ViewModelRig,
    mount: &ScopeMount,
    weapon: &dyn BoneTransforms,
    addon: &dyn BoneTransforms,
    params: &AimParams,
    aim: &AimOffset,
) {
    assert_eq!(aim.status, AimStatus::Solved, "{label}: {:?}", aim.status);
    assert!(
        aim.applied_ndc.length() <= NDC_EPS,
        "{label}: applied_ndc = {:?}",
        aim.applied_ndc
    );
    assert!(aim.applied_ndc.is_finite() && aim.offset.is_finite() && aim.rot.is_finite());

    // Independent check: re-evaluate the chain with the offset applied.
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
    assert!(
        projected.length() <= NDC_EPS,
        "{label}: project_after_offset = {projected:?}"
    );

    // Independent check: translate the rig root and project the bone again.
    let root = applied_item_root(cam, rig, mount, params.rotation_mode, aim.offset);
    let rig2 = ViewModelRig {
        item_root: root,
        ..rig.clone()
    };
    let bone = mount.bone_name(params.slot).unwrap();
    let chain =
        aim_bone_world(&rig2, mount, weapon, addon, bone, params.rotation_mode.in_chain()).unwrap();
    let p2 = chain.world.transform_point3(Vec3::ZERO);
    let ndc2 = cam.project(p2).expect("in front after offset");
    assert!(ndc2.length() <= NDC_EPS, "{label}: re-projected {ndc2:?}");

    // No drift: re-solving on the translated rig has nothing left to move in x/y;
    // the depth residual is zero only for `depth_scale == 1` (a partial depth step
    // keeps converging towards `target_depth` by design).
    let aim2 = aim_offset_to_center(cam, &rig2, mount, weapon, addon, params);
    assert_eq!(aim2.status, AimStatus::Solved, "{label}: re-solve");
    assert!(
        aim2.offset.x.abs() <= 2e-4 && aim2.offset.y.abs() <= 2e-4,
        "{label}: re-solve x/y drift {:?}",
        aim2.offset
    );
    let depth_residual = aim2.offset.z.abs();
    let expected_residual = (params.depth_scale * (params.target_depth - aim.target_depth)).abs();
    assert!(
        (depth_residual - expected_residual) <= 2e-4 * (1.0 + expected_residual),
        "{label}: depth residual {depth_residual} vs expected {expected_residual}"
    );
    if (params.depth_scale - 1.0).abs() < 1e-6 && params.target_depth.is_finite() {
        assert!(
            aim2.offset.length() <= 2e-4,
            "{label}: re-solve offset drift {:?}",
            aim2.offset
        );
        assert!(
            (aim2.target_depth - aim.target_depth).abs() <= 1e-4,
            "{label}: depth drift {} vs {}",
            aim2.target_depth,
            aim.target_depth
        );
    }
}

#[test]
fn simple_identity_camera() {
    let cam = camera();
    let rig = rig_at(Vec3::new(0.12, -0.09, -0.35), Quat::IDENTITY);
    let mount = ScopeMount::new();
    let addon = addon_scope(Vec3::new(0.03, 0.02, -0.05), Quat::IDENTITY);
    let params = AimParams::default();
    let aim = aim_offset_to_center(&cam, &rig, &mount, &EmptyBones, &addon, &params);
    assert_centered("simple", &cam, &rig, &mount, &EmptyBones, &addon, &params, &aim);
    // The scope was up-right of the centre before the offset.
    assert!(aim.ndc.x > 0.0 && aim.ndc.y < 0.0, "{:?}", aim.ndc);
    // depth_scale = 1 puts the scope exactly at target_depth.
    assert!((aim.target_depth - 0.5).abs() < 1e-6);
    // The offset moves the rig by the negated scope view position (x/y) and by
    // the depth difference along Z (identity camera, no aim rotation).
    assert!((aim.offset.x + aim.scope_view.x).abs() < 1e-6);
    assert!((aim.offset.y + aim.scope_view.y).abs() < 1e-6);
    assert!((aim.offset.z - (-0.5 - aim.scope_view.z)).abs() < 1e-6);
    // The rotation output is the rig aim pose (zero here).
    assert_eq!(aim.rot, Vec3::ZERO);
    assert!(aim.rotation_shift == Vec3::ZERO);
    assert!(aim.parent_bone_found);
}

#[test]
fn arbitrary_chain_with_random_camera_and_rig() {
    let mut rng = Rng::new(0x5EED_1234);
    for case in 0..500 {
        let cam = HudCamera::from_pose(rng.vec3(3.0), rng.quat(), FOV_Y, ASPECT);
        // Keep the rig in front of the camera: place it in camera space, then map to world.
        let local_root = Mat4::from_rotation_translation(
            rng.quat(),
            Vec3::new(rng.range(-0.3, 0.3), rng.range(-0.3, 0.3), rng.range(-0.9, -0.25)),
        );
        let item_root = cam.world * local_root;
        let rig = ViewModelRig::new(item_root)
            .with_correction(rng.vec3(0.03), rng.hpb())
            .with_base_rot(rng.hpb())
            .with_parent_bone("slot_1");
        let weapon = BoneTable::from_pairs([("slot_1", rand_mat(&mut rng, 0.08))]);
        let mount = ScopeMount::new()
            .with_addon_pos(rand_mat(&mut rng, 0.06))
            .with_aim_z_rot(rng.range(-0.6, 0.6))
            .with_roll(rng.range(-0.2, 0.2));
        let addon = addon_scope(rng.vec3(0.05), rng.quat());
        let params = AimParams::default();
        let aim = aim_offset_to_center(&cam, &rig, &mount, &weapon, &addon, &params);
        let label = format!("case {case}");
        assert_centered(&label, &cam, &rig, &mount, &weapon, &addon, &params, &aim);
        // The output rotation includes base + correction + aim_z_rot + roll.
        let expected_rot = rig.base_rot + rig.correct_rot + Vec3::new(0.0, 0.0, mount.aim_z_rot + mount.roll);
        assert!((aim.rot - expected_rot).length() < 1e-5, "{label}");
    }
}

#[test]
fn parent_bone_present_and_absent() {
    let cam = camera();
    let addon = addon_scope(Vec3::new(0.02, 0.01, -0.02), Quat::from_rotation_x(0.4));
    let mount = ScopeMount::new().with_addon_pos(Mat4::from_rotation_translation(
        Quat::from_rotation_y(0.3),
        Vec3::new(0.0, 0.05, -0.03),
    ));
    let params = AimParams::default();

    // Present: the parent bone moves the addon.
    let rig = rig_at(Vec3::new(0.1, -0.08, -0.33), Quat::from_rotation_z(0.2)).with_parent_bone("slot_1");
    let weapon = BoneTable::from_pairs([(
        "slot_1",
        Mat4::from_rotation_translation(Quat::from_rotation_x(-0.5), Vec3::new(0.01, 0.02, -0.04)),
    )]);
    let aim = aim_offset_to_center(&cam, &rig, &mount, &weapon, &addon, &params);
    assert_centered("parent present", &cam, &rig, &mount, &weapon, &addon, &params, &aim);
    assert!(aim.parent_bone_found);

    // Absent: the addon hangs off the weapon root and the flag reports it.
    let aim_missing = aim_offset_to_center(&cam, &rig, &mount, &BoneTable::new(), &addon, &params);
    assert!(!aim_missing.parent_bone_found);
    assert_eq!(aim_missing.status, AimStatus::Solved);
    assert!(aim_missing.applied_ndc.length() <= NDC_EPS);
    // No parent bone requested: same as identity, flag stays true.
    let rig_none = ViewModelRig { parent_bone: None, ..rig.clone() };
    let aim_none = aim_offset_to_center(&cam, &rig_none, &mount, &weapon, &addon, &params);
    assert!(aim_none.parent_bone_found);
    assert!(aim_none.applied_ndc.length() <= NDC_EPS);
    assert!((aim_none.offset - aim_missing.offset).length() < 1e-6);
    // The parent bone really moved the scope: the offsets differ.
    assert!((aim.offset - aim_none.offset).length() > 1e-4);
}

#[test]
fn rotation_modes_and_without_rotation_difference() {
    let cam = camera();
    let rig = rig_at(Vec3::new(0.11, -0.07, -0.31), Quat::from_rotation_y(-0.25))
        .with_correction(Vec3::new(0.01, 0.0, -0.02), Vec3::new(0.05, -0.04, 0.02));
    let mount = ScopeMount::new()
        .with_addon_pos(Mat4::from_translation(Vec3::new(0.02, 0.04, -0.01)))
        .with_aim_z_rot(0.35);
    let addon = addon_scope(Vec3::new(0.03, 0.01, 0.0), Quat::IDENTITY);
    let weapon = EmptyBones;

    // Exact: the rotation is in the chain, the result is exact.
    let exact = aim_offset_to_center(
        &cam,
        &rig,
        &mount,
        &weapon,
        &addon,
        &AimParams::default().with_rotation_mode(RotationMode::Exact),
    );
    assert_centered(
        "exact",
        &cam,
        &rig,
        &mount,
        &weapon,
        &addon,
        &AimParams::default().with_rotation_mode(RotationMode::Exact),
        &exact,
    );
    // Off: unrotated chain, unrotated base frame.
    let off = aim_offset_to_center(
        &cam,
        &rig,
        &mount,
        &weapon,
        &addon,
        &AimParams::default().with_rotation_mode(RotationMode::Off),
    );
    assert_centered(
        "off",
        &cam,
        &rig,
        &mount,
        &weapon,
        &addon,
        &AimParams::default().with_rotation_mode(RotationMode::Off),
        &off,
    );
    // Compensated: unrotated chain in the rotated base frame.
    let comp = aim_offset_to_center(
        &cam,
        &rig,
        &mount,
        &weapon,
        &addon,
        &AimParams::default().with_rotation_mode(RotationMode::Compensated),
    );
    assert_centered(
        "compensated",
        &cam,
        &rig,
        &mount,
        &weapon,
        &addon,
        &AimParams::default().with_rotation_mode(RotationMode::Compensated),
        &comp,
    );

    // `rotation_shift` is p_with - p_no in cam_base space: zero for Off, the same
    // vector for Exact and Compensated (X-Ray's `world_correction`).
    assert_eq!(off.rotation_shift, Vec3::ZERO);
    assert!((exact.rotation_shift - comp.rotation_shift).length() < 1e-5);
    assert!(exact.rotation_shift.length() > 1e-4, "rotation had no effect");
    // Exact - Compensated == -(p_with - p_no): the with/without rotation difference
    // X-Ray subtracts in `need_calc_with_rot` (sign inverted because our
    // `rotation_shift` is p_with - p_no).
    assert!(
        ((exact.offset - comp.offset) + exact.rotation_shift).length() < 2e-5,
        "{:?} vs {:?}",
        exact.offset - comp.offset,
        exact.rotation_shift
    );
    // `rot` always carries the aim_z_rot in Z, `scope_world` differs between
    // the rotated and the unrotated chain.
    for aim in [&exact, &off, &comp] {
        assert!((aim.rot.z - (0.02 + 0.35)).abs() < 1e-6);
    }
    assert!((exact.scope_world - off.scope_world).length() > 1e-4);
    assert!((comp.scope_world - off.scope_world).length() < 1e-6);
    // The need_calc_with_rot data flag maps to the rotation mode.
    assert_eq!(mount.rotation_mode(), RotationMode::Exact);
    assert_eq!(
        mount.clone().with_need_calc_with_rot(false).rotation_mode(),
        RotationMode::Off
    );
    assert_eq!(
        AimParams::for_mount(&mount.clone().with_need_calc_with_rot(false)).rotation_mode,
        RotationMode::Off
    );
}

#[test]
fn inverted_attachment_and_roll() {
    let cam = camera();
    let rig = rig_at(Vec3::new(0.1, -0.06, -0.3), Quat::IDENTITY);
    let addon = addon_scope(Vec3::new(0.04, 0.03, 0.0), Quat::IDENTITY);
    let base = ScopeMount::new().with_aim_z_rot(0.2);
    let inverted = base.clone().with_inverted(true);
    let rolled = base.clone().with_roll(std::f32::consts::PI);
    let params = AimParams::default();

    let aim_base = aim_offset_to_center(&cam, &rig, &base, &EmptyBones, &addon, &params);
    let aim_inv = aim_offset_to_center(&cam, &rig, &inverted, &EmptyBones, &addon, &params);
    let aim_roll = aim_offset_to_center(&cam, &rig, &rolled, &EmptyBones, &addon, &params);
    assert_centered("base", &cam, &rig, &base, &EmptyBones, &addon, &params, &aim_base);
    assert_centered("inverted", &cam, &rig, &inverted, &EmptyBones, &addon, &params, &aim_inv);
    assert_centered("rolled", &cam, &rig, &rolled, &EmptyBones, &addon, &params, &aim_roll);
    // Half a turn of roll: `inverted` behaves like +π of roll.
    assert!((aim_inv.rot.z - (aim_base.rot.z + std::f32::consts::PI)).abs() < 1e-5);
    assert!((aim_inv.rot - aim_roll.rot).length() < 1e-5);
    assert!((aim_inv.offset - aim_roll.offset).length() < 1e-5);
    // The half turn moves the scope to the other side of the rig origin, so the
    // offset differs from the un-inverted one (it is not a plain negation).
    assert!((aim_inv.offset - aim_base.offset).length() > 1e-3);
    assert!((aim_inv.scope_world - aim_base.scope_world).length() > 1e-3);
    // A half turn keeps the depth component: the rotation is about the view axis.
    assert!((aim_inv.offset.z - aim_base.offset.z).abs() < 1e-5);
}

#[test]
fn secondary_zoom_bone_and_missing_slots() {
    let cam = camera();
    let rig = rig_at(Vec3::new(0.1, -0.08, -0.34), Quat::from_rotation_x(0.1));
    let mount = ScopeMount::new().with_addon_pos(Mat4::from_translation(Vec3::new(0.0, 0.03, 0.0)));
    let addon = BoneTable::from_pairs([
        ("wpn_scope", Mat4::from_translation(Vec3::new(0.03, 0.02, 0.0))),
        (
            "wpn_scope_2",
            Mat4::from_rotation_translation(Quat::from_rotation_z(0.3), Vec3::new(-0.02, 0.05, 0.01)),
        ),
    ]);
    let primary = AimParams::default();
    let secondary = AimParams::default().with_slot(AimSlot::Secondary);
    let aim1 = aim_offset_to_center(&cam, &rig, &mount, &EmptyBones, &addon, &primary);
    let aim2 = aim_offset_to_center(&cam, &rig, &mount, &EmptyBones, &addon, &secondary);
    assert_centered("primary", &cam, &rig, &mount, &EmptyBones, &addon, &primary, &aim1);
    assert_centered("secondary", &cam, &rig, &mount, &EmptyBones, &addon, &secondary, &aim2);
    assert!((aim1.offset - aim2.offset).length() > 1e-3, "second zoom bone was not used");

    // A mount without a second bone / laser bone falls back safely.
    let no_secondary = mount.clone().without_secondary_bone();
    let aim = aim_offset_to_center(&cam, &rig, &no_secondary, &EmptyBones, &addon, &secondary);
    assert_eq!(aim.status, AimStatus::MissingBone);
    assert_eq!(aim.offset, Vec3::ZERO);
    assert_eq!(aim.rot, Vec3::ZERO);
    let laser = AimParams::default().with_slot(AimSlot::Laser);
    let aim = aim_offset_to_center(&cam, &rig, &mount, &EmptyBones, &addon, &laser);
    assert_eq!(aim.status, AimStatus::MissingBone, "no `dot` bone in the addon");
    assert_eq!(aim.offset, Vec3::ZERO);
    // A missing primary bone is also a safe fallback.
    let no_scope = BoneTable::from_pairs([("wpn_scope_2", Mat4::IDENTITY)]);
    let aim = aim_offset_to_center(&cam, &rig, &mount, &EmptyBones, &no_scope, &primary);
    assert_eq!(aim.status, AimStatus::MissingBone);
    assert!(aim.offset.is_finite() && aim.applied_ndc.is_finite() && aim.ndc.is_finite());
}

#[test]
fn laser_dot_bone_and_manual_trim() {
    let cam = camera();
    let rig = rig_at(Vec3::new(0.09, -0.05, -0.3), Quat::IDENTITY);
    let mount = ScopeMount::new();
    let addon = BoneTable::from_pairs([
        ("wpn_scope", Mat4::from_translation(Vec3::new(0.02, 0.01, 0.0))),
        ("dot", Mat4::from_translation(Vec3::new(0.05, -0.04, -0.02))),
    ]);
    // Exact solve against the `dot` bone.
    let params = AimParams::default().with_slot(AimSlot::Laser);
    let aim = aim_offset_to_center(&cam, &rig, &mount, &EmptyBones, &addon, &params);
    assert_centered("laser exact", &cam, &rig, &mount, &EmptyBones, &addon, &params, &aim);

    // X-Ray parity: manual trim values are used as-is, status is Manual.
    let trim = AimParams::default()
        .with_slot(AimSlot::Laser)
        .with_laser_trim(LaserTrim::XRAY_DOT);
    let manual = aim_offset_to_center(&cam, &rig, &mount, &EmptyBones, &addon, &trim);
    assert_eq!(manual.status, AimStatus::Manual);
    assert!(manual.is_solved());
    assert_eq!(manual.offset, LaserTrim::XRAY_DOT.offset);
    assert_eq!(manual.rot, LaserTrim::XRAY_DOT.rot);
    assert!(manual.scope_world.is_finite() && manual.ndc.is_finite());
    assert!(manual.applied_ndc.is_finite());
    // Manual trim also works when the bone is absent (X-Ray does not need the bone
    // to write the manual values).
    let manual_missing = aim_offset_to_center(&cam, &rig, &mount, &EmptyBones, &BoneTable::new(), &trim);
    assert_eq!(manual_missing.status, AimStatus::Manual);
    assert_eq!(manual_missing.offset, LaserTrim::XRAY_DOT.offset);
    assert_eq!(manual_missing.scope_world, Vec3::ZERO);
    // The trim is only for the Laser slot: the primary slot ignores it.
    let primary = aim_offset_to_center(&cam, &rig, &mount, &EmptyBones, &addon, &AimParams {
        slot: AimSlot::Primary,
        ..trim
    });
    assert_eq!(primary.status, AimStatus::Solved);
    assert!(primary.offset != LaserTrim::XRAY_DOT.offset);
}

#[test]
fn depth_scale_and_target_depth() {
    let cam = camera();
    let rig = rig_at(Vec3::new(0.1, 0.06, -0.32), Quat::from_rotation_y(0.2));
    let mount = ScopeMount::new();
    let addon = addon_scope(Vec3::new(0.01, -0.02, 0.0), Quat::IDENTITY);
    let depth0 = -cam.to_view(rig.item_root.transform_point3(Vec3::new(0.01, -0.02, 0.0))).z;
    assert!((depth0 - 0.32).abs() < 0.01, "{depth0}");

    for (target, scale) in [
        (0.5_f32, 0.0_f32),
        (0.5, 0.2),
        (0.5, 0.5),
        (0.5, 1.0),
        (0.5, 1.5),
        (0.25, 1.0),
        (0.8, 0.3),
        (0.5, -1.0),
        (0.0, 1.0),
    ] {
        let params = AimParams::default().with_depth(target, scale);
        let aim = aim_offset_to_center(&cam, &rig, &mount, &EmptyBones, &addon, &params);
        assert_centered(
            &format!("depth target {target} scale {scale}"),
            &cam,
            &rig,
            &mount,
            &EmptyBones,
            &addon,
            &params,
            &aim,
        );
        let expected = (depth0 + scale * (target - depth0)).max(MIN_DEPTH * 2.0);
        assert!((aim.target_depth - expected).abs() < 1e-5, "target {target} scale {scale}");
        // The applied offset really lands at that depth.
        let view_after = aim.scope_view + aim.offset; // identity camera, no aim rotation
        assert!((-view_after.z - aim.target_depth).abs() < 1e-5);
    }
}

#[test]
fn blend_weights() {
    let cam = camera();
    let rig = rig_at(Vec3::new(0.1, 0.05, -0.3), Quat::IDENTITY)
        .with_correction(Vec3::new(0.01, 0.0, 0.0), Vec3::new(0.0, 0.0, 0.05));
    let mount = ScopeMount::new().with_aim_z_rot(0.15);
    let addon = addon_scope(Vec3::new(0.03, 0.02, 0.0), Quat::IDENTITY);
    let full = aim_offset_to_center(&cam, &rig, &mount, &EmptyBones, &addon, &AimParams::default());
    let mut previous = f32::INFINITY;
    for w in [0.0_f32, 0.1, 0.25, 0.5, 0.75, 0.9, 1.0] {
        let aim = aim_offset_to_center(
            &cam,
            &rig,
            &mount,
            &EmptyBones,
            &addon,
            &AimParams::default().with_blend(w),
        );
        assert_eq!(aim.status, AimStatus::Solved);
        assert!((aim.offset - full.offset * w).length() < 1e-6, "w {w}");
        assert!((aim.rot - full.rot * w).length() < 1e-6, "w {w}");
        let ndc = aim.applied_ndc.length();
        assert!(ndc <= previous + 1e-6, "NDC must shrink monotonically with blend: {w}");
        previous = ndc;
        if w == 0.0 {
            assert_eq!(aim.applied_ndc, aim.ndc);
        }
        if w == 1.0 {
            assert!(ndc <= NDC_EPS);
        }
    }
    // Out-of-range weights are clamped.
    for w in [-1.0_f32, 2.0, 100.0] {
        let aim = aim_offset_to_center(
            &cam,
            &rig,
            &mount,
            &EmptyBones,
            &addon,
            &AimParams::default().with_blend(w),
        );
        let expected = if w < 0.0 { Vec3::ZERO } else { full.offset };
        assert!((aim.offset - expected).length() < 1e-6, "w {w}");
    }
}

#[test]
fn fov_and_aspect_variety() {
    let rig = rig_at(Vec3::new(0.12, -0.1, -0.36), Quat::from_rotation_z(-0.15));
    let mount = ScopeMount::new().with_aim_z_rot(-0.2);
    let addon = addon_scope(Vec3::new(0.02, 0.03, -0.01), Quat::IDENTITY);
    let params = AimParams::default();
    for fov_deg in [20.0_f32, 45.0, 60.0, 75.0, 90.0, 110.0] {
        for aspect in [1.0_f32, 4.0 / 3.0, 16.0 / 10.0, 16.0 / 9.0, 21.0 / 9.0] {
            let cam = HudCamera::from_pose(
                Vec3::new(0.3, -0.2, 1.5),
                Quat::from_euler(glam::EulerRot::YXZ, 0.4, 0.1, -0.05),
                fov_deg.to_radians(),
                aspect,
            );
            // Put the rig in front of this camera.
            let local = Mat4::from_rotation_translation(
                Quat::from_rotation_y(0.2),
                Vec3::new(0.1, -0.08, -0.34),
            );
            let rig = ViewModelRig { item_root: cam.world * local, ..rig.clone() };
            let aim = aim_offset_to_center(&cam, &rig, &mount, &EmptyBones, &addon, &params);
            assert_centered(
                &format!("fov {fov_deg} aspect {aspect}"),
                &cam,
                &rig,
                &mount,
                &EmptyBones,
                &addon,
                &params,
                &aim,
            );
        }
    }
}

#[test]
fn fallbacks_never_panic_or_produce_nan() {
    let cam = camera();
    let mount = ScopeMount::new();
    let params = AimParams::default();
    let rig = rig_at(Vec3::new(0.1, 0.0, -0.3), Quat::IDENTITY);

    // No bones at all.
    let aim = aim_offset_to_center(&cam, &rig, &mount, &EmptyBones, &EmptyBones, &params);
    assert_eq!(aim.status, AimStatus::MissingBone);
    assert_eq!(aim.offset, Vec3::ZERO);
    assert_eq!(aim.rot, Vec3::ZERO);
    assert!(aim.ndc.is_finite() && aim.applied_ndc.is_finite());

    // Non-finite bone matrix.
    let nan_bone = BoneTable::from_pairs([("wpn_scope", Mat4::from_cols_array(&[f32::NAN; 16]))]);
    let aim = aim_offset_to_center(&cam, &rig, &mount, &EmptyBones, &nan_bone, &params);
    assert_eq!(aim.status, AimStatus::MissingBone);
    assert_eq!(aim.offset, Vec3::ZERO);

    // Non-finite item_root.
    let bad_rig = ViewModelRig::new(Mat4::from_cols_array(&[f32::INFINITY; 16]));
    let addon = addon_scope(Vec3::ZERO, Quat::IDENTITY);
    let aim = aim_offset_to_center(&cam, &bad_rig, &mount, &EmptyBones, &addon, &params);
    assert!(!aim.is_solved());
    assert_eq!(aim.offset, Vec3::ZERO);
    assert!(aim.applied_ndc.is_finite());

    // Non-finite addon_item_pos.
    let bad_mount = mount.clone().with_addon_pos(Mat4::from_cols_array(&[f32::NAN; 16]));
    let aim = aim_offset_to_center(&cam, &rig, &bad_mount, &EmptyBones, &addon, &params);
    assert_eq!(aim.status, AimStatus::MissingBone);

    // Scope exactly on the camera plane and behind it.
    for z in [0.0_f32, 1e-4, 0.2] {
        let rig = rig_at(Vec3::new(0.0, 0.0, z), Quat::IDENTITY);
        let aim = aim_offset_to_center(&cam, &rig, &mount, &EmptyBones, &addon, &params);
        assert_eq!(aim.status, AimStatus::BehindCamera, "z {z}");
        assert_eq!(aim.offset, Vec3::ZERO);
        assert!(aim.applied_ndc.is_finite());
    }

    // Invalid camera parameters.
    for (fov, aspect) in [(0.0_f32, 1.0_f32), (std::f32::consts::PI, 1.0), (1.0, 0.0), (f32::NAN, 1.0)] {
        let bad = HudCamera::identity(fov, aspect);
        let aim = aim_offset_to_center(&bad, &rig, &mount, &EmptyBones, &addon, &params);
        assert_eq!(aim.status, AimStatus::InvalidCamera);
        assert_eq!(aim.offset, Vec3::ZERO);
    }

    // Non-finite depth parameters: keep depth, still centred.
    let aim = aim_offset_to_center(
        &cam,
        &rig,
        &mount,
        &EmptyBones,
        &addon,
        &AimParams::default().with_depth(f32::NAN, f32::INFINITY),
    );
    assert_eq!(aim.status, AimStatus::Solved);
    assert!(aim.applied_ndc.length() <= NDC_EPS);

    // AimOffset::inactive is all zero.
    let inactive = AimOffset::inactive();
    assert_eq!(inactive, AimOffset::ZERO);
    assert_eq!(inactive.status, AimStatus::Inactive);
    assert!(!inactive.is_solved());
    assert_eq!(AimOffset::default(), AimOffset::ZERO);
}

#[test]
fn determinism_and_no_drift() {
    let mut rng = Rng::new(0xD37E_2211);
    let cam = HudCamera::from_pose(Vec3::new(1.0, 2.0, -0.5), rng.quat(), FOV_Y, ASPECT);
    let local = Mat4::from_rotation_translation(
        Quat::from_rotation_x(0.15),
        Vec3::new(0.11, -0.07, -0.33),
    );
    let rig = ViewModelRig::new(cam.world * local)
        .with_correction(Vec3::new(0.005, -0.01, 0.02), Vec3::new(0.02, -0.03, 0.04))
        .with_base_rot(Vec3::new(0.01, 0.0, -0.02))
        .with_parent_bone("slot_1");
    let weapon = BoneTable::from_pairs([(
        "slot_1",
        Mat4::from_rotation_translation(Quat::from_rotation_y(0.4), Vec3::new(0.0, 0.01, -0.03)),
    )]);
    let mount = ScopeMount::new()
        .with_addon_pos(Mat4::from_translation(Vec3::new(0.0, 0.04, 0.0)))
        .with_aim_z_rot(0.25);
    let addon = addon_scope(Vec3::new(0.02, 0.015, -0.01), Quat::from_rotation_z(0.2));
    let params = AimParams::default();

    let first = aim_offset_to_center(&cam, &rig, &mount, &weapon, &addon, &params);
    for _ in 0..1000 {
        let again = aim_offset_to_center(&cam, &rig, &mount, &weapon, &addon, &params);
        assert_eq!(first, again, "same inputs must give the same output");
        assert_eq!(first.offset.to_array().map(f32::to_bits), again.offset.to_array().map(f32::to_bits));
    }
    // Repeatedly re-applying the offset and re-solving must not drift the scope
    // away from the centre (each solve lands on the same target depth).
    let mut rig = rig.clone();
    for step in 0..64 {
        let aim = aim_offset_to_center(&cam, &rig, &mount, &weapon, &addon, &params);
        assert!(aim.applied_ndc.length() <= NDC_EPS, "step {step}: {:?}", aim.applied_ndc);
        rig.item_root = applied_item_root(&cam, &rig, &mount, params.rotation_mode, aim.offset);
        // The next solve on the translated rig has (almost) nothing left to move.
        let after = aim_offset_to_center(&cam, &rig, &mount, &weapon, &addon, &params);
        assert!(
            after.offset.length() <= 2e-4,
            "step {step}: residual offset {:?}",
            after.offset
        );
        assert!(
            (after.target_depth - 0.5).abs() <= 1e-4,
            "step {step}: depth {}",
            after.target_depth
        );
        assert!(after.applied_ndc.length() <= NDC_EPS, "step {step}: {:?}", after.applied_ndc);
    }
    // The final projection is still the centre.
    let aim = aim_offset_to_center(&cam, &rig, &mount, &weapon, &addon, &params);
    assert!(aim.applied_ndc.length() <= NDC_EPS);
    assert!(aim.scope_view.length().is_finite());
    let _ = Vec2::ZERO;
}
