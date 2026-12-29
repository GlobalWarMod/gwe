//! Live settings shared by local lighting, ray geometry and GI.
use super::*;

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct RayOptions {
    /// Skin nearby opaque NPC triangles for ray tracing.
    pub npc_geometry: bool,
    /// Maximum distance for skinned ray geometry in metres.
    pub npc_distance: f32,
    /// Trace moving doors and physics meshes.
    pub dynamic_objects: bool,
    /// Evaluate local light at indirect hits.
    pub gi_dynamic: bool,
    /// Maximum diffuse ray bounces.
    pub gi_bounces: u32,
    /// Local emitter radius multiplier.
    pub shadow_radius: f32,
    /// Limit occlusion to the shadowed lamp contribution.
    pub shadow_isolation: bool,
    /// Gloss-dependent reflection filtering.
    pub roughness: f32,
    /// Reproject nearby skinned receivers using bone motion.
    pub motion_vectors: bool,
    /// Diffuse ray buffer linear resolution.
    pub resolution_scale: f32,
    /// Interleave diffuse ray samples across alternate rows.
    pub checkerboard: bool,
    /// Depth-guided reconstruction of diffuse rays.
    pub denoiser: bool,
    /// Primary Lighting GPU budget in ms, zero disables this limit.
    pub budget_ms: f32,
    /// Volumetric lights: off, low or high.
    pub volume: u32,
    /// Local scattering density multiplier.
    pub density: f32,
}

impl Default for RayOptions {
    fn default() -> Self {
        Self {
            npc_geometry: false,
            npc_distance: 6.0,
            dynamic_objects: false,
            gi_dynamic: false,
            gi_bounces: 1,
            shadow_radius: 1.0,
            shadow_isolation: false,
            roughness: 0.0,
            motion_vectors: false,
            resolution_scale: 1.0,
            checkerboard: false,
            denoiser: false,
            budget_ms: 0.0,
            volume: 0,
            density: 1.0,
        }
    }
}

impl Renderer {
    /// Apply the settings as a unit so reprojection never sees stale lighting.
    pub fn set_ray_options(&mut self, next: RayOptions) {
        let old = self.ray_options;
        if old == next {
            return;
        }
        self.ray_options = next;
        self.ray_controller.set_light_limit(next.budget_ms);
        if old.resolution_scale != next.resolution_scale
            || old.checkerboard != next.checkerboard
            || old.denoiser != next.denoiser
        {
            self.refresh_ray_lighting();
        } else if let Some(history) = &mut self.ray_history {
            history.reset();
        }
    }
}
