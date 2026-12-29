//! Muzzle placement for the weapon FX (`--weapon`): the HUD viewmodel
//! `muzzle` bone when the model has one (GW HUD OGFs expose the bare `muzzle`
//! bone), else a camera-local offset in front of / below the eye.

use glam::Vec3;
use gwe_physics::{PhysicsWorld, Vec3 as PVec3};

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

/// Keep confirmed shot effects on the eye side of cover. A low parapet
/// can block the path to the offset muzzle even when the shot clears it.
/// Conversely, a door edge may catch the shot but miss the muzzle ray.
/// Limiting the latter by the confirmed range prevents a backward tracer.
pub(super) fn clip_to_cover(
    physics: &dyn PhysicsWorld,
    origin: [f32; 3],
    muzzle: [f32; 3],
    contact: Option<[f32; 3]>,
) -> [f32; 3] {
    const CLEARANCE: f32 = 0.01;
    let eye = Vec3::from_array(origin);
    let offset = Vec3::from_array(muzzle) - eye;
    let length = offset.length();
    if !length.is_finite() || length <= 1e-5 {
        return origin;
    }
    let direction = offset / length;
    let mut limit = contact.map_or(f32::INFINITY, |p| eye.distance(Vec3::from_array(p)));
    let hit = physics.cast_ray_world(
        PVec3::from_array(origin),
        PVec3::from_array(direction.to_array()),
        (length + CLEARANCE).min(limit),
    );
    if hit.hit {
        limit = limit.min(hit.distance);
    }
    let available = (limit - CLEARANCE).max(0.0);
    if available < length {
        (eye + direction * available).to_array()
    } else {
        muzzle
    }
}

/// A low wall just beyond the barrel can block the cosmetic segment
/// even though the authoritative eye ray passed above it. In that case
/// start the tracer on the confirmed path at the barrel's forward depth.
/// Keep the flash and sound on the gun. Only query confirmed tracers.
pub(super) fn tracer_start(
    physics: &dyn PhysicsWorld,
    origin: [f32; 3],
    muzzle: [f32; 3],
    contact: [f32; 3],
) -> [f32; 3] {
    let eye = Vec3::from_array(origin);
    let barrel = Vec3::from_array(muzzle);
    let end = Vec3::from_array(contact);
    let axis = (end - eye).normalize_or_zero();
    let depth = (barrel - eye).dot(axis);
    if depth <= 0.0 {
        return origin;
    }
    let aligned = eye + axis * depth;
    let segment = end - barrel;
    let length = segment.length();
    // Exclude the intended impact and avoid a second query on-axis.
    if length <= 0.001 || aligned.distance_squared(barrel) <= 1e-8 {
        return muzzle;
    }
    let hit = physics.cast_ray_world(
        PVec3::from_array(muzzle),
        PVec3::from_array((segment / length).to_array()),
        length - 0.001,
    );
    if hit.hit { aligned.to_array() } else { muzzle }
}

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
