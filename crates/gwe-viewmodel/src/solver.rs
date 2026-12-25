//! `aim_offset_to_center`: deterministic solver that moves the HUD weapon rig so
//! that the aim bone of the scope projects to the screen centre (NDC ≈ 0, 0).
//!
//! # Exact centre condition
//!
//! Let `p_world` be the aim bone position through the full chain
//! ([`crate::rig::aim_bone_world`]) and `p_view = view * p_world` its
//! camera-local position (depth `depth = -p_view.z > 0`).
//!
//! The solver picks the target point on the camera optical axis at depth
//!
//! ```text
//! d = depth + depth_scale * (target_depth - depth)      // lerp(depth, target_depth, depth_scale)
//! t_view = (0, 0, -d)
//! ```
//!
//! and the camera-local shift `delta_view = t_view - p_view`. Expressed in
//! cam_base space (the camera-local frame pre-rotated by the aim rotation `R`,
//! [`RotationMode::Exact`] / [`RotationMode::Compensated`]):
//!
//! ```text
//! offset = R^-1 * delta_view
//! ```
//!
//! Applying the offset means translating the rig root in world space by
//! `camera_rotation * R * offset` ([`applied_item_root`]); then
//! `p_view' = p_view + R * offset = t_view`, so `x = y = 0` and the projection is
//! exactly NDC `(0, 0)` for any `depth_scale`, `target_depth`, FOV and aspect.
//! `applied_ndc` in [`AimOffset`] is that projection, recomputed from the
//! translated chain (not copied from the target), so tests check the real result.
//!
//! # Rotation modes
//!
//! * [`RotationMode::Off`] — no extra aim rotation; `cam_base_rot = identity`.
//! * [`RotationMode::Exact`] — the aim rotation `Rz(-(aim_z_rot + roll))` is part
//!   of the rig chain (it moves the scope), the offset is solved for the rotated
//!   chain and expressed in `cam_base = camera * R`. Recommended.
//! * [`RotationMode::Compensated`] — X-Ray `need_calc_with_rot` analogue: the rig
//!   chain is evaluated *without* `R` (the rotation is delivered by the external
//!   aim pose / base frame), the offset is expressed in the rotated `cam_base`.
//!   The difference between the with- and without-rotation scope positions is
//!   reported in [`AimOffset::rotation_shift`] (`p_with - p_no` in cam_base
//!   space) — the quantity X-Ray subtracts as `world_correction`.
//!
//! # Fallbacks
//!
//! Missing bone, non-finite matrices, a scope at/behind the camera plane or an
//! invalid camera return an [`AimOffset`] with zero offset/rot and a non-solved
//! [`AimStatus`]; nothing panics and no `NaN` is ever produced.

use glam::{Mat4, Quat, Vec2, Vec3};

use crate::bones::BoneTransforms;
use crate::camera::{HudCamera, MIN_DEPTH};
use crate::rig::{aim_bone_world, AimSlot, ScopeMount, ViewModelRig};

/// Default nominal depth of the scope bone in camera space, metres (`0.5` in X-Ray).
pub const DEFAULT_TARGET_DEPTH: f32 = 0.5;
/// Default depth blend: `1.0` puts the scope exactly at [`DEFAULT_TARGET_DEPTH`],
/// `0.0` keeps the original depth (only x/y are centred).
pub const DEFAULT_DEPTH_SCALE: f32 = 1.0;

/// How the extra aim rotation (`aim_z_rot` / roll) takes part in the solve.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum RotationMode {
    /// The rig is not additionally rotated in aim mode.
    Off,
    /// The aim rotation is applied rig-locally (part of the chain); the offset is
    /// solved for the rotated chain in `cam_base = camera * R`. Exact.
    #[default]
    Exact,
    /// X-Ray `need_calc_with_rot` analogue: the chain is solved without `R`, the
    /// offset is expressed in the rotated `cam_base` (rotation supplied by the
    /// external aim pose). Exact when the caller applies the offset without adding
    /// `R` to the chain.
    Compensated,
}

impl RotationMode {
    /// Rotation applied to the base frame (`cam_base = camera * R`).
    #[inline]
    pub fn cam_base_rot(self, mount: &ScopeMount) -> Quat {
        match self {
            RotationMode::Off => Quat::IDENTITY,
            RotationMode::Exact | RotationMode::Compensated => mount.aim_rotation(),
        }
    }

    /// Whether the aim rotation is inserted into the rig chain.
    #[inline]
    pub fn in_chain(self) -> bool {
        matches!(self, RotationMode::Exact)
    }
}

/// Outcome of a solve.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum AimStatus {
    /// Nothing solved: aiming is inactive (hip pose, zero offset).
    Inactive,
    /// Exact solve succeeded.
    Solved,
    /// Manual laser trim applied (X-Ray `dot` parity).
    Manual,
    /// The aim bone (or the slot's bone name) is absent / a matrix was not finite.
    MissingBone,
    /// The aim bone is at or behind the camera plane (`-z_view < MIN_DEPTH`).
    BehindCamera,
    /// The camera parameters are invalid (FOV/aspect/matrix).
    InvalidCamera,
    /// The solved offset or the projection is not finite.
    NonFinite,
}

impl AimStatus {
    /// Whether the offset is usable (`Solved` or `Manual`).
    #[inline]
    pub fn is_solved(self) -> bool {
        matches!(self, AimStatus::Solved | AimStatus::Manual)
    }
}

/// Manual laser trim (X-Ray hard-codes `(-0.04, -0.04, 0)` / `(0, 0, -0.2)` for
/// the `dot` bone). Used only when [`AimParams::laser_trim`] is set and
/// [`AimSlot::Laser`] is requested.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct LaserTrim {
    /// Rig offset in cam_base space, metres.
    pub offset: Vec3,
    /// Aim pose rotation, HPB radians.
    pub rot: Vec3,
}

impl LaserTrim {
    /// The values X-Ray writes for the `dot` bone (`Weapon.cpp:6319-6322`).
    pub const XRAY_DOT: LaserTrim = LaserTrim {
        offset: Vec3::new(-0.04, -0.04, 0.0),
        rot: Vec3::new(0.0, 0.0, -0.2),
    };
}

/// Solver parameters.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct AimParams {
    /// Which aim bone of the mount to centre.
    pub slot: AimSlot,
    /// How the aim rotation participates ([`RotationMode`]).
    pub rotation_mode: RotationMode,
    /// Nominal depth of the centred scope in camera space, metres.
    pub target_depth: f32,
    /// How much of `target_depth - depth` is applied (`1` = full, `0` = keep depth).
    pub depth_scale: f32,
    /// Hip↔aim blend weight in `[0, 1]` (`0` = hip, `1` = full aim); scales the
    /// offset and the rotation vector.
    pub blend: f32,
    /// Manual laser trim for [`AimSlot::Laser`] (X-Ray `dot` parity).
    pub laser_trim: Option<LaserTrim>,
}

impl Default for AimParams {
    fn default() -> Self {
        Self {
            slot: AimSlot::Primary,
            rotation_mode: RotationMode::Exact,
            target_depth: DEFAULT_TARGET_DEPTH,
            depth_scale: DEFAULT_DEPTH_SCALE,
            blend: 1.0,
            laser_trim: None,
        }
    }
}

impl AimParams {
    /// Defaults with the rotation mode suggested by the mount's
    /// `need_calc_with_rot` data flag.
    pub fn for_mount(mount: &ScopeMount) -> Self {
        Self {
            rotation_mode: mount.rotation_mode(),
            ..Self::default()
        }
    }

    /// Select the aim bone slot.
    pub fn with_slot(mut self, slot: AimSlot) -> Self {
        self.slot = slot;
        self
    }

    /// Set `target_depth` and `depth_scale`.
    pub fn with_depth(mut self, target_depth: f32, depth_scale: f32) -> Self {
        self.target_depth = target_depth;
        self.depth_scale = depth_scale;
        self
    }

    /// Set the hip↔aim blend weight.
    pub fn with_blend(mut self, blend: f32) -> Self {
        self.blend = blend;
        self
    }

    /// Set the rotation mode.
    pub fn with_rotation_mode(mut self, rotation_mode: RotationMode) -> Self {
        self.rotation_mode = rotation_mode;
        self
    }

    /// Enable the manual laser trim for [`AimSlot::Laser`].
    pub fn with_laser_trim(mut self, trim: LaserTrim) -> Self {
        self.laser_trim = Some(trim);
        self
    }
}

/// Result of [`aim_offset_to_center`].
/// Default is [`AimOffset::ZERO`] (inactive).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct AimOffset {
    /// Rig root translation in cam_base space, metres. Apply as
    /// `item_root' = T(camera_rot * R * offset) * item_root` ([`applied_item_root`]).
    pub offset: Vec3,
    /// Aim pose rotation, HPB radians (`base_rot + correct_rot + (0, 0, aim_z_rot + roll)`),
    /// scaled by `blend`.
    pub rot: Vec3,
    /// Aim bone position in world space for the solved chain (before the offset).
    pub scope_world: Vec3,
    /// The same position in camera-local space.
    pub scope_view: Vec3,
    /// NDC of the aim bone before applying the offset (`None` projection → `(0,0)`).
    pub ndc: Vec2,
    /// NDC of the aim bone after applying the offset (≈ `(0,0)` when solved).
    pub applied_ndc: Vec2,
    /// `p_with - p_no` (aim rotation on vs off) in cam_base space; zero for
    /// [`RotationMode::Off`]. X-Ray subtracts this as `world_correction`.
    pub rotation_shift: Vec3,
    /// Depth of the aim bone along the camera axis after the offset, metres.
    pub target_depth: f32,
    /// `false` when a parent bone was requested but absent (addon at weapon root).
    pub parent_bone_found: bool,
    /// Solve outcome.
    pub status: AimStatus,
}

impl Default for AimOffset {
    fn default() -> Self {
        Self::ZERO
    }
}

impl AimOffset {
    /// All-zero offset with [`AimStatus::Inactive`].
    pub const ZERO: AimOffset = AimOffset {
        offset: Vec3::ZERO,
        rot: Vec3::ZERO,
        scope_world: Vec3::ZERO,
        scope_view: Vec3::ZERO,
        ndc: Vec2::ZERO,
        applied_ndc: Vec2::ZERO,
        rotation_shift: Vec3::ZERO,
        target_depth: 0.0,
        parent_bone_found: false,
        status: AimStatus::Inactive,
    };

    /// Safe fallback: zero offset/rot, no NaN, with the failure reason.
    pub fn fallback(status: AimStatus) -> Self {
        Self {
            status,
            ..Self::ZERO
        }
    }

    /// Zero offset with [`AimStatus::Inactive`] (aiming is off).
    #[inline]
    pub fn inactive() -> Self {
        Self::ZERO
    }

    /// Whether the offset is usable.
    #[inline]
    pub fn is_solved(&self) -> bool {
        self.status.is_solved()
    }
}

/// Resolve the bone name for `params.slot` (empty / absent → `None`).
#[inline]
fn slot_bone<'m>(mount: &'m ScopeMount, slot: AimSlot) -> Option<&'m str> {
    mount.bone_name(slot).filter(|n| !n.is_empty())
}

/// World-space translation of the rig root for a cam_base-space `offset`.
#[inline]
pub fn offset_world_delta(
    camera: &HudCamera,
    mount: &ScopeMount,
    rotation_mode: RotationMode,
    offset: Vec3,
) -> Vec3 {
    camera.cam_base_to_world_delta(rotation_mode.cam_base_rot(mount), offset)
}

/// The rig root (`item_root`) after applying an aim offset in cam_base space.
#[inline]
pub fn applied_item_root(
    camera: &HudCamera,
    rig: &ViewModelRig,
    mount: &ScopeMount,
    rotation_mode: RotationMode,
    offset: Vec3,
) -> Mat4 {
    rig.translated(offset_world_delta(camera, mount, rotation_mode, offset))
}

/// Re-evaluate the chain with `offset` applied and project the aim bone: an
/// independent verification path for tests and debug overlays.
pub fn project_after_offset<W, A>(
    camera: &HudCamera,
    rig: &ViewModelRig,
    mount: &ScopeMount,
    weapon_bones: &W,
    addon_bones: &A,
    rotation_mode: RotationMode,
    slot: AimSlot,
    offset: Vec3,
) -> Option<Vec2>
where
    W: BoneTransforms + ?Sized,
    A: BoneTransforms + ?Sized,
{
    let bone = slot_bone(mount, slot)?;
    let chain =
        aim_bone_world(rig, mount, weapon_bones, addon_bones, bone, rotation_mode.in_chain())?;
    let p_world = chain.world.transform_point3(Vec3::ZERO);
    let world_delta = offset_world_delta(camera, mount, rotation_mode, offset);
    camera.project(p_world + world_delta)
}

/// Solve the aim offset that puts the aim bone of `mount` into the screen centre.
///
/// See the module docs for the exact condition and conventions. Zero
/// allocations; never panics; never returns `NaN`.
pub fn aim_offset_to_center<W, A>(
    camera: &HudCamera,
    rig: &ViewModelRig,
    mount: &ScopeMount,
    weapon_bones: &W,
    addon_bones: &A,
    params: &AimParams,
) -> AimOffset
where
    W: BoneTransforms + ?Sized,
    A: BoneTransforms + ?Sized,
{
    if !camera.is_valid() {
        return AimOffset::fallback(AimStatus::InvalidCamera);
    }
    let Some(bone_name) = slot_bone(mount, params.slot) else {
        return AimOffset::fallback(AimStatus::MissingBone);
    };
    let mode = params.rotation_mode;
    let cam_base_rot = mode.cam_base_rot(mount);
    let blend = params.blend.clamp(0.0, 1.0);

    // Manual laser trim (X-Ray parity for the `dot` bone): the values are used as-is.
    if let (AimSlot::Laser, Some(trim)) = (params.slot, params.laser_trim) {
        let mut out = AimOffset::fallback(AimStatus::Manual);
        out.offset = trim.offset * blend;
        out.rot = trim.rot * blend;
        out.target_depth = params.target_depth;
        if let Some(chain) = aim_bone_world(rig, mount, weapon_bones, addon_bones, bone_name, mode.in_chain())
        {
            let p_world = chain.world.transform_point3(Vec3::ZERO);
            let p_view = camera.view.transform_point3(p_world);
            out.parent_bone_found = chain.parent_bone_found;
            if p_world.is_finite() && p_view.is_finite() {
                out.scope_world = p_world;
                out.scope_view = p_view;
                out.ndc = camera.project_view(p_view).unwrap_or(Vec2::ZERO);
                let delta = offset_world_delta(camera, mount, mode, out.offset);
                out.applied_ndc = camera.project(p_world + delta).unwrap_or(Vec2::ZERO);
            }
        }
        return out;
    }

    let Some(chain) =
        aim_bone_world(rig, mount, weapon_bones, addon_bones, bone_name, mode.in_chain())
    else {
        return AimOffset::fallback(AimStatus::MissingBone);
    };
    let p_world = chain.world.transform_point3(Vec3::ZERO);
    let p_view = camera.view.transform_point3(p_world);
    if !p_world.is_finite() || !p_view.is_finite() {
        return AimOffset::fallback(AimStatus::NonFinite);
    }
    if p_view.z >= -MIN_DEPTH {
        let mut out = AimOffset::fallback(AimStatus::BehindCamera);
        out.scope_world = p_world;
        out.scope_view = p_view;
        out.parent_bone_found = chain.parent_bone_found;
        return out;
    }

    let depth = -p_view.z;
    let target_depth = if params.depth_scale.is_finite() && params.target_depth.is_finite() {
        // Clamp so the target point is strictly in front of the near plane (the
        // projection needs `-z > MIN_DEPTH`); the centre condition is unaffected.
        (depth + params.depth_scale * (params.target_depth - depth)).max(MIN_DEPTH * 2.0)
    } else {
        depth
    };
    // Camera-local shift that moves the bone onto the optical axis at `target_depth`.
    let delta_view = Vec3::new(-p_view.x, -p_view.y, -target_depth - p_view.z);
    let offset = (cam_base_rot.inverse() * delta_view) * blend;

    // With/without rotation difference (X-Ray `world_correction`), in cam_base space.
    let rotation_shift = if mode == RotationMode::Off {
        Vec3::ZERO
    } else {
        let other = if mode.in_chain() {
            // Chain already contains the rotation: evaluate the unrotated one.
            aim_bone_world(rig, mount, weapon_bones, addon_bones, bone_name, false)
        } else {
            // Chain is unrotated: evaluate the rotated one.
            aim_bone_world(rig, mount, weapon_bones, addon_bones, bone_name, true)
        };
        match other {
            Some(o) => {
                let p_other = o.world.transform_point3(Vec3::ZERO);
                let delta = if mode.in_chain() {
                    p_world - p_other
                } else {
                    p_other - p_world
                };
                let delta_view_other = camera.view.transform_vector3(delta);
                cam_base_rot.inverse() * delta_view_other
            }
            None => Vec3::ZERO,
        }
    };

    let rot = rig.aim_pose_rot(mount) * blend;
    let world_delta = camera.cam_base_to_world_delta(cam_base_rot, offset);
    let applied_ndc = camera.project(p_world + world_delta).unwrap_or(Vec2::ZERO);
    let ndc = camera.project_view(p_view).unwrap_or(Vec2::ZERO);
    if !offset.is_finite()
        || !rot.is_finite()
        || !applied_ndc.is_finite()
        || !ndc.is_finite()
        || !rotation_shift.is_finite()
    {
        return AimOffset::fallback(AimStatus::NonFinite);
    }
    AimOffset {
        offset,
        rot,
        scope_world: p_world,
        scope_view: p_view,
        ndc,
        applied_ndc,
        rotation_shift,
        target_depth,
        parent_bone_found: chain.parent_bone_found,
        status: AimStatus::Solved,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bones::{BoneTable, EmptyBones};

    fn camera() -> HudCamera {
        HudCamera::identity(60.0_f32.to_radians(), 16.0 / 9.0)
    }

    fn addon_with_scope(pos: Vec3) -> BoneTable {
        BoneTable::from_pairs([("wpn_scope", Mat4::from_translation(pos))])
    }

    #[test]
    fn solves_a_simple_case_exactly() {
        let cam = camera();
        let rig = ViewModelRig::new(Mat4::from_translation(Vec3::new(0.12, -0.09, -0.35)));
        let mount = ScopeMount::new();
        let addon = addon_with_scope(Vec3::new(0.03, 0.02, -0.05));
        let aim = aim_offset_to_center(&cam, &rig, &mount, &EmptyBones, &addon, &AimParams::default());
        assert_eq!(aim.status, AimStatus::Solved);
        assert!(aim.applied_ndc.length() < 1e-6, "{:?}", aim.applied_ndc);
        // Independent check: rebuild the rig with the offset and project again.
        let root = applied_item_root(&cam, &rig, &mount, RotationMode::Exact, aim.offset);
        let rig2 = ViewModelRig { item_root: root, ..rig.clone() };
        let aim2 = aim_offset_to_center(&cam, &rig2, &mount, &EmptyBones, &addon, &AimParams::default());
        assert!(aim2.applied_ndc.length() < 1e-6);
        // The offset moved the scope to the target depth (depth_scale = 1).
        assert!((aim.target_depth - DEFAULT_TARGET_DEPTH).abs() < 1e-6);
        let projected = project_after_offset(
            &cam,
            &rig,
            &mount,
            &EmptyBones,
            &addon,
            RotationMode::Exact,
            AimSlot::Primary,
            aim.offset,
        )
        .unwrap();
        assert!(projected.length() < 1e-6);
    }

    #[test]
    fn fallbacks_are_safe() {
        let cam = camera();
        let rig = ViewModelRig::new(Mat4::from_translation(Vec3::new(0.1, 0.0, -0.4)));
        let mount = ScopeMount::new();
        let empty = BoneTable::new();
        let aim = aim_offset_to_center(&cam, &rig, &mount, &EmptyBones, &empty, &AimParams::default());
        assert_eq!(aim.status, AimStatus::MissingBone);
        assert_eq!(aim.offset, Vec3::ZERO);
        assert_eq!(aim.rot, Vec3::ZERO);
        assert!(!aim.is_solved());
        assert!(aim.applied_ndc.is_finite());

        // Behind the camera.
        let rig_back = ViewModelRig::new(Mat4::from_translation(Vec3::new(0.0, 0.0, 0.4)));
        let addon = addon_with_scope(Vec3::ZERO);
        let aim = aim_offset_to_center(&cam, &rig_back, &mount, &EmptyBones, &addon, &AimParams::default());
        assert_eq!(aim.status, AimStatus::BehindCamera);
        assert_eq!(aim.offset, Vec3::ZERO);

        // Non-finite bone matrix.
        let nan = BoneTable::from_pairs([("wpn_scope", Mat4::from_cols_array(&[f32::NAN; 16]))]);
        let aim = aim_offset_to_center(&cam, &rig, &mount, &EmptyBones, &nan, &AimParams::default());
        assert_eq!(aim.status, AimStatus::MissingBone);
        assert_eq!(aim.offset, Vec3::ZERO);

        // Invalid camera.
        let bad = HudCamera::identity(0.0, 1.0);
        let aim = aim_offset_to_center(&bad, &rig, &mount, &EmptyBones, &addon, &AimParams::default());
        assert_eq!(aim.status, AimStatus::InvalidCamera);
        assert_eq!(aim.offset, Vec3::ZERO);

        // Non-finite depth parameters fall back to "keep depth".
        let params = AimParams::default().with_depth(f32::NAN, 1.0);
        let aim = aim_offset_to_center(&cam, &rig, &mount, &EmptyBones, &addon, &params);
        assert_eq!(aim.status, AimStatus::Solved);
        assert!(aim.applied_ndc.length() < 1e-6);
    }

    #[test]
    fn depth_blend_keeps_the_centre() {
        let cam = camera();
        let rig = ViewModelRig::new(Mat4::from_translation(Vec3::new(0.1, 0.05, -0.3)));
        let mount = ScopeMount::new();
        let addon = addon_with_scope(Vec3::new(0.01, 0.0, 0.0));
        let depth_before = -rig.item_root.transform_point3(Vec3::new(0.01, 0.0, 0.0)).z;
        for scale in [0.0_f32, 0.2, 0.5, 1.0, 2.0, -0.5] {
            let params = AimParams::default().with_depth(0.5, scale);
            let aim = aim_offset_to_center(&cam, &rig, &mount, &EmptyBones, &addon, &params);
            assert!(aim.applied_ndc.length() < 1e-6, "scale {scale}: {:?}", aim.applied_ndc);
            let expected = depth_before + scale * (0.5 - depth_before);
            assert!((aim.target_depth - expected).abs() < 1e-5, "scale {scale}");
        }
        // depth_scale = 0 keeps the depth exactly, 1 lands on target_depth.
        let aim = aim_offset_to_center(
            &cam,
            &rig,
            &mount,
            &EmptyBones,
            &addon,
            &AimParams::default().with_depth(0.5, 0.0),
        );
        assert!((aim.target_depth - depth_before).abs() < 1e-5);
        // A tiny target depth is clamped, the centre still holds.
        let aim = aim_offset_to_center(
            &cam,
            &rig,
            &mount,
            &EmptyBones,
            &addon,
            &AimParams::default().with_depth(0.0, 1.0),
        );
        assert!(aim.target_depth >= MIN_DEPTH);
        assert!(aim.applied_ndc.length() < 1e-6);
    }

    #[test]
    fn blend_scales_offset_and_rotation() {
        let cam = camera();
        let rig = ViewModelRig::new(Mat4::from_translation(Vec3::new(0.1, 0.05, -0.3)))
            .with_correction(Vec3::new(0.01, -0.02, 0.0), Vec3::new(0.05, -0.03, 0.02));
        let mount = ScopeMount::new().with_aim_z_rot(0.1);
        let addon = addon_with_scope(Vec3::new(0.02, 0.01, 0.0));
        let full = aim_offset_to_center(&cam, &rig, &mount, &EmptyBones, &addon, &AimParams::default());
        let zero = aim_offset_to_center(
            &cam,
            &rig,
            &mount,
            &EmptyBones,
            &addon,
            &AimParams::default().with_blend(0.0),
        );
        assert_eq!(zero.offset, Vec3::ZERO);
        assert_eq!(zero.rot, Vec3::ZERO);
        assert_eq!(zero.ndc, zero.applied_ndc);
        let half = aim_offset_to_center(
            &cam,
            &rig,
            &mount,
            &EmptyBones,
            &addon,
            &AimParams::default().with_blend(0.5),
        );
        assert!((half.offset - full.offset * 0.5).length() < 1e-6);
        assert!((half.rot - full.rot * 0.5).length() < 1e-6);
        // Half way the NDC magnitude is roughly half of the un-blended one.
        assert!(half.applied_ndc.length() < full.ndc.length());
        // Blend is clamped.
        let over = aim_offset_to_center(
            &cam,
            &rig,
            &mount,
            &EmptyBones,
            &addon,
            &AimParams::default().with_blend(2.0),
        );
        assert_eq!(over.offset, full.offset);
    }
}
