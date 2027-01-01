//! HUD weapon viewmodel and aim auto-centring for the app (plan 48, wave 2B;
//! requirements plan 46 §3.5 / plan 47).
//!
//! The viewmodel is a regular skinned HUD weapon OGF drawn through the
//! renderer's `HudLayer::Weapon` slot ([`gwe_render::Renderer::set_hud_skinned_mesh`]
//! / [`set_hud_skinned_instance`](gwe_render::Renderer::set_hud_skinned_instance)):
//! the existing `skinned.wgsl` pipeline with the world's lighting, CSM
//! shadows, ambient/weather uniforms and fog — no second shader, shadow map or
//! pass. The weapon is placed in **world space at the player camera** (a
//! camera-local rig transform `camera_world * rig_local`), so it moves with
//! the camera like a first-person weapon.
//!
//! # Aim auto-centring
//!
//! In aim mode (`--viewmodel-aim`, or the `Aim` action / RMB in `--play`) the
//! rest-pose bone `wpn_scope` of the model is moved exactly to the screen
//! centre (NDC `(0, 0)`) with [`gwe_viewmodel::aim_offset_to_center`]:
//!
//! * `ViewModelRig` (item root + optional corrective pose), `ScopeMount`
//!   (`wpn_scope`, identity addon transform — monolithic HUD model) and
//!   `HudCamera` (built from the Primary render camera: view, FOV, aspect);
//! * the solver always works from the **current pose** bone matrices
//!   ([`ViewModelModel::bones`], rebuilt by [`ViewModelApp::set_pose`] /
//!   [`ViewModelApp::reset_pose`] from the live skeleton pose — no hidden
//!   duplicate HUD models and no stored idle/rest offset constant): a pose
//!   update bumps the pose revision, which is part of the cache key, so the
//!   offset is re-solved automatically when the pose (or camera) changes;
//! * the solved cam-base offset is applied to the HUD layer's model transform
//!   through [`gwe_viewmodel::applied_item_root`] (`offset_world_delta` in
//!   world space);
//! * the result is memoised in [`gwe_viewmodel::AimCache`] keyed by
//!   [`gwe_viewmodel::AimKey`] (pose revision, mount revision, camera pose,
//!   FOV, aspect, solver parameters, blend);
//! * without aim (and after the hip↔aim blend reached zero) the solver, the
//!   camera inverse and the cache key are skipped completely: the frame costs
//!   one matrix multiply (hip transform) — no allocations, no calculations.
//!
//! A model without a `wpn_scope` bone (or any other unsolved status) stays at
//! the hip transform and logs the fallback once.
//!
//! # Zero cost when disabled
//!
//! Without `--viewmodel` [`ViewModelApp::from_cli`] returns `None` before any
//! asset access; `main.rs` then never calls `set_hud_skinned_mesh` /
//! `set_hud_skinned_instance`, the `HudLayer::Weapon` slot stays empty and the
//! frame is bit-identical to a build without the feature (0 draw calls, no
//! uniform writes — see `hud_skinned.rs`).
//!
//! # Laser sight (ЛЦУ, `--laser`)
//!
//! [`ViewModelApp::update_laser`] implements the app side of
//! `docs/viewmodel.md` §9.1 (plan 48 §4.1): the ray goes from the camera
//! through the world position of the `dot` bone of the **current pose**
//! ([`ViewModelApp::bone_world`]), the physics query excludes the player's own
//! capsule, and the hit (biased [`laser::HIT_BIAS_M`] toward the camera) is
//! passed to [`gwe_render::Renderer::set_laser_dot`] — an additive emissive
//! billboard in the Primary view. The laser can supply an aim target only
//! on models without a primary sight. The mesh of
//! the dot itself (geometry skinned to the `dot` bone) is stripped from the
//! uploaded mesh once at load ([`laser::strip_bone_triangles`]).
//!
//! Without `--laser` no laser state exists: no ray is cast and no
//! `set_laser_dot` / `clear_laser_dot` call is made (zero cost).
//!
//! # Left hand / offhand and HUD profiles (plan 48, wave 2C-2)
//!
//! [`OffhandApp`] draws a second independent HUD model (left hand / second
//! item / detector) through `HudLayer::Offhand` with the same
//! [`ViewModelModel`] loader and the existing skinned pipeline; it has no aim
//! solver and no laser (it follows the camera and its rest pose). The HUD
//! profiles of `gwe-items::hud` are resolved once by [`HudProfiles`] and turn
//! `hands_attach` / `item_attach` / `hud_fov` into the camera-local rig
//! transform of each slot ([`profile::rig_local_for_slot`]); without profile
//! flags the built-in [`hud_rig_local`] / [`hud_rig_local_left`] constants are
//! used unchanged.
//!
//! # Limits
//!
//! One instance per slot (`HudLayer::Weapon`, `HudLayer::Offhand`), no
//! hand/reload animations yet (the pose is the rest pose until
//! [`ViewModelApp::set_pose`] is fed an animated pose), no alpha-tested skins
//! (opaque skinned pipeline), no anchor-bone kinematics and no reload / combat
//! logic for the second hand (H2 hook only). Laser: one ray and one dot per
//! frame, no beam ribbon, no dynamic light, monolithic HUD model (separate
//! addon models are not merged yet).

pub mod cli;
pub mod laser;
pub mod model;
pub mod offhand;
pub mod profile;
mod hands;
mod eye_relief;
mod parts;
mod lens;
mod optic;
pub(crate) mod near_wall;
pub(crate) use hands::GripMovement;
#[cfg(test)]
mod tests;

pub use cli::validate_model_path;
pub use cli::resolve_hud_selection;
pub(crate) use cli::actor_hud_section;
pub use laser::{parse_color_hex, parse_range, LaserWorld};
pub use model::ViewModelModel;
pub use offhand::OffhandApp;
pub(crate) use offhand::OffhandPlacement;
#[cfg(test)]
pub use offhand::{classify_offhand, OffhandKind};
pub use profile::{validate_section_name, HudProfileRequest, HudProfiles};
pub(crate) use profile::widescreen_hud;
#[cfg(test)]
pub use model::SCOPE_BONE;

use glam::{Mat4, Vec2, Vec3};
use gwe_anim::LocalPose;
use gwe_items::hud::LaserConfig;
use laser::{LaserSolve, LaserState, LaserStats, LaserStatus};
use gwe_render::{
    Camera, HudLayer, Renderer, RenderView, SkinnedInstance, ViewId,
};
use gwe_viewmodel::{
    aim_offset_to_center, applied_item_root, hpb_to_quat, AimBlend, AimCache, AimKey, AimOffset,
    AimParams, AimSlot, AimStatus, EmptyBones, HudCamera, ScopeMount, ViewModelRig,
};

/// Camera-local translation of the HUD weapon rig in metres (camera frame:
/// `+X` right, `+Y` up, `-Z` forward): right of and below the eye, in front of
/// it. Tuned for `wpn_ak74u_isg_aimpoint_hud.ogf` / `wpn_9a91.ogf` on 16:9 so
/// the weapon sits in the lower-right corner and never covers the screen.
pub const RIG_OFFSET: Vec3 = Vec3::new(0.14, -0.14, -0.42);

/// Camera-local rig rotation in HPB degrees (see [`gwe_viewmodel::hpb_to_quat`]:
/// `x` = heading about `Y`, `y` = pitch about `X`, `z` = bank about `Z`):
/// A half turn points the HUD's forward axis (`+Z`) down camera `-Z`.
/// The asset basis conversion preserves the native left and right sides.
pub const RIG_ROTATION_HPB_DEG: Vec3 = Vec3::new(180.0, 0.0, 0.0);

/// Linear albedo tint of the viewmodel instance (neutral: the model's own
/// texture colours show unchanged).
pub const VIEWMODEL_TINT: [f32; 4] = [1.0, 1.0, 1.0, 1.0];

/// Camera-local translation of the left hand / offhand HUD rig in metres
/// (camera frame: `+X` right, `+Y` up, `-Z` forward): the mirror of
/// [`RIG_OFFSET`] on the left side, slightly lower and a bit closer to the
/// eye so it sits in the lower-left corner on 16:9 and never covers the right
/// weapon. Tuned for `wpn_9a91.ogf` / detector HUD models; a resolved left
/// HUD profile adds its own measures on top (see [`profile`]).
pub const RIG_OFFSET_LEFT: Vec3 = Vec3::new(-0.22, -0.28, -0.42);

/// Camera-local rotation of the left hand / offhand rig in HPB degrees (see
/// [`hpb_to_quat`]): the same half turn of heading as [`RIG_ROTATION_HPB_DEG`]
/// so the left model points down the view with `+Y` up.
pub const RIG_ROTATION_HPB_DEG_LEFT: Vec3 = Vec3::new(180.0, 0.0, 0.0);

/// Camera-local placement of the HUD weapon rig (`item_root` relative to the
/// camera world transform).
pub fn hud_rig_local() -> Mat4 {
    let rot = hpb_to_quat(RIG_ROTATION_HPB_DEG.map(f32::to_radians));
    Mat4::from_rotation_translation(rot, RIG_OFFSET)
}

/// Camera-local placement of the left hand / offhand HUD rig (the
/// profile-less fallback of `HudLayer::Offhand`).
    #[allow(dead_code)]
pub fn hud_rig_local_left() -> Mat4 {
    let rot = hpb_to_quat(RIG_ROTATION_HPB_DEG_LEFT.map(f32::to_radians));
    Mat4::from_rotation_translation(rot, RIG_OFFSET_LEFT)
}

/// World transform of a render camera (`camera-local → world`, camera-local
/// `+X` right / `+Y` up / `-Z` forward), the inverse of
/// `glam::camera::rh::view::look_at_mat4(cam.position, cam.target, cam.up)`.
///
/// Degenerate cameras (target == position or `up` parallel to the view
/// direction) fall back to a translation-only transform — never `NaN`.
pub fn camera_world(cam: &Camera) -> Mat4 {
    let f = cam.target - cam.position;
    let flen = f.length();
    let up = if cam.up.length_squared() > 1e-12 && cam.up.is_finite() {
        cam.up.normalize()
    } else {
        Vec3::Y
    };
    if !(flen.is_finite() && flen > 1e-6) {
        return Mat4::from_translation(cam.position);
    }
    let f = f / flen;
    let right = f.cross(up);
    let rlen = right.length();
    if !(rlen.is_finite() && rlen > 1e-6) {
        return Mat4::from_translation(cam.position);
    }
    let right = right / rlen;
    let up2 = right.cross(f);
    Mat4::from_cols(
        right.extend(0.0),
        up2.extend(0.0),
        (-f).extend(0.0),
        cam.position.extend(1.0),
    )
}

/// Primary render camera of the view list (`ViewId::PRIMARY`, else the first
/// view); `None` when there are no views.
pub fn primary_camera(views: &[RenderView]) -> Option<Camera> {
    views
        .iter()
        .find(|v| v.id == ViewId::PRIMARY)
        .or_else(|| views.first())
        .map(|v| v.camera)
}

/// Snapshot of the viewmodel state (tests, logs and the statistics overlay).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ViewModelStats {
    /// The model is drawn (`false` after `set_visible(false)` / `hide`).
    pub visible: bool,
    /// `--viewmodel-aim`: aiming is forced regardless of the input action.
    pub forced_aim: bool,
    /// The model has the `wpn_scope` aim bone.
    pub has_scope_bone: bool,
    /// Palette size (skeleton bones).
    pub bones: usize,
    /// `true` while the hip↔aim blend is active (aiming or blending out).
    pub aiming: bool,
    /// Solver runs (cache misses).
    pub aim_solves: u64,
    /// Cached solver results returned.
    pub aim_hits: u64,
    /// Current pose revision (bumped by every [`ViewModelApp::set_pose`] /
    /// [`ViewModelApp::reset_pose`]; part of the aim cache key).
    pub pose_rev: u64,
    /// Status of the last solve (`Inactive` before the first aim frame).
    pub last_status: AimStatus,
    /// NDC of the aim bone after the last offset (≈ `(0, 0)` when solved).
    pub last_applied_ndc: Vec2,
    /// Cam-base offset of the last solve, metres.
    pub last_offset: Vec3,
    /// Frames rendered with the viewmodel enabled.
    pub frames: u64,
    /// Frames that ran the aim solve / blend.
    pub aim_frames: u64,
    /// `--laser`: the laser sight is enabled.
    pub laser: bool,
    /// Laser status of the last frame (`Disabled` without `--laser`).
    pub laser_status: LaserStatus,
    /// Laser physics rays cast.
    pub laser_rays: u64,
    /// Laser rays that hit an obstacle within range.
    pub laser_hits: u64,
}

/// The HUD weapon viewmodel: loaded model, rig, aim solver cache and the
/// per-frame upload into `HudLayer::Weapon`.
pub struct ViewModelApp {
    model: ViewModelModel,
    hands: Option<hands::HandsGrip>,
    parts: Option<parts::WeaponParts>,
    near_wall: Option<near_wall::Pose>,
    optic: Option<optic::Optic>,
    /// Rig without the per-frame `item_root` (corrective pose / parent bone).
    rig: ViewModelRig,
    mount: ScopeMount,
    forced_aim: bool,
    visible: bool,
    aim_blend: AimBlend,
    aim_cache: AimCache,
    last_aim: AimOffset,
    last_status: Option<AimStatus>,
    /// Revision of the current pose (bone matrices / palette); every
    /// [`ViewModelApp::set_pose`] bumps it so the aim cache key changes.
    pose_rev: u64,
    mount_rev: u64,
    frames: u64,
    aim_frames: u64,
    upload_error_logged: bool,
    /// Laser sight state (`--laser`); `None` = disabled (zero cost: no ray,
    /// no `set_laser_dot` / `clear_laser_dot` call).
    laser: Option<LaserState>,
    laser_generation: u64,
    laser_mount: Option<Box<optic::MountedSight>>,
    /// Applied HUD model transform (`applied` item_root) of the last
    /// [`ViewModelApp::update`] frame — the frame the laser bone is read in.
    last_applied: Option<Mat4>,
    laser_zero: bool,
    /// Camera-local rig transform of the weapon slot: [`hud_rig_local`] by
    /// default, replaced by the resolved right HUD profile when `--hud-suit` /
    /// `--hud-item` are given (plan 48, wave 2C-2).
    rig_local: Mat4,
}

impl ViewModelApp {
    pub(crate) fn aim_active(&self) -> bool {
        self.aim_blend.is_active()
    }

    pub(crate) fn suppresses_fire_camera(&self) -> bool {
        self.visible && (self.aim_active() || self.laser_enabled()
            || self.near_wall.as_ref().is_some_and(near_wall::Pose::raised))
    }

    /// `--viewmodel` / `--viewmodel-aim` entry point: `None` (zero work, no
    /// asset access) when the flag is absent, otherwise the loaded viewmodel.
    /// A load failure is a plain `Err` message (the caller logs it and keeps
    /// running without the viewmodel — never a panic). No laser.
    #[allow(dead_code)]
    pub fn from_cli(
        root_path: &str,
        model: Option<&str>,
        forced_aim: bool,
    ) -> Result<Option<Self>, String> {
        Self::from_cli_with_laser(root_path, model, forced_aim, None)
    }

    /// `--viewmodel` / `--viewmodel-aim` / `--laser` entry point: `laser`
    /// enables the laser sight (its `dot_bone` mesh is stripped at load, the
    /// per-frame ray + glow runs in [`ViewModelApp::update_laser`]); `None` =
    /// laser off (the model loads unchanged, zero cost).
    pub fn from_cli_with_laser(
        root_path: &str,
        model: Option<&str>,
        forced_aim: bool,
        laser: Option<LaserConfig>,
    ) -> Result<Option<Self>, String> {
        let Some(rel) = model else {
            return Ok(None);
        };
        Self::load_with_laser(root_path, rel, forced_aim, laser).map(Some)
    }

    /// Loads the HUD model from `root_path` (`rel_path` is validated, relative
    /// to `gamedata/meshes`) and builds the rig + aim mount (no laser).
    #[allow(dead_code)]
    pub fn load(root_path: &str, rel_path: &str, forced_aim: bool) -> Result<Self, String> {
        Self::load_with_laser(root_path, rel_path, forced_aim, None)
    }

    /// Loads the HUD model and optionally enables the laser sight (`--laser`):
    /// the triangles skinned to `laser.dot_bone` are removed from the uploaded
    /// mesh once here, the per-frame ray/glow is [`ViewModelApp::update_laser`].
    pub fn load_with_laser(
        root_path: &str,
        rel_path: &str,
        forced_aim: bool,
        laser: Option<LaserConfig>,
    ) -> Result<Self, String> {
        let model = ViewModelModel::load_with_laser_bone(
            root_path,
            rel_path,
            laser.as_ref().map(|l| l.dot_bone.as_str()),
        )?;
        let mut app = Self::from_model(model, forced_aim);
        app.laser = laser.map(LaserState::new);
        Ok(app)
    }

    /// Builds the app around an already loaded model (no GPU needed; the mesh
    /// is uploaded later by [`ViewModelApp::attach`]).
    pub fn from_model(model: ViewModelModel, forced_aim: bool) -> Self {
        let aim_blend = AimBlend::new(AimBlend::DEFAULT_AIM_SPEED);
        Self {
            model,
            hands: None,
            parts: None,
            near_wall: None,
            optic: None,
            rig: ViewModelRig::new(Mat4::IDENTITY),
            // Monolithic HUD model: the `wpn_scope` bone lives on the weapon
            // model itself (no separate addon model, no parent bone).
            mount: ScopeMount::new(),
            forced_aim,
            visible: true,
            aim_blend,
            aim_cache: AimCache::new(),
            last_aim: AimOffset::inactive(),
            last_status: None,
            pose_rev: 1,
            mount_rev: 1,
            frames: 0,
            aim_frames: 0,
            upload_error_logged: false,
            laser: None,
            laser_generation: laser::next_generation(),
            laser_mount: None,
            last_applied: None,
            laser_zero: false,
            rig_local: hud_rig_local(),
        }
    }

    /// Load report lines (printed once at start-up).
    pub fn report_lines(&self) -> &[String] {
        &self.model.report
    }

    /// Normalised model path (relative to `gamedata/meshes`).
    pub fn model_path(&self) -> &str {
        &self.model.path
    }

    pub(crate) fn configure_grip(&mut self, root: &str, profile: &profile::GripProfile) {
        if !self.model.path.eq_ignore_ascii_case(&profile.weapon_visual) {
            return;
        }
        match hands::HandsGrip::load(root, profile) {
            Ok(mut grip) => {
                grip.locate_stock(&self.model);
                let laser_bone = self.laser.as_ref().map(|laser| laser.config.dot_bone.as_str());
                self.parts = parts::WeaponParts::load(root, &self.model, profile, laser_bone);
                self.hands = Some(grip);
            }
            Err(error) => log::warn!("hands grip unavailable: {error}"),
        }
    }

    pub(crate) fn configure_left_grip(&mut self, root: &str, profile: &profile::GripProfile) {
        if let Some(hands) = &mut self.hands {
            match hands.configure_left(root, profile) {
                Ok(()) => log::info!("offhand: attached '{}' to the shared hands rig", profile.weapon_visual),
                Err(error) => log::warn!("offhand grip unavailable: {error}"),
            }
        }
    }

    pub(crate) fn offhand_placement(&self) -> OffhandPlacement {
        match self.hands.as_ref().filter(|hands| hands.has_left_grip()) {
            Some(hands) => OffhandPlacement::Attached(
                self.last_applied.and_then(|model| hands.left_item_world(model)),
            ),
            None => OffhandPlacement::Independent,
        }
    }

    pub(crate) fn enable_near_wall_pose(&mut self, profiled: bool) {
        let mut pose = near_wall::Pose::new(profiled, self.model.mesh.aabb());
        pose.set_barrel(self.rig_local, self.muzzle_local());
        self.near_wall = Some(pose);
    }

    /// Uploads the skinned mesh + texture into `HudLayer::Weapon` (once per
    /// renderer / model change). Nothing is drawn until the first
    /// [`ViewModelApp::update`] supplies the instance transform and palette.
    pub fn attach(&mut self, renderer: &mut Renderer) -> Result<(), String> {
        let _z = gwe_profiler::zone!("viewmodel/attach");
        self.laser_generation = laser::next_generation();
        if let Some(pose) = self.near_wall.as_mut() {
            pose.reset();
        }
        let stats = renderer
            .set_hud_skinned_mesh(HudLayer::Weapon, &self.model.mesh, &self.model.texture)
            .map_err(|e| format!("hud weapon mesh upload: {e}"))?;
        log::info!(
            "viewmodel: '{}' uploaded to HudLayer::Weapon: {} vertices, {} triangles, {} bones, texture {}x{} ({})",
            self.model.path,
            stats.vertices,
            stats.triangles,
            stats.bones,
            stats.texture_width,
            stats.texture_height,
            self.model.texture_note
        );
        if let Some(hands) = &mut self.hands {
            hands.attach(renderer);
        }
        renderer.show_optic(false);
        renderer.clear_hud_weapon_laser();
        if let Some(module) = &self.laser_mount {
            if let Err(e) = renderer.set_hud_weapon_laser(
                &module.model.mesh, &module.model.texture, module.local,
            ) {
                log::warn!("laser module upload failed: {e}");
                self.laser_mount = None;
            }
        }
        if let Some(optic) = &self.optic {
            if let Err(e) = optic.attach(renderer, &self.model) {
                log::warn!("optic: {e}, using normal ADS");
                self.optic = None;
                self.mount = ScopeMount::new();
            } else if let Some((_, local)) = optic.sight() {
                self.mount.addon_item_pos = local;
            }
            self.mount_rev = self.mount_rev.wrapping_add(1);
        }
        Ok(())
    }

    /// Shows / hides the viewmodel. Hidden: the next [`ViewModelApp::update`]
    /// clears the instance (`clear_hud_skinned_instance`, the mesh stays
    /// uploaded) — 0 draw calls, no uniform writes.
    #[allow(dead_code)]
    pub fn set_visible(&mut self, visible: bool) {
        if self.visible != visible {
            self.laser_generation = laser::next_generation();
        }
        self.visible = visible;
    }

    /// `true` while the viewmodel is drawn.
    #[allow(dead_code)]
    pub fn is_visible(&self) -> bool {
        self.visible
    }

    /// Hides the viewmodel and clears its instance right away.
    #[allow(dead_code)]
    pub fn hide(&mut self, renderer: &mut Renderer) {
        self.visible = false;
        self.last_applied = None;
        renderer.clear_hud_skinned_instance(HudLayer::Weapon);
        renderer.clear_hud_skinned_instance(HudLayer::Hands);
    }

    /// Drops the uploaded mesh/texture of the slot (the app keeps its CPU data
    /// and can [`ViewModelApp::attach`] again).
    #[allow(dead_code)]
    pub fn detach(&mut self, renderer: &mut Renderer) {
        self.last_applied = None;
        renderer.clear_hud_skinned(HudLayer::Weapon);
        renderer.clear_hud_skinned(HudLayer::Hands);
    }

    /// State snapshot (tests, logs, statistics).
    pub fn stats(&self) -> ViewModelStats {
        let cache = self.aim_cache.stats();
        let laser = self.laser.as_ref().map(|l| l.stats);
        ViewModelStats {
            visible: self.visible,
            forced_aim: self.forced_aim,
            has_scope_bone: self.model.has_scope_bone,
            bones: self.model.palette.len(),
            aiming: self.aim_blend.is_active(),
            aim_solves: cache.solves,
            aim_hits: cache.hits,
            pose_rev: self.pose_rev,
            last_status: self.last_aim.status,
            last_applied_ndc: self.last_aim.applied_ndc,
            last_offset: self.last_aim.offset,
            frames: self.frames,
            aim_frames: self.aim_frames,
            laser: laser.map_or(false, |l| l.enabled),
            laser_status: laser.map_or(LaserStatus::Disabled, |l| l.status),
            laser_rays: laser.map_or(0, |l| l.rays),
            laser_hits: laser.map_or(0, |l| l.hits),
        }
    }

    /// Updates the current pose of the viewmodel skeleton (rest pose, idle,
    /// reload, ... — any `gwe-anim` `LocalPose`).
    ///
    /// Recomputes the model-space bone matrices ([`ViewModelModel::bones`])
    /// and the skinning palette ([`ViewModelModel::palette`]) from the pose
    /// and bumps the pose revision, which invalidates the aim cache key: the
    /// next aim frame re-solves the offset from the new pose's bone matrices
    /// (the logic is pose-agnostic — no hidden duplicate models, no stored
    /// idle offset). The uploaded `HudLayer::Weapon` instance uses the new
    /// palette on the next [`ViewModelApp::update`].
    pub fn set_pose(&mut self, pose: &LocalPose) -> Result<(), String> {
        self.model.apply_pose(pose)?;
        self.pose_rev = self.pose_rev.wrapping_add(1);
        self.laser_generation = laser::next_generation();
        self.aim_cache.invalidate();
        Ok(())
    }

    /// Restores the skeleton rest pose (bind pose of the model).
    pub fn reset_pose(&mut self) {
        let pose = LocalPose::bind(&self.model.skeleton);
        if let Err(e) = self.set_pose(&pose) {
            log::warn!("viewmodel: reset_pose failed: {e}");
        }
    }

    /// Rest-pose pose of the model skeleton (starting point for animations).
    pub fn bind_pose(&self) -> LocalPose {
        LocalPose::bind(&self.model.skeleton)
    }

    /// Model skeleton (bone names / hierarchy for building poses).
    pub fn skeleton(&self) -> &gwe_anim::Skeleton {
        &self.model.skeleton
    }

    /// Solves the aim offset for the HUD rig at `item_root` (world transform)
    /// with the given hip↔aim blend weight; returns `(aim, applied item_root)`.
    ///
    /// Uses the [`AimCache`]: a hit skips the solver completely. On an unsolved
    /// status (missing bone / behind camera / invalid camera) the model keeps
    /// the un-offset `item_root`.
    ///
    /// The primary sight stays selected with or without a laser. A laser
    /// bone is a fallback for diagnostic models without a primary sight.
    fn solve_aim(&mut self, cam: &HudCamera, item_root: Mat4, blend: f32) -> (AimOffset, Mat4) {
        self.rig.item_root = item_root;
        let sight = self.optic.as_ref().and_then(optic::Optic::sight);
        let slot = match self.laser.as_ref() {
            Some(laser) if !self.laser_zero && sight.is_none() && !self.model.has_scope_bone
                && self.model.bones.get(&laser.config.dot_bone).is_some() => AimSlot::Laser,
            _ => AimSlot::Primary,
        };
        let params = AimParams {
            blend,
            ..AimParams::for_mount(&self.mount).with_slot(slot)
        };
        let key = AimKey::new(self.pose_rev, self.mount_rev, 0, cam, &params);
        let bones = sight.map_or(&self.model.bones, |(model, _)| &model.bones);
        let rig = &self.rig;
        let mount = &self.mount;
        let aim = *self.aim_cache.get_or_solve(key, || {
            aim_offset_to_center(cam, rig, mount, &EmptyBones, bones, &params)
        });
        let applied = if aim.is_solved() {
            applied_item_root(cam, rig, mount, params.rotation_mode, aim.offset)
        } else {
            item_root
        };
        self.last_aim = aim;
        (aim, applied)
    }

    /// Logs aim status transitions once (solved: info with the NDC residual;
    /// fallback: warning that the model stays at the hip transform).
    fn log_aim_status(&mut self, aim: AimOffset) {
        if self.last_status == Some(aim.status) {
            return;
        }
        self.last_status = Some(aim.status);
        match aim.status {
            AimStatus::Solved | AimStatus::Manual => log::info!(
                "viewmodel aim: {} — ndc ({:+.4}, {:+.4}) -> ({:+.1e}, {:+.1e}), offset ({:+.4}, {:+.4}, {:+.4}) m, target depth {:.3} m, parent bone found {}",
                aim.status.as_str(),
                aim.ndc.x,
                aim.ndc.y,
                aim.applied_ndc.x,
                aim.applied_ndc.y,
                aim.offset.x,
                aim.offset.y,
                aim.offset.z,
                aim.target_depth,
                aim.parent_bone_found
            ),
            other => log::warn!(
                "viewmodel aim: {} — model stays at the hip transform (no aim offset)",
                other.as_str()
            ),
        }
    }

    /// Replaces the camera-local rig transform of the weapon slot (a resolved
    /// right HUD profile: `hands_attach` / `item_attach` / `hud_fov`, see
    /// [`profile::rig_local_for_slot`]). Without it the rig uses
    /// [`hud_rig_local`]. Non-finite input is rejected (keeps the previous
    /// transform) and returns `false`.
    pub fn set_rig_local(&mut self, local: Mat4) -> bool {
        if local.to_cols_array().iter().all(|v| v.is_finite()) {
            self.rig_local = local;
            let muzzle = self.muzzle_local();
            if let Some(pose) = self.near_wall.as_mut() {
                pose.set_barrel(local, muzzle);
            }
            true
        } else {
            log::warn!("viewmodel: ignoring non-finite HUD rig transform");
            false
        }
    }

    fn muzzle_local(&self) -> Option<Vec3> {
        crate::weapon_app::muzzle::MUZZLE_BONES.iter()
            .find_map(|name| self.model.bones.get(name))
            .map(|bone| bone.transform_point3(Vec3::ZERO))
    }

    /// Current camera-local rig transform of the weapon slot.
    #[allow(dead_code)]
    pub fn rig_local(&self) -> Mat4 {
        self.rig_local
    }

    /// Resolve ADS before either optic can change the camera. The solver,
    /// eye relief and hands consume the same blend later in the frame.
    pub(crate) fn prepare_aim(
        &mut self,
        views: &[RenderView],
        aiming: bool,
        reloading: bool,
        dt: f32,
        wall_source: near_wall::Source<'_>,
    ) -> Option<near_wall::Ray> {
        let cam = primary_camera(views).filter(|_| self.visible)?;
        let ray = self.near_wall.as_mut().and_then(|pose| pose.probe(&cam, wall_source, dt));
        let blocked = reloading || self.near_wall.as_ref().is_some_and(near_wall::Pose::blocks_aim);
        // Forced screenshots start fully aimed in open space. At a wall
        // both forced and interactive aim release and return smoothly.
        let step = if self.forced_aim && self.frames == 0 {
            1.0 / AimBlend::DEFAULT_AIM_SPEED
        } else {
            dt
        };
        self.aim_blend.update(step, (self.forced_aim || aiming) && !blocked);
        ray
    }

    /// Per-frame update: uploads the single `HudLayer::Weapon` instance
    /// (world transform + neutral tint + rest-pose bone palette) before
    /// `Renderer::frame`.
    ///
    /// Call strictly **after** the camera views were updated and before
    /// `Renderer::frame`. Call `prepare_aim` before `prepare_optic` and this update.
    pub(crate) fn update(&mut self, renderer: &mut Renderer, dt: f32, hud: Framing) {
        let _z = gwe_profiler::zone!("viewmodel/update");
        if self.laser_zero != hud.laser_zero {
            self.laser_zero = hud.laser_zero;
            self.laser_generation = laser::next_generation();
        }
        if let Some(hands) = &mut self.hands {
            hands.set_grip_lock(hud.grip_lock);
        }
        self.last_applied = None;
        let Some(cam) = primary_camera(renderer.views()).filter(|_| self.visible) else {
            renderer.clear_hud_skinned_instance(HudLayer::Weapon);
            renderer.clear_hud_skinned_instance(HudLayer::Hands);
            if let Some(pose) = self.near_wall.as_mut() {
                pose.reset();
            }
            return;
        };
        let (width, height) = renderer.primary_size();
        let weight = self.aim_blend.weight();
        let cam = Camera { fov_y_deg: hud.fov, ..cam };
        let cam_world = camera_world(&cam);
        let local_root = hud.place(self.rig_local);
        let model = if self.aim_blend.is_active() {
            self.aim_frames += 1;
            let aspect = width as f32 / height.max(1) as f32;
            let hud_cam = HudCamera::new(cam_world, cam.fov_y_deg.to_radians(), aspect);
            let (aim, applied) = self.solve_aim(&hud_cam, cam_world * local_root, weight);
            self.log_aim_status(aim);
            applied
        } else {
            // Zero-cost hip path: no camera inverse, no solver, no cache key —
            // one matrix multiply (the weapon simply follows the camera).
            cam_world * local_root
        };
        let model = if weight > 0.0 {
            self.pip_eye().map_or(model, |eye| {
                eye_relief::align(&cam, (width, height), model, eye, weight)
            })
        } else {
            model
        };
        let model = self.near_wall.as_mut().map_or(model, |pose| {
            pose.apply(&cam, dt, weight, cam_world, model)
        });
        self.frames += 1;
        if self.parts.is_some() {
            // Reserve the current transform for the muzzle and laser.
            // The palette is uploaded after confirmed actions are known.
            self.last_applied = Some(model);
        } else {
            self.upload_weapon(renderer, model);
        }
    }

    fn upload_weapon(&mut self, renderer: &mut Renderer, model: Mat4) {
        let instance = SkinnedInstance {
            model,
            tint: VIEWMODEL_TINT,
            skin: &self.model.palette,
        };
        if let Err(e) = renderer.set_hud_skinned_instance(HudLayer::Weapon, &instance) {
            self.last_applied = None;
            renderer.clear_hud_skinned_instance(HudLayer::Weapon);
            renderer.clear_hud_skinned_instance(HudLayer::Hands);
            if !self.upload_error_logged {
                self.upload_error_logged = true;
                log::warn!("viewmodel: set_hud_skinned_instance failed: {e}");
            }
            return;
        }
        self.last_applied = Some(model);
    }

    /// Applies confirmed weapon events after the shot schedule has run.
    pub(crate) fn update_hands(
        &mut self,
        renderer: &mut Renderer,
        movement: GripMovement,
        dt: f32,
        visual: Option<crate::weapon_app::WeaponVisualFrame>,
        hold_left: bool,
    ) {
        let Some(mut model) = self.last_applied else { return };
        let action = self.hands.as_mut().and_then(|hands| {
            let _z = gwe_profiler::zone!("viewmodel/hands");
            hands.update(renderer, &mut model, self.aim_blend.weight(), movement, dt, visual, hold_left)
        });
        let needs_upload = self.parts.is_some() || self.last_applied != Some(model);
        if let Some(parts) = &mut self.parts {
            let _z = gwe_profiler::zone!("viewmodel/parts");
            if let Err(error) = parts.update(&mut self.model, action) {
                log::warn!("weapon parts disabled: {error}");
                self.parts = None;
                self.reset_pose();
            }
        }
        if needs_upload {
            self.upload_weapon(renderer, model);
        }
    }

    /// World-space matrix of bone `name` in the **current pose** under the
    /// applied HUD model transform of the last [`ViewModelApp::update`] frame
    /// (`applied item_root * model-space bone matrix`). `None` before the
    /// first update or when the skeleton has no such bone (case-insensitive).
    #[allow(dead_code)]
    pub fn bone_world(&self, name: &str) -> Option<Mat4> {
        let applied = self.last_applied?;
        let bone = self.model.bones.get(name)?;
        Some(applied * bone)
    }

    /// Test hook: fixes the applied HUD transform the frame `update` would
    /// store (no GPU renderer needed to exercise `bone_world`/`update_laser`).
    #[cfg(test)]
    pub(crate) fn set_applied_for_test(&mut self, applied: Mat4) {
        self.last_applied = Some(applied);
    }

    /// `true` when the laser sight is enabled (`--laser`). Without it no ray
    /// is cast and no `set_laser_dot` / `clear_laser_dot` call is made.
    pub fn laser_enabled(&self) -> bool {
        self.laser.is_some()
    }

    /// Snapshot of the laser state (`Disabled` without `--laser`).
    #[allow(dead_code)]
    pub fn laser_stats(&self) -> LaserStats {
        self.laser
            .as_ref()
            .map(|l| l.stats)
            .unwrap_or_default()
    }

    /// Per-frame laser sight update (plan 48 §4.1, `docs/viewmodel.md` §9.1):
    /// casts one physics ray from the camera through the world position of
    /// the `dot` bone of the current pose ([`ViewModelApp::bone_world`]) and
    /// sets the additive glow at the hit (`Renderer::set_laser_dot`), biased
    /// [`laser::HIT_BIAS_M`] toward the camera; clears the glow on a miss /
    /// missing bone / hidden viewmodel / no world (`Renderer::clear_laser_dot`).
    ///
    /// Call strictly **after** [`ViewModelApp::update`] (which fixes the
    /// applied HUD transform of this frame) and before `Renderer::frame`.
    /// Without `--laser` this is a single `None` check: no ray, no renderer
    /// call (zero cost). One ray per frame while enabled; never panics.
    pub fn update_laser(&mut self, renderer: &mut Renderer, world: Option<LaserWorld<'_>>) {
        let Some((origin, dot)) = self.laser_ray(renderer) else { return };
        let Some(world) = world else {
            self.laser.as_mut().unwrap().set_status(LaserStatus::NoWorld);
            renderer.clear_laser_dot();
            return;
        };
        let result = laser::solve_laser(origin, dot, &self.laser.as_ref().unwrap().config, &world);
        self.show_laser(renderer, result);
    }

    pub(crate) fn laser_config(&self) -> Option<gwe_items::hud::LaserConfig> {
        self.laser.as_ref().map(|l| l.config.clone())
    }

    pub(crate) fn laser_ray(&mut self, renderer: &mut Renderer) -> Option<(Vec3, Vec3)> {
        let Some(laser) = self.laser.as_mut() else {
            return None;
        };
        let _z = gwe_profiler::zone!("viewmodel/laser");
        if !self.visible {
            laser.set_status(LaserStatus::Hidden);
            renderer.clear_laser_dot();
            return None;
        }
        let Some(cam) = primary_camera(renderer.views()) else {
            laser.set_status(LaserStatus::NoCamera);
            renderer.clear_laser_dot();
            return None;
        };
        let Some(applied) = self.last_applied else {
            laser.set_status(LaserStatus::NoCamera);
            renderer.clear_laser_dot();
            return None;
        };
        let name = &laser.config.dot_bone;
        let bone = match &self.laser_mount {
            Some(module) => module.model.bones.get(name).map(|bone| module.local * bone),
            None => self.model.bones.get(name),
        };
        let Some(bone) = bone else {
            laser.set_status(LaserStatus::MissingBone);
            renderer.clear_laser_dot();
            return None;
        };
        let dot_world = applied.transform_point3(bone.transform_point3(Vec3::ZERO));
        laser.stats.dot_world = dot_world.to_array();
        let forward = cam.target - cam.position;
        if !dot_world.is_finite() || !(forward.dot(dot_world - cam.position) > 0.0) {
            laser.set_status(LaserStatus::Degenerate);
            renderer.clear_laser_dot();
            return None;
        }
        // The rail socket is off-axis. Projecting through its near HUD
        // position puts the spot directly underneath the module. Sight
        // the parallel beam at 25 m, retaining the camera-side wall check.
        let target = if self.laser_mount.is_some() {
            laser::rail_target(dot_world, forward)
        } else {
            dot_world
        };
        let target = if self.laser_zero && !self.near_wall.as_ref().is_some_and(near_wall::Pose::blocks_aim) {
            laser::ads_target(cam.position, forward, target, self.aim_blend.weight())
        } else {
            target
        };
        Some((cam.position, target))
    }

    pub(crate) fn worker_laser_request(&mut self, renderer: &mut Renderer) -> Option<laser::Request> {
        let ray = self.laser_ray(renderer)?;
        Some(laser::Request::new(ray, self.laser_generation))
    }

    pub(crate) fn present_worker_laser(
        &mut self,
        renderer: &mut Renderer,
        current: laser::Request,
        sample: Option<(laser::Request, LaserSolve)>,
        fresh: bool,
    ) {
        let Some(state) = self.laser.as_ref() else { return };
        let resolved = sample.and_then(|(previous, result)| {
            current.resolve(previous, result, &state.config)
        });
        match resolved {
            Some(result) if fresh => self.show_laser(renderer, result),
            // Reproject on every display frame, but count each physics ray once.
            Some(LaserSolve::Hit { dot, .. }) => renderer.set_laser_dot(Some(dot)),
            _ => renderer.clear_laser_dot(),
        }
    }

    pub(crate) fn show_laser(&mut self, renderer: &mut Renderer, result: LaserSolve) {
        let Some(laser) = self.laser.as_mut() else { return };
        laser.stats.rays += 1;
        match result {
            LaserSolve::Hit {
                dot,
                point,
                distance,
                ..
            } => {
                laser.stats.hits += 1;
                laser.stats.hit_point = point.to_array();
                laser.stats.hit_distance = distance;
                renderer.set_laser_dot(Some(dot));
                laser.set_status(LaserStatus::Hit);
            }
            LaserSolve::Miss => {
                laser.stats.hit_distance = 0.0;
                laser.set_status(LaserStatus::Miss);
                renderer.clear_laser_dot();
            }
            LaserSolve::Degenerate => {
                laser.stats.hit_distance = 0.0;
                laser.set_status(LaserStatus::Degenerate);
                renderer.clear_laser_dot();
            }
        }
    }
}

/// Short stable name of an [`AimStatus`] for logs.
trait AimStatusName {
    fn as_str(self) -> &'static str;
}

impl AimStatusName for AimStatus {
    fn as_str(self) -> &'static str {
        match self {
            AimStatus::Inactive => "inactive",
            AimStatus::Solved => "solved",
            AimStatus::Manual => "manual",
            AimStatus::MissingBone => "missing bone",
            AimStatus::BehindCamera => "behind camera",
            AimStatus::InvalidCamera => "invalid camera",
            AimStatus::NonFinite => "non-finite",
        }
    }
}

#[derive(Clone, Copy)]
pub(crate) struct Framing {
    fov: f32,
    offset: f32,
    laser_zero: bool,
    grip_lock: bool,
}

impl Framing {
    pub(crate) fn apply(renderer: &mut Renderer, vars: &gwe_core::SharedCVars) -> Self {
        let reg = crate::cvars_app::lock(vars);
        let fov = reg.get_f32("hud_fov").unwrap_or(52.0);
        renderer.set_hud_fov(fov);
        Self {
            fov,
            offset: reg.get_f32("hud_offset_z").unwrap_or(-0.09),
            laser_zero: reg.get_bool("g_hud_laser_zero").unwrap_or(false),
            grip_lock: reg.get_bool("g_hud_grip_lock").unwrap_or(false),
        }
    }

    fn place(self, rig: Mat4) -> Mat4 {
        Mat4::from_translation(-Vec3::Z * self.offset) * rig
    }
}
