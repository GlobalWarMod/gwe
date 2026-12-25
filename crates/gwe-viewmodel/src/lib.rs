//! `gwe-viewmodel` — HUD weapon viewmodel rig and the deterministic
//! `aim_offset_to_center` solver (plan 47, direction A).
//!
//! The crate is pure math: it never touches the renderer, the window or the app.
//! It answers one question for the HUD weapon: **where do I have to move/rotate
//! the rig in aim mode so that the scope bone (`wpn_scope` / `wpn_scope_2` / the
//! laser `dot` bone) projects exactly to the centre of the screen (NDC ≈ 0,0)?**
//!
//! Conventions (all column-vector `glam`, right-handed):
//!
//! * Camera-local frame: `+X` right, `+Y` up, `-Z` forward (view direction).
//!   [`HudCamera::world`] maps camera-local points to world, `view = world.inverse()`.
//! * NDC: `x = (x_view * f / aspect) / -z_view`, `y = (y_view * f) / -z_view`,
//!   `f = 1 / tan(fov_y / 2)` — the same x/y mapping as
//!   `glam::camera::rh::proj::opengl::perspective` (only the depth range differs,
//!   the solver does not use clip z).
//! * "cam_base space" — the frame the aim offset is expressed in: the camera-local
//!   frame, optionally pre-rotated by the aim rotation `R` (`cam_base_rot = R`),
//!   exactly like X-Ray's `cam_base_transform = hud_cam * rotation_matrix`.
//! * HPB angles (`correct_rot`, `base_rot`, `rot`) follow X-Ray `Fmatrix::setHPB`
//!   as used by `gwe-anim` (`bind_local_from_ik`): bank `b` is a rotation about
//!   `Z` by `-b`, heading `h` about `Y` by `-h`, pitch `p` about `X` by `-p`
//!   ([`hpb_to_quat`] / [`hpb_to_mat4`]).
//!
//! The chain solved for one aim bone (X-Ray `get_aim_offset_to_center` analogue,
//! re-derived from scratch):
//!
//! ```text
//! p_world = item_root                     (HUD weapon model root, camera/world space)
//!         * T(correct_offset) * R(correct_rot)   (rig-local corrective pose)
//!         * [R(aim_z_rot + roll)]                (aim rotation, rig-local; RotationMode::Exact only)
//!         * [weapon parent bone]                 (optional bone of the weapon model, e.g. slot_1)
//!         * addon_item_pos                       (addon model transform in the parent space)
//!         * scope_bone                           (global bone matrix of wpn_scope on the addon model)
//!         * (0,0,0)
//! ```
//!
//! The exact centre condition is `project(cam * p_world') == (0, 0)`, where
//! `p_world' = p_world + cam_base_rot_world * offset`. The solver picks the
//! target depth `d = lerp(depth, target_depth, depth_scale)` along the camera
//! axis (no hard-coded `0.2 * coff`), so the result is exact in x/y for every
//! `depth_scale` and the depth of the weapon stays tunable.
//!
//! ```no_run
//! use gwe_viewmodel::*;
//! # fn demo(camera: &HudCamera, rig: &ViewModelRig, mount: &ScopeMount,
//! #         weapon_bones: &BoneTable, addon_bones: &BoneTable) {
//! let params = AimParams::default();
//! let aim = aim_offset_to_center(camera, rig, mount, weapon_bones, addon_bones, &params);
//! if aim.is_solved() {
//!     // aim.offset — rig root translation in cam_base space, aim.rot — HPB radians
//!     debug_assert!(aim.applied_ndc.length() <= 1e-4);
//! }
//! # }
//! ```
//!
//! Zero allocations on the hot path: [`BoneTable`] lookups are linear scans over
//! pre-lowercased names, [`aim_offset_to_center`] only touches `f32`/`Mat4`.

#![forbid(unsafe_code)]

pub mod bones;
pub mod cache;
pub mod camera;
pub mod rig;
pub mod solver;

pub use bones::{BoneTable, BoneTransforms, EmptyBones};
pub use cache::{smoothstep, AimBlend, AimCache, AimKey, CacheStats};
pub use camera::{HudCamera, MIN_DEPTH};
pub use rig::{
    aim_bone_world, hpb_to_mat4, hpb_to_quat, AimSlot, BoneWorld, ScopeMount, ViewModelRig,
};
pub use solver::{
    aim_offset_to_center, applied_item_root, project_after_offset, AimOffset, AimParams, AimStatus,
    LaserTrim, RotationMode, DEFAULT_DEPTH_SCALE, DEFAULT_TARGET_DEPTH,
};
