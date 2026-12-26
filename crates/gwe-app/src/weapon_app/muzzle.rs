//! Muzzle placement for the weapon FX (`--weapon`): the HUD viewmodel
//! `muzzle` bone when the model has one (GW HUD OGFs expose the bare `muzzle`
//! bone), else a camera-local offset in front of / below the eye.

use glam::Vec3;

use crate::viewmodel_app::ViewModelApp;

/// Skeleton bones tried for the muzzle, in order (case-insensitive lookup in
/// `ViewModelApp::bone_world`).
pub const MUZZLE_BONES: &[&str] = &["muzzle", "wpn_muzzle"];

/// Camera-local fallback muzzle offset forward of the eye (metres).
pub const FALLBACK_FORWARD: f32 = 0.45;
/// Camera-local fallback muzzle offset to the right of the eye (metres).
pub const FALLBACK_RIGHT: f32 = 0.12;
/// Camera-local fallback muzzle offset below the eye (metres).
pub const FALLBACK_DOWN: f32 = 0.12;

/// World-space muzzle position from the HUD viewmodel's current-pose bone
/// (first matching name in [`MUZZLE_BONES`]); `None` when the model is not
/// drawn / has no muzzle bone / the point is not finite.
pub fn muzzle_from_viewmodel(vm: &ViewModelApp) -> Option<[f32; 3]> {
    for bone in MUZZLE_BONES {
        if let Some(m) = vm.bone_world(bone) {
            let p = m.transform_point3(Vec3::ZERO);
            if p.is_finite() {
                return Some(p.to_array());
            }
        }
    }
    None
}

/// Camera-offset muzzle fallback for `origin` (shot eye) and `direction`
/// (normalised or not): `origin + forward * FALLBACK_FORWARD + right *
/// FALLBACK_RIGHT - up * FALLBACK_DOWN`; non-finite / zero direction returns
/// `origin`.
pub fn camera_muzzle_fallback(origin: [f32; 3], direction: [f32; 3]) -> [f32; 3] {
    let eye = Vec3::from_array(origin);
    let dir = Vec3::from_array(direction);
    if !eye.is_finite() || !dir.is_finite() || dir.length_squared() < 1.0e-12 {
        return origin;
    }
    let forward = dir.normalize();
    let up_ref = Vec3::Y;
    let right = forward.cross(up_ref).normalize_or_zero();
    let up = right.cross(forward).normalize_or_zero();
    let pos = eye
        + forward * FALLBACK_FORWARD
        + right * FALLBACK_RIGHT
        - up * FALLBACK_DOWN;
    if pos.is_finite() {
        pos.to_array()
    } else {
        origin
    }
}
