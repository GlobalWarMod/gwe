//! First-person body rig: the visible legs / lower body of the worn suit
//! (plan 48, wave 2C; requirements plan 46 §3.5 / plan 47).
//!
//! The body is a regular skinned character OGF drawn through the renderer's
//! `HudLayer::Body` slot ([`gwe_render::Renderer::set_hud_skinned_mesh`] /
//! [`set_hud_skinned_instance`](gwe_render::Renderer::set_hud_skinned_instance)):
//! the existing `skinned.wgsl` pipeline with the world's lighting, CSM shadows
//! (receiver by default, opt-in caster via `--body-shadow`), ambient/weather
//! uniforms and fog — no second shader, shadow map or pass. Unlike the weapon
//! viewmodel the body lives in **world space at the player's feet**:
//! `model = translation(feet) * rotation_y(yaw + PI)` (the actor models have
//! their origin on the floor and face `+Z`), so walls and the floor occlude the
//! legs with the ordinary depth test and the feet stand on the ground.
//!
//! # Model
//!
//! [`config::resolve_visual`] picks the model, in order: `--body-visual <ogf>`,
//! `actor_visual` of the worn suit (`configs/misc/outfit/*.ltx`), `[actor]
//! visual` of `configs/creatures/actor.ltx` (`actors\stalker_hero\
//! stalker_hero_1.ogf`), else [`config::DEFAULT_ACTOR_VISUAL`]. All config
//! reads go through the [`gwe_assets::AssetRoot`] VFS.
//!
//! # Mask
//!
//! The full character mesh is filtered **once at load** by the precomputed
//! [`BodyMask`] (default preset [`mask::LOWER_BODY_PRESET`]: thighs, calves,
//! feet, toes, pelvis and lower abdomen): dropped
//! triangles + a compacted vertex buffer, so the GPU never skins the hidden
//! parts and the hot path never touches the mask. The kept part still uses the
//! full skeleton palette, so it deforms with the animated hips/knees/ankles.
//!
//! # Animation
//!
//! [`gait::Gait`] is a deterministic procedural gait (idle / crouch / walk /
//! run / sprint / air) driven by the player's horizontal speed, the grounded
//! flag and the crouch key: the pelvis bobs and sways, the hips/knees/ankles
//! swing in the sagittal plane through a `gwe-anim` `LocalPose` on top of the
//! bind pose. No per-frame allocation (reused pose/palette buffers) and no
//! recomputation while idle: when the pose did not change and the model matrix
//! is identical, the palette/instance upload is skipped entirely.
//!
//! # Zero cost when disabled
//!
//! Without `--body-rig` [`BodyApp::from_cli`] returns `None` before any asset
//! access; `main.rs` then never calls the HUD API, the `HudLayer::Body` slot
//! stays empty and the frame is bit-identical to a build without the feature
//! (0 draw calls, no uniform writes — see `hud_skinned.rs`). Without a player
//! (`--play` absent) the instance is cleared and nothing is drawn either.
//!
//! # Limits
//!
//! One instance (the single `HudLayer::Body` slot), no OMF clips (the
//! third-person clips move the whole body; the legs are procedural),
//! two short ground probes (no persistent lock to a moving platform),
//! no separate hands/arms rig (that is the viewmodel), no alpha-tested skins
//! (opaque skinned pipeline).

pub mod cli;
pub mod config;
pub mod gait;
mod feet;
mod outfit;
pub(crate) use feet::{FootProbes, ProbeCache};
mod cut_caps;
pub mod mask;
pub mod model;
#[cfg(test)]
mod tests;

pub use cli::{validate_body_model_path, MaskPreset};
pub use config::ResolvedVisual;
pub use gait::{Gait, GaitInput, GaitRig, GaitState};
pub use mask::MaskStats;
pub use model::BodyModel;

use glam::{Mat4, Vec3};
use gwe_anim::LocalPose;
use gwe_assets::AssetRoot;
use gwe_net_session::player;
use gwe_render::{HudLayer, Renderer, SkinnedInstance};

/// Linear albedo tint of the body instance (neutral: the model's own texture
/// colours show unchanged, exactly like the NPCs with their own texture).
pub const BODY_TINT: [f32; 4] = [1.0, 1.0, 1.0, 1.0];

/// Per-frame player signals of the body rig (position, heading, gait).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct BodyInput {
    /// World-space feet position (capsule bottom, the model origin).
    pub feet: Vec3,
    /// Player yaw in radians (`0` looks down `-Z`).
    pub yaw: f32,
    /// Horizontal speed in m/s (drives the gait state and phase).
    pub speed: f32,
    /// Interpolated locomotion progress in cycles from the movement owner.
    pub gait_cycles: f64,
    // Progress across the last confirmed tick, independent of render alpha.
    // A moving deck can carry the capsule without generating a single step.
    pub(crate) advancing: bool,
    /// `true` while the player stands on walkable ground.
    pub grounded: bool,
    /// Crouch key held (`ActionId::Crouch`).
    pub crouch: bool,
    pub(crate) support: [Option<feet::Surface>; 2],
}

impl BodyInput {
    /// Builds the input from the live player state: the render-interpolated
    /// feet position (the same interpolation the camera uses, so the legs do
    /// not judder at high frame rates), the yaw and the horizontal speed.
    pub fn from_player(pl: &player::PlayerSystem, crouch: bool) -> Self {
        let p = &pl.controller.player;
        let feet = pl.controller.prev_position.lerp(p.position, pl.alpha());
        Self {
            feet,
            yaw: p.yaw,
            speed: p.horizontal_velocity.length(),
            gait_cycles: pl.controller.gait_cycles_at(pl.alpha()),
            advancing: pl.controller.gait_cycles_at(1.0) > pl.controller.gait_cycles_at(0.0),
            grounded: p.grounded,
            support: [None; 2],
            crouch,
        }
    }
}

/// `true` when two model matrices are equal within `1e-3` per element (the
/// idle-frame cache compare: ~1 mm / 0.06°, invisible at the camera; the
/// render-interpolated feet of a standing capsule jitter in the low bits).
fn matrix_close(a: Mat4, b: Mat4) -> bool {
    a.to_cols_array()
        .iter()
        .zip(b.to_cols_array().iter())
        .all(|(x, y)| (x - y).abs() <= 1.0e-3)
}

/// Snapshot of the body rig state (tests, logs and the statistics overlay).
#[derive(Clone, Debug, PartialEq)]
pub struct BodyStats {
    /// The body is drawn (`false` after `set_visible(false)` / `hide`).
    pub visible: bool,
    /// Current gait state.
    pub state: GaitState,
    /// Gait cycle phase (radians).
    pub phase: f32,
    /// Smoothed stride amplitude (`0..=1`).
    pub amplitude: f32,
    /// Smoothed crouch weight (`0..=1`).
    pub crouch: f32,
    /// Horizontal speed of the last update (m/s).
    pub speed: f32,
    /// Palette size (skeleton bones).
    pub bones: usize,
    /// Vertices of the filtered (uploaded) mesh.
    pub vertices: usize,
    /// Triangles of the filtered (uploaded) mesh.
    pub triangles: usize,
    /// Vertices of the source (unfiltered) model.
    pub source_vertices: usize,
    /// Triangles of the source (unfiltered) model.
    pub source_triangles: usize,
    /// Mask preset name.
    pub mask: String,
    /// Mask bones found in the skeleton.
    pub mask_bones: usize,
    /// Pose revision (bumped by every palette recomputation).
    pub pose_rev: u64,
    /// Palette recomputations (gait frames that changed the pose).
    pub pose_updates: u64,
    /// Instance uploads (palette + transform written to the GPU).
    pub uploads: u64,
    /// Frames the rig was active (visible and with a player).
    pub frames: u64,
    /// `true` when the layer is an opt-in shadow caster (`--body-shadow`).
    pub cast_shadow: bool,
    /// Gait bones found in the skeleton (`7` for the full actor skeleton).
    pub gait_bones: usize,
}

/// The first-person body rig: loaded model, gait and the per-frame upload into
/// `HudLayer::Body`.
pub struct BodyApp {
    outfit: outfit::Outfit,
    model: BodyModel,
    /// Precomputed gait bone handles of the skeleton.
    rig: GaitRig,
    /// Rest pose of the skeleton (base of every gait frame).
    bind: LocalPose,
    /// Reused pose buffer of the current frame (no per-frame allocation).
    pose: LocalPose,
    gait: Gait,
    feet: feet::Feet,
    probes: ProbeCache,
    sole_probes: bool,
    foot_snow: Option<gwe_render::snow_tracks::SnowTracks>,
    mask_preset: MaskPreset,
    /// Where the model path came from (`--body-visual`, `actor.ltx`, ...).
    source: String,
    visible: bool,
    cast_shadow: bool,
    frames: u64,
    pose_rev: u64,
    pose_updates: u64,
    uploads: u64,
    /// Model matrix of the uploaded instance (`None` = nothing uploaded).
    uploaded_model: Option<Mat4>,
    /// Pose revision of the uploaded instance.
    uploaded_rev: u64,
    last_state: Option<GaitState>,
    upload_error_logged: bool,
    /// Load report lines (model resolution, mask statistics, texture).
    report: Vec<String>,
}

impl BodyApp {
    /// `--body-rig` entry point: `None` (zero work, no asset access) when the
    /// flag is absent, otherwise the loaded body rig. A load failure is a
    /// plain `Err` message (the caller logs it and keeps running without the
    /// body — never a panic).
    pub fn from_cli(
        root_path: &str,
        enabled: bool,
        model: Option<&str>,
        preset: MaskPreset,
        cast_shadow: bool,
        cut_caps: bool,
    ) -> Result<Option<Self>, String> {
        if !enabled {
            return Ok(None);
        }
        Self::load_with_caps(root_path, model, preset, cast_shadow, cut_caps).map(Some)
    }

    /// Resolves the model path (see [`config::resolve_visual`]) and loads it
    /// from `root_path` with `preset`'s mask.
    #[cfg(test)]
    pub fn load(
        root_path: &str,
        model: Option<&str>,
        preset: MaskPreset,
        cast_shadow: bool,
    ) -> Result<Self, String> {
        Self::load_with_caps(root_path, model, preset, cast_shadow, false)
    }

    fn load_with_caps(
        root_path: &str,
        model: Option<&str>,
        preset: MaskPreset,
        cast_shadow: bool,
        cut_caps: bool,
    ) -> Result<Self, String> {
        let root =
            AssetRoot::open(root_path).map_err(|e| format!("asset root '{root_path}': {e}"))?;
        // Start with the actor until the shared equipment state is available.
        let resolved = config::resolve_visual(&root, model, None)?;
        let body = BodyModel::load_in_with_caps(&root, &resolved.relative, &preset.mask(), cut_caps)?;
        Ok(Self::from_model(body, resolved, preset, cast_shadow))
    }

    /// Builds the app around an already loaded model (no GPU needed; the mesh
    /// is uploaded later by [`BodyApp::attach`]).
    pub fn from_model(
        mut body: BodyModel,
        resolved: ResolvedVisual,
        preset: MaskPreset,
        cast_shadow: bool,
    ) -> Self {
        let bind = body.bind_pose();
        let pose = bind.clone();
        let rig = body.rig.clone();
        let mut report = Vec::with_capacity(body.report.len() + 1);
        report.push(format!(
            "body rig: model '{}' from {} (mask '{}')",
            resolved.relative,
            resolved.source,
            preset.name()
        ));
        report.append(&mut body.report);
        Self {
            feet: feet::Feet::new(&body),
            probes: ProbeCache::default(),
            sole_probes: false,
            foot_snow: None,
            model: body,
            rig,
            bind,
            pose,
            gait: Gait::new(),
            mask_preset: preset,
            source: resolved.source,
            report,
            outfit: outfit::Outfit::default(),
            visible: true,
            cast_shadow,
            frames: 0,
            pose_rev: 1,
            pose_updates: 0,
            uploads: 0,
            uploaded_model: None,
            uploaded_rev: 0,
            last_state: None,
            upload_error_logged: false,
        }
    }

    /// Load report lines (printed once at start-up).
    pub fn report_lines(&self) -> &[String] {
        &self.report
    }

    /// Normalised model path (relative to `gamedata/meshes`).
    pub fn model_path(&self) -> &str {
        &self.model.path
    }

    /// Where the model path came from (`--body-visual`, `actor.ltx`, ...).
    pub fn model_source(&self) -> &str {
        &self.source
    }

    /// Mask preset of this rig.
    pub fn mask_preset(&self) -> MaskPreset {
        self.mask_preset
    }

    /// What the mask did to the mesh.
    pub fn mask_stats(&self) -> &MaskStats {
        &self.model.mask_stats
    }

    /// Uploads the filtered skinned mesh + texture into `HudLayer::Body` (once
    /// per renderer / model change). Nothing is drawn until the first
    /// [`BodyApp::update`] supplies the instance transform and palette.
    pub fn attach(&mut self, renderer: &mut Renderer) -> Result<(), String> {
        let _z = gwe_profiler::zone!("body/attach");
        let stats = renderer
            .set_hud_skinned_mesh(HudLayer::Body, &self.model.mesh, &self.model.texture)
            .map_err(|e| format!("hud body mesh upload: {e}"))?;
        if self.cast_shadow {
            renderer
                .set_hud_skinned_cast_shadow(HudLayer::Body, true)
                .map_err(|e| format!("hud body shadow caster: {e}"))?;
        }
        log::info!(
            "body rig: '{}' uploaded to HudLayer::Body: {} vertices, {} triangles (source {} / {}), {} bones, texture {}x{} ({}), casts_shadow {}",
            self.model.path,
            stats.vertices,
            stats.triangles,
            self.model.mask_stats.source_vertices,
            self.model.mask_stats.source_triangles,
            stats.bones,
            stats.texture_width,
            stats.texture_height,
            self.model.texture_note,
            self.cast_shadow
        );
        // A re-attach (new renderer / surface) must re-upload the instance.
        self.uploaded_model = None;
        self.uploaded_rev = 0;
        Ok(())
    }

    /// Shows / hides the body rig. Hidden: the next [`BodyApp::update`] clears
    /// the instance (`clear_hud_skinned_instance`, the mesh stays uploaded) —
    /// 0 draw calls, no uniform writes.
    #[allow(dead_code)]
    pub fn set_visible(&mut self, visible: bool) {
        self.visible = visible;
        if !visible {
            self.feet.reset();
            self.probes = ProbeCache::default();
        }
    }

    /// `true` while the body rig is drawn.
    #[allow(dead_code)]
    pub fn is_visible(&self) -> bool {
        self.visible
    }

    /// Hides the body and clears its instance right away.
    #[allow(dead_code)]
    pub fn hide(&mut self, renderer: &mut Renderer) {
        self.set_visible(false);
        renderer.clear_hud_skinned_instance(HudLayer::Body);
        self.uploaded_model = None;
    }

    /// Drops the uploaded mesh/texture of the slot (the app keeps its CPU data
    /// and can [`BodyApp::attach`] again).
    #[allow(dead_code)]
    pub fn detach(&mut self, renderer: &mut Renderer) {
        renderer.clear_hud_skinned(HudLayer::Body);
        self.uploaded_model = None;
    }

    /// Enables / disables the opt-in shadow caster of the body layer through
    /// the existing per-instance skinned shadow pipeline (no extra pass or
    /// shadow map). Default `false`: receiver only.
    #[allow(dead_code)]
    pub fn set_cast_shadow(&mut self, renderer: &mut Renderer, cast: bool) -> Result<(), String> {
        renderer
            .set_hud_skinned_cast_shadow(HudLayer::Body, cast)
            .map_err(|e| format!("hud body shadow caster: {e}"))?;
        self.cast_shadow = cast;
        Ok(())
    }

    /// State snapshot (tests, logs, statistics).
    pub fn stats(&self) -> BodyStats {
        BodyStats {
            visible: self.visible,
            state: self.gait.state(),
            phase: self.gait.phase(),
            amplitude: self.gait.amplitude(),
            crouch: self.gait.crouch_weight(),
            speed: self.gait.speed(),
            bones: self.model.palette.len(),
            vertices: self.model.mesh.vertices.len(),
            triangles: self.model.mesh.triangle_count(),
            source_vertices: self.model.mask_stats.source_vertices,
            source_triangles: self.model.mask_stats.source_triangles,
            mask: self.model.mask_stats.preset.clone(),
            mask_bones: self.model.mask_stats.visible_bones.len(),
            pose_rev: self.pose_rev,
            pose_updates: self.pose_updates,
            uploads: self.uploads,
            frames: self.frames,
            cast_shadow: self.cast_shadow,
            gait_bones: self.rig.resolved(),
        }
    }

    pub(crate) fn foot_probes(&self) -> Option<FootProbes> {
        let mut probes = self.visible.then(|| self.feet.probes(&self.gait)).flatten()?;
        probes.sole_probes = self.sole_probes;
        Some(probes)
    }

    pub(crate) fn set_sole_probes(&mut self, enabled: bool) {
        if enabled != self.sole_probes {
            self.sole_probes = enabled;
            self.feet.reset();
        }
    }

    pub(crate) fn report_feet(&self) {
        self.feet.report();
    }

    /// Advances the procedural gait by `dt` seconds and recomputes the bone
    /// palette **only when the pose changed** (returns the changed flag).
    fn step_gait(
        &mut self,
        mut input: BodyInput,
        dt: f32,
        physics: Option<&dyn gwe_physics::PhysicsWorld>,
    ) -> bool {
        if !dt.is_finite() || dt <= 0.0 {
            // Keep the displayed palette frozen, but never carry a platform
            // reference through a pause or a world replacement.
            self.probes = ProbeCache::default();
            self.feet.pause();
            return false;
        }
        let gait_input = GaitInput {
            // Let the stride ease out as soon as the motor stops advancing.
            // Keep the measured velocity intact for other presentation layers.
            speed: if input.advancing || !input.grounded { input.speed } else { 0.0 },
            grounded: input.grounded,
            crouch: input.crouch,
        };
        let changed = self.gait.update_at_phase(dt, &gait_input, input.gait_cycles.fract() as f32);
        if self.last_state != Some(self.gait.state()) {
            self.last_state = Some(self.gait.state());
            log::info!(
                "body rig: gait -> {} (speed {:.2} m/s, grounded {}, crouch {})",
                self.gait.state().name(),
                gait_input.speed,
                input.grounded,
                input.crouch
            );
        }
        if let (Some(world), Some(probes)) = (physics, self.foot_probes()) {
            self.probes.sample(world, probes, &mut input, dt);
        }
        if let Some(snow) = &self.foot_snow {
            feet::raise_for_snow(&mut input.support, snow);
        }
        let support_changed = self.feet.update(&input, dt);
        if !changed && !support_changed {
            return false;
        }
        self.gait.apply(&self.rig, &self.bind, &mut self.pose);
        self.feet.apply(&self.gait, &mut self.model, &mut self.pose);
        match self.model.apply_pose(&self.pose) {
            Ok(()) => {
                self.feet.measure_slip(&self.model);
                self.pose_rev = self.pose_rev.wrapping_add(1);
                self.pose_updates += 1;
                true
            }
            Err(e) => {
                self.feet.reset();
                if !self.upload_error_logged {
                    self.upload_error_logged = true;
                    log::warn!("body rig: pose update failed: {e}");
                }
                false
            }
        }
    }

    /// Per-frame update: advances the gait and uploads the single
    /// `HudLayer::Body` instance (world transform at the player's feet + the
    /// current bone palette) before `Renderer::frame`.
    ///
    /// Call strictly **after** the camera views and the player step were
    /// updated and before `Renderer::frame`. `input` is `None` when there is
    /// no first-person player (the instance is cleared: 0 draw calls). When
    /// neither the pose nor the model matrix changed (standing still), the
    /// upload is skipped — the renderer keeps the previous instance.
    pub fn update(
        &mut self,
        renderer: &mut Renderer,
        input: Option<&BodyInput>,
        dt: f32,
        physics: Option<&dyn gwe_physics::PhysicsWorld>,
    ) {
        let _z = gwe_profiler::zone!("body/update");
        let Some(input) = input.filter(|p| {
            self.visible && p.feet.is_finite() && p.yaw.is_finite() && p.gait_cycles.is_finite()
        }) else {
            self.feet.reset();
            self.probes = ProbeCache::default();
            if self.uploaded_model.is_some() {
                renderer.clear_hud_skinned_instance(HudLayer::Body);
                self.uploaded_model = None;
            }
            return;
        };
        self.foot_snow = self.sole_probes.then(|| renderer.snow_tracks());
        self.step_gait(*input, dt, physics);
        let model = gait::body_model_matrix(input.feet, input.yaw);
        let same_model = self
            .uploaded_model
            .is_some_and(|uploaded| matrix_close(uploaded, model));
        if same_model && self.uploaded_rev == self.pose_rev {
            // Cached frame: same transform, same palette — nothing to upload.
            // The player's render-interpolated feet may jitter in the low
            // bits while standing still, hence the epsilon compare.
            self.frames += 1;
            return;
        }
        self.frames += 1;
        let instance = SkinnedInstance {
            model,
            tint: BODY_TINT,
            skin: &self.model.palette,
        };
        match renderer.set_hud_skinned_instance(HudLayer::Body, &instance) {
            Ok(()) => {
                self.uploaded_model = Some(model);
                self.uploaded_rev = self.pose_rev;
                self.uploads += 1;
            }
            Err(e) => {
                if !self.upload_error_logged {
                    self.upload_error_logged = true;
                    log::warn!("body rig: set_hud_skinned_instance failed: {e}");
                }
            }
        }
    }
}
