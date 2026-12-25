//! Viewmodel rig: HUD weapon root, corrective pose, optional parent bone and
//! the scope addon mount; plus the chain that turns them into a world matrix
//! for one aim bone.
//!
//! Chain order (mirrors the semantics of X-Ray `CWeapon::get_aim_offset_to_center`
//! without sharing its code):
//!
//! ```text
//! item_root * correction * [aim rotation] * [parent bone] * addon_item_pos * scope bone
//! ```
//!
//! * `correction` = `T(correct_offset) * R_hpb(correct_rot)` — rig-local corrective
//!   pose (`m_correction`: `correct_offset` / `correct_rot` in the configs).
//! * `aim rotation` = `Rz(-(aim_z_rot + roll))` — the extra aim rotation of the
//!   addon (`rotation_matrix` in X-Ray: `rotateZ(-addon_aim_z_rot)`); only inserted
//!   for [`crate::RotationMode::Exact`].
//! * `parent bone` — optional bone of the weapon model the addon is parented to
//!   (`bone_name` in X-Ray). A requested-but-missing bone attaches the addon to the
//!   weapon root (X-Ray behaviour) and is reported via [`BoneWorld::parent_bone_found`].
//! * `addon_item_pos` — transform of the addon model in the parent space
//!   (`addon_item_pos` in X-Ray).
//! * `scope bone` — global (model-space) matrix of `wpn_scope` / `wpn_scope_2` /
//!   `dot` on the addon model.

use glam::{Mat4, Quat, Vec3};

use crate::bones::BoneTransforms;
use crate::solver::RotationMode;

/// X-Ray `Fmatrix::setHPB(h, p, b)` as a column-vector `Mat4` rotation.
///
/// Uses the same construction as `gwe-anim::skeleton::bind_local_from_ik`, so HPB
/// angles in the HUD configs (`correct_rot`, `ancor_rot`) mix correctly with bone
/// matrices produced by `gwe-anim`. Bank `b` is a rotation about `Z` by `-b`,
/// heading `h` about `Y` by `-h`, pitch `p` about `X` by `-p`.
pub fn hpb_to_mat4(hpb: Vec3) -> Mat4 {
    let (sh, ch) = hpb.x.sin_cos();
    let (sp, cp) = hpb.y.sin_cos();
    let (sb, cb) = hpb.z.sin_cos();
    let cc = ch * cb;
    let cs = ch * sb;
    let sc = sh * cb;
    let ss = sh * sb;
    // `Fmatrix::setHPB` (`utils/xrMiscMath/matrix.cpp`); column-vector transpose.
    let i = Vec3::new(cc - sp * ss, -cp * sb, sp * cs + sc);
    let j = Vec3::new(sp * sc + cs, cp * cb, ss - sp * cc);
    let k = Vec3::new(-cp * sh, sp, cp * ch);
    Mat4::from_cols(i.extend(0.0), j.extend(0.0), k.extend(0.0), Vec3::ZERO.extend(1.0))
}

/// [`hpb_to_mat4`] as a (normalized) quaternion.
pub fn hpb_to_quat(hpb: Vec3) -> Quat {
    let (_, rot, _) = hpb_to_mat4(hpb).to_scale_rotation_translation();
    if rot.length_squared() > 0.0 {
        rot.normalize()
    } else {
        Quat::IDENTITY
    }
}

/// Which aim bone of the addon is solved for.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum AimSlot {
    /// `wpn_scope` — primary scope / iron sight aim point.
    #[default]
    Primary,
    /// `wpn_scope_2` — second zoom stage of a variable scope.
    Secondary,
    /// `dot` — laser designator (ЛЦУ).
    Laser,
}

/// The HUD weapon rig: where the weapon model sits and how the addon hangs off it.
#[derive(Debug, Clone, PartialEq)]
pub struct ViewModelRig {
    /// World (HUD/camera-space) transform of the weapon HUD model root — X-Ray
    /// `hud_transform` (usually the first frame of the idle pose).
    pub item_root: Mat4,
    /// Rig-local corrective translation, metres — `correct_offset`
    /// (`aim_hud_correct_offset_pos` / `..._alt_offset_pos`).
    pub correct_offset: Vec3,
    /// Rig-local corrective rotation, HPB radians — `correct_rot`
    /// (`aim_hud_correct_offset_rot` / `..._alt_offset_rot`).
    pub correct_rot: Vec3,
    /// HPB rotation vector of the hands/ancor aim pose (`ancor_rot`); only folded
    /// into [`ViewModelRig::aim_pose_rot`] (the `rot` output), never into the chain.
    pub base_rot: Vec3,
    /// Bone of the weapon model the addon is parented to (`bone_name` in the configs).
    pub parent_bone: Option<String>,
}

impl Default for ViewModelRig {
    fn default() -> Self {
        Self {
            item_root: Mat4::IDENTITY,
            correct_offset: Vec3::ZERO,
            correct_rot: Vec3::ZERO,
            base_rot: Vec3::ZERO,
            parent_bone: None,
        }
    }
}

impl ViewModelRig {
    /// Rig with an identity corrective pose and no parent bone.
    pub fn new(item_root: Mat4) -> Self {
        Self {
            item_root,
            ..Self::default()
        }
    }

    /// Set the corrective pose (`correct_offset` + `correct_rot`, HPB radians).
    pub fn with_correction(mut self, offset: Vec3, rot_hpb: Vec3) -> Self {
        self.correct_offset = offset;
        self.correct_rot = rot_hpb;
        self
    }

    /// Set the base rotation vector of the aim pose (`ancor_rot`, HPB radians).
    pub fn with_base_rot(mut self, base_rot: Vec3) -> Self {
        self.base_rot = base_rot;
        self
    }

    /// Parent the addon to a bone of the weapon model.
    pub fn with_parent_bone(mut self, name: impl Into<String>) -> Self {
        self.parent_bone = Some(name.into());
        self
    }

    /// Rig-local corrective matrix `T(correct_offset) * R_hpb(correct_rot)`.
    #[inline]
    pub fn correction(&self) -> Mat4 {
        Mat4::from_rotation_translation(
            hpb_to_quat(self.correct_rot),
            self.correct_offset,
        )
    }

    /// HPB rotation vector written to [`crate::AimOffset::rot`]:
    /// `base_rot + correct_rot + (0, 0, aim_z_rot + roll)`.
    #[inline]
    pub fn aim_pose_rot(&self, mount: &ScopeMount) -> Vec3 {
        self.base_rot + self.correct_rot + Vec3::new(0.0, 0.0, mount.aim_z_rot + mount.total_roll())
    }

    /// `item_root` translated by `world_delta` in world space (how an aim offset
    /// is applied to the rig).
    #[inline]
    pub fn translated(&self, world_delta: Vec3) -> Mat4 {
        Mat4::from_translation(world_delta) * self.item_root
    }
}

/// The scope addon mounted on the weapon: its model transform and aim bone names.
#[derive(Debug, Clone, PartialEq)]
pub struct ScopeMount {
    /// Transform of the addon model in the parent bone / weapon model space —
    /// X-Ray `addon_item_pos`.
    pub addon_item_pos: Mat4,
    /// Primary aim bone name (default `wpn_scope`).
    pub aim_bone: String,
    /// Second zoom bone (`wpn_scope_2`); `None` when the addon has no second stage.
    pub secondary_bone: Option<String>,
    /// Laser bone (`dot`); `None` when the addon has no laser.
    pub laser_bone: Option<String>,
    /// Roll about the aim axis applied in aim mode, radians — X-Ray `addon_aim_z_rot`.
    pub aim_z_rot: f32,
    /// Extra roll (radians) from the HUD profile data, e.g. a custom tilt.
    pub roll: f32,
    /// `inverted_attachment` data flag (plan 46): adds half a turn of roll.
    pub inverted: bool,
    /// `need_calc_with_rot` data flag: whether the aim rotation takes part in the
    /// solve. [`ScopeMount::rotation_mode`] maps it to [`RotationMode`].
    pub need_calc_with_rot: bool,
}

impl Default for ScopeMount {
    fn default() -> Self {
        Self {
            addon_item_pos: Mat4::IDENTITY,
            aim_bone: "wpn_scope".to_owned(),
            secondary_bone: Some("wpn_scope_2".to_owned()),
            laser_bone: Some("dot".to_owned()),
            aim_z_rot: 0.0,
            roll: 0.0,
            inverted: false,
            need_calc_with_rot: true,
        }
    }
}

impl ScopeMount {
    /// Mount with the standard X-Ray bone names (`wpn_scope`, `wpn_scope_2`, `dot`)
    /// and an identity `addon_item_pos`.
    pub fn new() -> Self {
        Self::default()
    }

    /// Set the addon model transform (`addon_item_pos`).
    pub fn with_addon_pos(mut self, addon_item_pos: Mat4) -> Self {
        self.addon_item_pos = addon_item_pos;
        self
    }

    /// Override the primary aim bone name.
    pub fn with_aim_bone(mut self, name: impl Into<String>) -> Self {
        self.aim_bone = name.into();
        self
    }

    /// Override the second zoom bone name.
    pub fn with_secondary_bone(mut self, name: impl Into<String>) -> Self {
        self.secondary_bone = Some(name.into());
        self
    }

    /// Declare that the addon has no second zoom bone.
    pub fn without_secondary_bone(mut self) -> Self {
        self.secondary_bone = None;
        self
    }

    /// Override the laser bone name.
    pub fn with_laser_bone(mut self, name: impl Into<String>) -> Self {
        self.laser_bone = Some(name.into());
        self
    }

    /// Declare that the addon has no laser bone.
    pub fn without_laser_bone(mut self) -> Self {
        self.laser_bone = None;
        self
    }

    /// Set `addon_aim_z_rot` (radians).
    pub fn with_aim_z_rot(mut self, radians: f32) -> Self {
        self.aim_z_rot = radians;
        self
    }

    /// Set the extra roll (radians).
    pub fn with_roll(mut self, radians: f32) -> Self {
        self.roll = radians;
        self
    }

    /// Set the `inverted_attachment` flag.
    pub fn with_inverted(mut self, inverted: bool) -> Self {
        self.inverted = inverted;
        self
    }

    /// Set the `need_calc_with_rot` flag.
    pub fn with_need_calc_with_rot(mut self, need: bool) -> Self {
        self.need_calc_with_rot = need;
        self
    }

    /// Total roll applied in aim mode: `roll + π` when `inverted`.
    #[inline]
    pub fn total_roll(&self) -> f32 {
        self.roll + if self.inverted { std::f32::consts::PI } else { 0.0 }
    }

    /// Aim rotation applied rig-locally: `Rz(-(aim_z_rot + roll))`.
    ///
    /// Matches X-Ray's `R.rotateZ(-item->addon_aim_z_rot)`; in HPB terms this is
    /// a bank of `aim_z_rot + roll` (see [`hpb_to_mat4`]).
    #[inline]
    pub fn aim_rotation(&self) -> Quat {
        Quat::from_rotation_z(-(self.aim_z_rot + self.total_roll()))
    }

    /// Rotation mode suggested by the `need_calc_with_rot` data flag.
    #[inline]
    pub fn rotation_mode(&self) -> RotationMode {
        if self.need_calc_with_rot {
            RotationMode::Exact
        } else {
            RotationMode::Off
        }
    }

    /// Bone name for `slot`, `None` when the mount declares no such bone.
    #[inline]
    pub fn bone_name(&self, slot: AimSlot) -> Option<&str> {
        match slot {
            AimSlot::Primary => {
                if self.aim_bone.is_empty() {
                    None
                } else {
                    Some(self.aim_bone.as_str())
                }
            }
            AimSlot::Secondary => self.secondary_bone.as_deref(),
            AimSlot::Laser => self.laser_bone.as_deref(),
        }
    }
}

/// Result of evaluating the rig chain for one bone.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct BoneWorld {
    /// Rig-local matrix from the rig root to the bone (everything after `item_root`).
    pub rel: Mat4,
    /// World matrix: `item_root * rel`.
    pub world: Mat4,
    /// `false` when a parent bone was requested but the weapon skeleton has no
    /// such bone — the addon is then attached to the weapon root (X-Ray behaviour).
    pub parent_bone_found: bool,
}

/// Evaluate the chain `correction * [aim rotation] * [parent bone] * addon_item_pos * bone`.
///
/// Returns `None` when the aim bone is absent, a bone matrix is non-finite, or the
/// resulting matrix is not finite (the solver turns this into a safe fallback).
/// Never allocates and never panics.
pub fn aim_bone_world<W, A>(
    rig: &ViewModelRig,
    mount: &ScopeMount,
    weapon_bones: &W,
    addon_bones: &A,
    bone_name: &str,
    include_aim_rotation: bool,
) -> Option<BoneWorld>
where
    W: BoneTransforms + ?Sized,
    A: BoneTransforms + ?Sized,
{
    let mut rel = rig.correction();
    if include_aim_rotation {
        rel *= Mat4::from_quat(mount.aim_rotation());
    }
    let mut parent_bone_found = true;
    if let Some(name) = rig.parent_bone.as_deref() {
        if !name.is_empty() {
            match weapon_bones.global(name) {
                Some(m) if m.is_finite() => rel *= m,
                _ => parent_bone_found = false,
            }
        }
    }
    if !mount.addon_item_pos.is_finite() || !rel.is_finite() {
        return None;
    }
    rel *= mount.addon_item_pos;
    let bone = addon_bones.global(bone_name)?;
    if !bone.is_finite() {
        return None;
    }
    rel *= bone;
    if !rel.is_finite() {
        return None;
    }
    let world = rig.item_root * rel;
    if !world.is_finite() {
        return None;
    }
    Some(BoneWorld {
        rel,
        world,
        parent_bone_found,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bones::BoneTable;

    #[test]
    fn hpb_single_axis_signs() {
        // Bank b -> Rz(-b); heading h -> Ry(-h); pitch p -> Rx(-p).
        let b = 0.37_f32;
        let q = hpb_to_quat(Vec3::new(0.0, 0.0, b));
        let d = (q * Quat::from_rotation_z(-b).conjugate()).xyz().length().min(1.0);
        assert!(2.0 * d.asin() < 1e-5);
        let h = -0.21_f32;
        let q = hpb_to_quat(Vec3::new(h, 0.0, 0.0));
        let d = (q * Quat::from_rotation_y(-h).conjugate()).xyz().length().min(1.0);
        assert!(2.0 * d.asin() < 1e-5);
        let p = 0.42_f32;
        let q = hpb_to_quat(Vec3::new(0.0, p, 0.0));
        let d = (q * Quat::from_rotation_x(-p).conjugate()).xyz().length().min(1.0);
        assert!(2.0 * d.asin() < 1e-5);
    }

    #[test]
    fn hpb_matrix_is_orthonormal_and_matches_quat() {
        let hpb = Vec3::new(0.3, -0.5, 0.8);
        let m = hpb_to_mat4(hpb);
        let q = hpb_to_quat(hpb);
        // The columns are orthonormal and the translation is zero.
        let c0 = m.x_axis.truncate();
        let c1 = m.y_axis.truncate();
        let c2 = m.z_axis.truncate();
        assert!((c0.length() - 1.0).abs() < 1e-5);
        assert!((c1.length() - 1.0).abs() < 1e-5);
        assert!((c2.length() - 1.0).abs() < 1e-5);
        assert!(c0.dot(c1).abs() < 1e-5 && c0.dot(c2).abs() < 1e-5);
        assert_eq!(m.w_axis, Vec3::ZERO.extend(1.0));
        // The quaternion reproduces the matrix.
        let mq = Mat4::from_quat(q);
        for i in 0..12 {
            assert!((m.to_cols_array()[i] - mq.to_cols_array()[i]).abs() < 1e-5);
        }
        // Composing HPB rotations matches multiplying the matrices.
        let a = hpb_to_quat(Vec3::new(0.1, 0.2, 0.3));
        let b = hpb_to_quat(Vec3::new(-0.4, 0.5, -0.6));
        let ab = Mat4::from_quat(a * b);
        let prod =
            hpb_to_mat4(Vec3::new(0.1, 0.2, 0.3)) * hpb_to_mat4(Vec3::new(-0.4, 0.5, -0.6));
        for i in 0..12 {
            assert!((ab.to_cols_array()[i] - prod.to_cols_array()[i]).abs() < 1e-5);
        }
    }

    #[test]
    fn mount_roll_and_rotation_mode() {
        let m = ScopeMount::new();
        assert_eq!(m.bone_name(AimSlot::Primary), Some("wpn_scope"));
        assert_eq!(m.bone_name(AimSlot::Secondary), Some("wpn_scope_2"));
        assert_eq!(m.bone_name(AimSlot::Laser), Some("dot"));
        assert_eq!(m.rotation_mode(), RotationMode::Exact);
        assert_eq!(m.total_roll(), 0.0);
        let m = m.with_inverted(true).with_roll(0.25);
        assert!((m.total_roll() - (std::f32::consts::PI + 0.25)).abs() < 1e-6);
        // Aim rotation: Rz(-(aim_z_rot + total_roll)).
        let m = m.with_aim_z_rot(0.5);
        let q = m.aim_rotation();
        let expected = Quat::from_rotation_z(-(0.5 + std::f32::consts::PI + 0.25));
        let d = (q * expected.conjugate()).xyz().length().min(1.0);
        assert!(2.0 * d.asin() < 1e-5);
        assert_eq!(
            m.clone().with_need_calc_with_rot(false).rotation_mode(),
            RotationMode::Off
        );
        let m = ScopeMount::new().without_secondary_bone().without_laser_bone();
        assert_eq!(m.bone_name(AimSlot::Secondary), None);
        assert_eq!(m.bone_name(AimSlot::Laser), None);
        let m = ScopeMount::new().with_aim_bone("");
        assert_eq!(m.bone_name(AimSlot::Primary), None);
    }

    #[test]
    fn chain_order_and_missing_parent() {
        let rig = ViewModelRig::new(Mat4::from_translation(Vec3::new(0.0, 0.0, -0.4)))
            .with_correction(Vec3::new(0.01, 0.0, 0.0), Vec3::new(0.0, 0.0, 0.2))
            .with_parent_bone("slot_1");
        let mount = ScopeMount::new()
            .with_addon_pos(Mat4::from_translation(Vec3::new(0.0, 0.05, 0.0)))
            .with_aim_z_rot(0.1);
        let weapon = BoneTable::from_pairs([(
            "SLOT_1",
            Mat4::from_translation(Vec3::new(0.0, 0.0, -0.1)),
        )]);
        let addon =
            BoneTable::from_pairs([("wpn_scope", Mat4::from_translation(Vec3::new(0.02, 0.0, 0.0)))]);

        let no_rot = aim_bone_world(&rig, &mount, &weapon, &addon, "wpn_scope", false).unwrap();
        let with_rot = aim_bone_world(&rig, &mount, &weapon, &addon, "wpn_scope", true).unwrap();
        assert!(no_rot.parent_bone_found && with_rot.parent_bone_found);
        // Manual chain multiplication must match.
        let expected = rig.item_root
            * rig.correction()
            * Mat4::from_quat(mount.aim_rotation())
            * Mat4::from_translation(Vec3::new(0.0, 0.0, -0.1))
            * Mat4::from_translation(Vec3::new(0.0, 0.05, 0.0))
            * Mat4::from_translation(Vec3::new(0.02, 0.0, 0.0));
        for i in 0..16 {
            assert!((with_rot.world.to_cols_array()[i] - expected.to_cols_array()[i]).abs() < 1e-6);
        }
        // The aim rotation really changes the chain: `rel` includes Rz(-0.1) after the correction.
        let rot_part = rig.correction().inverse() * with_rot.rel;
        let expected_rot = Mat4::from_quat(mount.aim_rotation());
        for i in 0..12 {
            assert!((rot_part.to_cols_array()[i] - expected_rot.to_cols_array()[i]).abs() < 1e-6);
        }
        assert!((with_rot.world - no_rot.world).to_cols_array()[0].abs() > 1e-3);

        // Missing parent bone: attached to the weapon root, reported as not found.
        let missing =
            aim_bone_world(&rig, &mount, &BoneTable::new(), &addon, "wpn_scope", false).unwrap();
        assert!(!missing.parent_bone_found);
        // Missing aim bone: no chain at all.
        assert!(aim_bone_world(&rig, &mount, &weapon, &addon, "wpn_scope_2", false).is_none());
        // Non-finite bone matrix: rejected.
        let nan = BoneTable::from_pairs([("wpn_scope", Mat4::from_cols_array(&[f32::NAN; 16]))]);
        assert!(aim_bone_world(&rig, &mount, &weapon, &nan, "wpn_scope", false).is_none());
    }

    #[test]
    fn aim_pose_rot_folds_base_correct_and_mount() {
        let rig = ViewModelRig::new(Mat4::IDENTITY)
            .with_correction(Vec3::ZERO, Vec3::new(0.1, 0.2, 0.3))
            .with_base_rot(Vec3::new(0.4, -0.1, 0.05));
        let mount = ScopeMount::new().with_aim_z_rot(0.2).with_roll(0.01).with_inverted(true);
        let rot = rig.aim_pose_rot(&mount);
        assert!((rot.x - 0.5).abs() < 1e-6);
        assert!((rot.y - 0.1).abs() < 1e-6);
        assert!((rot.z - (0.3 + 0.05 + 0.2 + 0.01 + std::f32::consts::PI)).abs() < 1e-5);
    }
}
