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
    /// Diagnostic ray overlay: off, NPCs or moving objects.
    pub geometry_debug: u32,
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
            geometry_debug: 0,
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
        if (old.geometry_debug == 0) != (next.geometry_debug == 0)
            || old.resolution_scale != next.resolution_scale
            || old.checkerboard != next.checkerboard
            || old.denoiser != next.denoiser
        {
            self.refresh_ray_lighting();
        } else if let Some(history) = &mut self.ray_history {
            history.reset();
        }
    }
}

impl RayOptions {
    pub(super) fn gather_enabled(self) -> bool {
        self.resolution_scale < 1.0 || self.checkerboard || self.denoiser
    }

    fn extent(self, w: u32, h: u32) -> (u32, u32) {
        let scale = self.resolution_scale.clamp(0.5, 1.0);
        let dim = |s: u32| ((s as f32 * scale).ceil() as u32).max(1);
        let cols = dim(w);
        (
            if self.checkerboard {
                cols.div_ceil(2)
            } else {
                cols
            },
            dim(h),
        )
    }
}

/// One linear irradiance target for the primary view. Alpha stores view depth.
pub(super) struct Gather {
    pipeline: Pipeline,
    image: TextureResource,
    pub(super) inputs: BindGroup,
}

impl Gather {
    pub(super) fn new(r: &Renderer, pipeline: Pipeline) -> Result<Self, RhiError> {
        let gb = &r.gbuffer[PRIMARY_VIEW_INDEX];
        let (w, h) = r.ray_options.extent(gb.width, gb.height);
        let image = r.device.create_texture(&TextureDesc::new(
            "rt-indirect",
            w,
            h,
            Format::Rgba16Float,
            TextureUsage::RENDER_ATTACHMENT | TextureUsage::TEXTURE_BINDING,
        ))?;
        let mut desc = gb.light_desc.clone();
        desc.entries
            .iter_mut()
            .find(|e| e.binding == 9)
            .unwrap()
            .resource = BindingResource::Texture(image.clone());
        let inputs = r.device.create_bind_group(&desc)?;
        eprintln!(
            "RT diffuse buffer {w}x{h}, {} bytes",
            u64::from(w) * u64::from(h) * 8
        );
        Ok(Self {
            pipeline,
            image,
            inputs,
        })
    }
}

impl Renderer {
    pub(super) fn record_ray_gather(&self, encoder: &mut dyn CommandEncoder) {
        let Some(gather) = self.ray_lighting.as_ref().and_then(|p| p.gather.as_ref()) else {
            return;
        };
        if self.ray_budget <= 0.0
            || self.ray_options.gi_bounces == 0
            || self.indirect_quality[0] == 0
            || self.ray_strength[0] == 0
        {
            return;
        }
        let Some((_, scene, _)) = self.world.as_ref().and_then(|w| w.rays.as_ref()) else {
            return;
        };
        let primary = PRIMARY_VIEW_INDEX;
        let desc = RenderPassDesc {
            label: "rt-indirect",
            colors: vec![ColorAttachment {
                view: gather.image.view(),
                load: LoadOpColor::Clear(rhi::Color::rgb(0., 0., 0.)),
                store: StoreOp::Store,
            }],
            depth: None,
        };
        encoder.begin_render_pass(&desc, &mut |pe| {
            pe.set_pipeline(&gather.pipeline);
            pe.set_bind_group(0, &self.gbuffer[primary].light_bind_group, &[]);
            pe.set_bind_group(
                1,
                &self.shadow_gpu.sample_bind_groups[self.shadow_source(primary)],
                &[],
            );
            pe.set_bind_group(2, scene, &[]);
            if let Some(history) = &self.ray_history {
                pe.set_bind_group(3, history.group(), &[]);
            }
            pe.draw(0..3, 0..1);
        });
    }
}

#[test]
fn scaled_gather_covers_odd_rows_and_single_pixel_targets() {
    let mut opt = RayOptions::default();
    assert!(!opt.gather_enabled());
    opt.resolution_scale = 0.5;
    assert_eq!(opt.extent(1921, 1081), (961, 541));
    opt.checkerboard = true;
    assert_eq!(opt.extent(1921, 1081), (481, 541));
    assert_eq!(opt.extent(1, 1), (1, 1));
}
