//! Left hand / offhand HUD layer (`HudLayer::Offhand`, plan 48, wave 2C-2).
//!
//! A second independent skinned model drawn through the renderer's
//! `HudLayer::Offhand` slot — the left hand / second item of the H2 hook
//! (second pistol, detector, separate left-hand model). The model is loaded
//! by the **same** [`ViewModelModel`] loader as the right viewmodel (shared
//! `crate::npc` OGF decoder, `gwe-anim` skeleton / palette, albedo DDS or
//! procedural checker fallback): no second parser.
//!
//! Placement: the model is placed in world space at the player camera
//! (`camera_world * rig_local`), where `rig_local` comes from the left HUD
//! profile ([`super::profile::rig_local_for_slot`]) or the built-in
//! [`super::hud_rig_local_left`] constants. The offhand has **no aim solver**
//! and no laser. Profiled items can follow the animated left wrist instead.
//!
//! # Detector / offhand classification
//!
//! [`classify_offhand`] marks a model as [`OffhandKind::Detector`] when its
//! path is a device / detector HUD model (`dynamics/devices/**` or a name
//! containing `detector`) — it is still drawn in the left hand slot; there is
//! **no inventory or gameplay logic** behind it yet (H2 hook only). Everything
//! else is [`OffhandKind::Item`].
//!
//! # Zero cost when disabled
//!
//! Without `--viewmodel-left` (and without a `--hud-item-left` visual)
//! [`OffhandApp::from_cli`] returns `Ok(None)` before touching the asset root:
//! `main.rs` never calls the HUD API and the `HudLayer::Offhand` slot stays
//! empty (0 draw calls, no uniform writes — see `hud_skinned.rs`).
//!
//! # Limits
//!
//! One instance (the single `HudLayer::Offhand` slot), rest pose only (no
//! item animation / reload), no aim / laser / two-weapon switching logic,
//! opaque skinned pipeline only
//! (receiver-only: no shadow casting).

use glam::Mat4;
use gwe_items::hud::HudSlot;
use gwe_render::{HudLayer, Renderer, SkinnedInstance};

use super::model::ViewModelModel;
use super::profile::{rig_local_for_detector, rig_local_for_slot, SlotProfile};
use super::{camera_world, primary_camera, VIEWMODEL_TINT};

/// Anchor bone of the left hand slot (`ancor_1` of the hands profiles).
pub const LEFT_ANCHOR_BONE: &str = "l_hand";

/// What the offhand model represents (heuristic, H2 hook only).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OffhandKind {
    /// A generic left-hand / second item model.
    Item,
    /// A detector / device HUD model (`dynamics/devices/**` or `*detector*`).
    Detector,
}

impl OffhandKind {
    /// `"item"` / `"detector"`.
    pub const fn as_str(self) -> &'static str {
        match self {
            OffhandKind::Item => "item",
            OffhandKind::Detector => "detector",
        }
    }
}

/// Classifies an offhand model path (relative to `gamedata/meshes`) as a
/// detector / device or a generic item. Pure path heuristic — no inventory or
/// gameplay state is consulted (there is none in the app yet).
pub fn classify_offhand(path: &str) -> OffhandKind {
    let lower = path.to_ascii_lowercase();
    if lower.contains("detector") || lower.contains("/devices/") || lower.starts_with("devices/") {
        OffhandKind::Detector
    } else {
        OffhandKind::Item
    }
}

/// Snapshot of the offhand state (tests, logs, statistics).
#[derive(Clone, Debug, PartialEq)]
pub struct OffhandStats {
    /// The offhand is drawn (`false` after `set_visible(false)` / `hide`).
    pub visible: bool,
    /// Palette size (skeleton bones).
    pub bones: usize,
    /// Detector vs generic item classification.
    pub kind: OffhandKind,
    /// `true` when the model is a detector / device.
    pub detector: bool,
    /// Anchor bone name of the left slot (from the profile or
    /// [`LEFT_ANCHOR_BONE`]).
    pub anchor_bone: String,
    /// `true` when the anchor bone exists in the model skeleton.
    pub anchor_found: bool,
    /// `true` when a resolved HUD profile (measures / FOV) shaped the rig.
    pub profile_applied: bool,
    /// Camera-local rig translation of the slot, metres.
    pub rig_offset: [f32; 3],
    /// Frames the offhand was uploaded.
    pub frames: u64,
}

#[derive(Clone, Copy)]
pub(crate) enum OffhandPlacement {
    Independent,
    /// The shared rig supplies the world transform, or hides the item while
    /// the left hand is needed for a weapon action.
    Attached(Option<Mat4>),
}

/// The left hand / offhand item: loaded model + rig transform + the per-frame
/// upload into `HudLayer::Offhand`.
pub struct OffhandApp {
    model: ViewModelModel,
    /// Camera-local rig transform (precomputed once at load).
    rig_local: Mat4,
    /// Resolved HUD profile of the left slot (when HUD flags were given).
    profile: Option<SlotProfile>,
    anchor_bone: String,
    anchor_found: bool,
    kind: OffhandKind,
    visible: bool,
    frames: u64,
    upload_error_logged: bool,
    report: Vec<String>,
}

impl OffhandApp {
    /// `--viewmodel-left` / `--hud-item-left` entry point: `Ok(None)` (zero
    /// work, no asset access) when no left model is configured, otherwise the
    /// loaded offhand. A load failure is a plain `Err` message (the caller
    /// logs it and keeps running without the offhand — never a panic).
    pub fn from_cli(
        root_path: &str,
        model: Option<&str>,
        profile: Option<SlotProfile>,
    ) -> Result<Option<Self>, String> {
        let Some(rel) = model else {
            return Ok(None);
        };
        Self::load(root_path, rel, profile).map(Some)
    }

    /// Loads the left-hand model from `root_path` (`rel_path` is validated,
    /// relative to `gamedata/meshes`) with the shared [`ViewModelModel`]
    /// loader and builds the left rig transform from `profile`.
    pub fn load(
        root_path: &str,
        rel_path: &str,
        profile: Option<SlotProfile>,
    ) -> Result<Self, String> {
        let model = ViewModelModel::load(root_path, rel_path)?;
        let kind = classify_offhand(&model.path);
        // Detector / device HUD models are authored facing the player
        // (heading 0) instead of the 180° weapon flip; a profile that carries
        // real measures still shapes the rig on top.
        let detector =
            kind == OffhandKind::Detector && profile.as_ref().map_or(true, |p| !p.has_measures());
        let rig_local = if detector {
            rig_local_for_detector(profile.as_ref())
        } else {
            rig_local_for_slot(HudSlot::Left, profile.as_ref())
        };
        let anchor_bone = profile
            .as_ref()
            .and_then(|p| p.anchor_for_slot(HudSlot::Left))
            .unwrap_or(LEFT_ANCHOR_BONE)
            .to_string();
        let anchor_found = model.skeleton.find_bone(&anchor_bone).is_some();
        let mut report = Vec::new();
        let offset = rig_local.transform_point3(glam::Vec3::ZERO);
        report.push(format!(
            "offhand model: '{}' ({}) | {} bones, {} vertices, {} triangles, {}",
            model.path,
            kind.as_str(),
            model.skeleton.bone_count(),
            model.mesh.vertices.len(),
            model.mesh.triangle_count(),
            model.texture_note
        ));
        report.push(format!(
            "offhand rig: camera-local offset ({:+.3}, {:+.3}, {:+.3}) m, {} profile, anchor bone '{}' {}",
            offset.x,
            offset.y,
            offset.z,
            match profile.as_ref() {
                Some(p) if p.has_measures() || p.fov.is_some() => "HUD",
                Some(_) => "HUD (no measures)",
                None => "built-in (no HUD",
            },
            anchor_bone,
            if anchor_found {
                "found in skeleton"
            } else {
                "not in skeleton (fallback)"
            }
        ));
        if let Some(aabb) = model.mesh.aabb() {
            report.push(format!(
                "  offhand mesh aabb: [{:.2}, {:.2}, {:.2}] .. [{:.2}, {:.2}, {:.2}]",
                aabb[0], aabb[1], aabb[2], aabb[3], aabb[4], aabb[5]
            ));
        }
        Ok(Self {
            model,
            rig_local,
            profile,
            anchor_bone,
            anchor_found,
            kind,
            visible: true,
            frames: 0,
            upload_error_logged: false,
            report,
        })
    }

    /// Load report lines (printed once at start-up).
    pub fn report_lines(&self) -> &[String] {
        &self.report
    }

    /// Normalised model path (relative to `gamedata/meshes`).
    pub fn model_path(&self) -> &str {
        &self.model.path
    }

    /// Uploads the skinned mesh + texture into `HudLayer::Offhand` (once per
    /// renderer / model change). Nothing is drawn until the first
    /// [`OffhandApp::update`] supplies the instance transform and palette.
    pub fn attach(&mut self, renderer: &mut Renderer) -> Result<(), String> {
        let _z = gwe_profiler::zone!("offhand/attach");
        let stats = renderer
            .set_hud_skinned_mesh(HudLayer::Offhand, &self.model.mesh, &self.model.texture)
            .map_err(|e| format!("hud offhand mesh upload: {e}"))?;
        log::info!(
            "offhand: '{}' uploaded to HudLayer::Offhand: {} vertices, {} triangles, {} bones, texture {}x{} ({})",
            self.model.path,
            stats.vertices,
            stats.triangles,
            stats.bones,
            stats.texture_width,
            stats.texture_height,
            self.model.texture_note
        );
        Ok(())
    }

    /// Shows / hides the offhand. Hidden: the next [`OffhandApp::update`]
    /// clears the instance (`clear_hud_skinned_instance`, the mesh stays
    /// uploaded) — 0 draw calls, no uniform writes.
    #[allow(dead_code)]
    pub fn set_visible(&mut self, visible: bool) {
        self.visible = visible;
    }

    /// `true` while the offhand is drawn.
    #[allow(dead_code)]
    pub fn is_visible(&self) -> bool {
        self.visible
    }

    /// Hides the offhand and clears its instance right away.
    #[allow(dead_code)]
    pub fn hide(&mut self, renderer: &mut Renderer) {
        self.visible = false;
        renderer.clear_hud_skinned_instance(HudLayer::Offhand);
    }

    /// Drops the uploaded mesh/texture of the slot (the app keeps its CPU data
    /// and can [`OffhandApp::attach`] again).
    #[allow(dead_code)]
    pub fn detach(&mut self, renderer: &mut Renderer) {
        renderer.clear_hud_skinned(HudLayer::Offhand);
    }

    /// State snapshot (tests, logs, statistics).
    pub fn stats(&self) -> OffhandStats {
        let offset = self.rig_local.transform_point3(glam::Vec3::ZERO);
        OffhandStats {
            visible: self.visible,
            bones: self.model.palette.len(),
            kind: self.kind,
            detector: self.kind == OffhandKind::Detector,
            anchor_bone: self.anchor_bone.clone(),
            anchor_found: self.anchor_found,
            profile_applied: self.profile.is_some(),
            rig_offset: offset.to_array(),
            frames: self.frames,
        }
    }

    /// Restores the skeleton rest pose (the offhand has no animation yet).
    #[allow(dead_code)]
    pub fn reset_pose(&mut self) {
        let pose = gwe_anim::LocalPose::bind(&self.model.skeleton);
        if let Err(e) = self.model.apply_pose(&pose) {
            log::warn!("offhand: reset_pose failed: {e}");
        }
    }

    /// Per-frame update: uploads the single `HudLayer::Offhand` instance
    /// (world transform at the camera + neutral tint + rest-pose palette)
    /// before `Renderer::frame`. No aim solver, no laser, no allocations.
    pub(crate) fn update(&mut self, renderer: &mut Renderer, placement: OffhandPlacement, hud: super::Framing) {
        let _z = gwe_profiler::zone!("offhand/update");
        if !self.visible {
            renderer.clear_hud_skinned_instance(HudLayer::Offhand);
            return;
        }
        let model = match placement {
            OffhandPlacement::Attached(Some(world)) => world,
            OffhandPlacement::Attached(None) => {
                renderer.clear_hud_skinned_instance(HudLayer::Offhand);
                return;
            }
            OffhandPlacement::Independent => {
                let Some(cam) = primary_camera(renderer.views()) else {
                    renderer.clear_hud_skinned_instance(HudLayer::Offhand);
                    return;
                };
                camera_world(&cam) * hud.place(self.rig_local)
            }
        };
        self.frames += 1;
        let instance = SkinnedInstance {
            model,
            tint: VIEWMODEL_TINT,
            skin: &self.model.palette,
        };
        if let Err(e) = renderer.set_hud_skinned_instance(HudLayer::Offhand, &instance) {
            if !self.upload_error_logged {
                self.upload_error_logged = true;
                log::warn!("offhand: set_hud_skinned_instance failed: {e}");
            }
        }
    }
}
