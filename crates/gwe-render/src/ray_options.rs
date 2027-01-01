//! Live settings shared by local lighting, ray geometry and GI.
use super::*;

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct RayOptions {
    /// Deferred GGX sun and flashlight response, including raster-only views.
    pub material_pbr: bool,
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
    /// Match indirect hits with depth-tested visible material texels.
    pub gi_surface: bool,
    /// Maximum diffuse ray bounces.
    pub gi_bounces: u32,
    /// Relative gain of the second diffuse segment. Zero skips the ray.
    pub gi_second_strength: f32,
    /// Local emitter radius multiplier.
    pub shadow_radius: f32,
    /// Refine partial ray visibility across the flashlight lens.
    pub shadow_filter: bool,
    /// Limit occlusion to the shadowed lamp contribution.
    pub shadow_isolation: bool,
    /// Prefer nearby screen hits, with a ray query for unreliable or missing samples.
    pub reflection_hybrid: bool,
    /// Stabilize reflection radiance using its own depth-validated history.
    pub reflection_temporal: bool,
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
    pub gi_fast_half: bool,
    /// Suppress isolated GI taps across depth boundaries.
    pub gi_edge_guard: bool,
    /// Suppress high-contrast temporal outliers during relighting and camera motion.
    pub history_guard: f32,
    /// Resolve near contacts with a smaller pixel-scaled bias.
    pub contact_fine: bool,
    /// Respond to sustained overload and delay failed quality retries.
    pub budget_guard: bool,
    /// Effect priorities while the GPU budget is below full quality.
    pub budget_profile: u32,
    /// Primary Lighting GPU budget in ms, zero disables this limit.
    pub budget_ms: f32,
    /// Volumetric lights: off, low, high, or high with shadowed sunlight.
    pub volume: u32,
    /// Volumetric scattering density multiplier.
    pub density: f32,
    /// Low mist in the shadowed local-light volume.
    pub ground_mist: f32,
}

impl Default for RayOptions {
    fn default() -> Self {
        Self {
            material_pbr: false,
            npc_geometry: false,
            npc_distance: 6.0,
            dynamic_objects: false,
            geometry_debug: 0,
            gi_dynamic: false,
            gi_surface: false,
            gi_bounces: 1,
            gi_second_strength: 1.0,
            shadow_radius: 1.0,
            shadow_filter: false,
            shadow_isolation: false,
            reflection_hybrid: false,
            reflection_temporal: false,
            roughness: 0.0,
            motion_vectors: false,
            resolution_scale: 1.0,
            checkerboard: false,
            denoiser: false,
            gi_fast_half: false,
            gi_edge_guard: false,
            history_guard: 0.0,
            contact_fine: false,
            budget_guard: false,
            budget_profile: 0,
            budget_ms: 0.0,
            volume: 0,
            density: 1.0,
            ground_mist: 0.0,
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
        if old.material_pbr != next.material_pbr {
            if let Err(e) = self.refresh_material_pipelines() {
                self.ray_options.material_pbr = old.material_pbr;
                log::warn!("Keeping previous deferred material pipelines: {e}");
            }
        }
        self.ray_controller
            .options_changed(next.budget_ms, next.budget_guard || next.budget_profile != 0, self.frame_index);
        let flags = self.visual_flags;
        if old.material_pbr != self.ray_options.material_pbr
            || old.variant(flags) != next.variant(flags)
            || (flags & VISUAL_RT_GI != 0
                && (old.resolution_scale != next.resolution_scale
                    || old.checkerboard != next.checkerboard))
        {
            self.refresh_ray_lighting();
        } else if let Some(history) = &mut self.ray_history {
            history.reset();
        }
    }
}

/// Only structural changes should rebuild lighting. Uniform values such as
/// the filter radius remain live while the same shader is in use.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) struct Variant {
    extra: bool,
    surface: bool,
    hybrid: bool,
    rough: bool,
    motion: bool,
    reactive: bool,
    pub(super) reflection_temporal: bool,
    disk: bool,
    shadow_filter: bool,
    volume: bool,
    debug: bool,
    temporal: bool,
    gather: bool,
}

impl Variant {
    pub(super) fn add_defines(self, vars: &mut Vec<(&'static str, &'static str)>, history: bool) {
        for (name, enabled) in [
            ("rt_gi_extra", self.extra),
            ("rt_gi_surface", self.surface),
            ("rt_hybrid", self.hybrid),
            ("rt_rough", self.rough),
            ("rt_motion_vectors", history && self.motion),
            ("rt_temporal_reactive", history && self.reactive),
            ("rt_disk", self.disk),
            ("rt_shadow_filter", self.shadow_filter),
            ("rt_skip_volume", !self.volume),
            ("rt_geometry_debug", self.debug),
        ] {
            if enabled {
                vars.push((name, "1"));
            }
        }
    }
}

impl RayOptions {
    pub(super) fn bounce_limit(self) -> u32 {
        if self.gi_second_strength > 0.0 {
            self.gi_bounces
        } else {
            self.gi_bounces.min(1)
        }
    }

    pub(super) fn variant(self, flags: u32) -> Variant {
        let gi = flags & VISUAL_RT_GI != 0;
        let reflections = flags & VISUAL_RT_REFLECTIONS != 0;
        let temporal = flags & VISUAL_RT_TEMPORAL != 0;
        Variant {
            extra: gi && (self.gi_dynamic || self.bounce_limit() > 1 || self.gi_surface && self.gi_bounces > 0),
            surface: gi && self.gi_surface && self.gi_bounces > 0,
            hybrid: reflections && self.reflection_hybrid,
            rough: reflections && (self.roughness > 0.0 || self.reflection_hybrid),
            motion: temporal && self.motion_vectors,
            reactive: temporal && flags & VISUAL_RT_TEMPORAL_REACTIVE != 0,
            reflection_temporal: temporal && reflections && self.reflection_temporal,
            disk: self.shadow_radius != 1.0 || self.shadow_isolation,
            shadow_filter: flags & VISUAL_RT_SOFT != 0
                && self.shadow_filter
                && self.shadow_radius > 0.0,
            volume: self.volume != 0,
            debug: self.geometry_debug != 0,
            temporal,
            gather: gi && self.gather_enabled(),
        }
    }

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

#[test]
fn specialize_only_active_expensive_paths() {
    let base = RayOptions::default();
    let mut opt = RayOptions {
        gi_bounces: 2,
        roughness: 1.0,
        motion_vectors: true,
        ..base
    };
    assert_eq!(base.variant(0), opt.variant(0));
    let flags = VISUAL_RT_GI | VISUAL_RT_TEMPORAL | VISUAL_RT_REFLECTIONS;
    let active = opt.variant(flags);
    assert!(active.extra && active.rough && active.motion);
    let mut vars = Vec::new();
    active.add_defines(&mut vars, false);
    assert!(!vars.contains(&("rt_motion_vectors", "1")));
    assert!(vars.contains(&("rt_skip_volume", "1")));
    opt.roughness = 1.5;
    opt.gi_dynamic = true;
    opt.budget_ms = 1.0;
    opt.budget_guard = true;
    assert_eq!(active, opt.variant(flags));
    opt.volume = 1;
    assert_ne!(active, opt.variant(flags));
    let volume = opt.variant(flags);
    for level in [2, 3] {
        opt.volume = level;
        assert_eq!(volume, opt.variant(flags));
    }
    opt.shadow_radius = 2.0;
    assert!(opt.variant(flags).disk);
    opt.denoiser = true;
    assert!(opt.variant(flags).gather);
}

#[test]
fn reactive_filter_needs_history_but_not_object_motion() {
    let opts = RayOptions::default();
    let reactive = VISUAL_RT_TEMPORAL_REACTIVE;
    assert_eq!(opts.variant(0), opts.variant(reactive));
    let temporal = opts.variant(VISUAL_RT_TEMPORAL);
    let filtered = opts.variant(VISUAL_RT_TEMPORAL | reactive);
    assert_ne!(temporal, filtered);
    for (variant, history, enabled) in [
        (temporal, true, false),
        (filtered, false, false),
        (filtered, true, true),
    ] {
        let mut vars = Vec::new();
        variant.add_defines(&mut vars, history);
        assert_eq!(vars.contains(&("rt_temporal_reactive", "1")), enabled);
        assert!(!vars.contains(&("rt_motion_vectors", "1")));
    }
}

#[test]
fn specialize_lens_filter_only_for_soft_shadows_with_nonzero_radius() {
    let base = RayOptions::default();
    let mut opt = RayOptions {
        shadow_filter: true,
        ..base
    };
    assert_eq!(base.variant(0), opt.variant(0));
    assert!(!base.variant(VISUAL_RT_SOFT).shadow_filter);
    for radius in [1.0, 3.0] {
        opt.shadow_radius = radius;
        let mut vars = Vec::new();
        opt.variant(VISUAL_RT_SOFT).add_defines(&mut vars, false);
        assert!(vars.contains(&("rt_shadow_filter", "1")));
    }
    opt.shadow_radius = 0.0;
    assert!(!opt.variant(VISUAL_RT_SOFT).shadow_filter);
}

#[test]
fn hybrid_reflections_specialize_only_with_reflections_and_reuse_the_rough_filter() {
    let base = RayOptions::default();
    let mut opt = RayOptions {
        reflection_hybrid: true,
        ..base
    };
    assert_eq!(base.variant(VISUAL_RT_GI), opt.variant(VISUAL_RT_GI));
    let active = opt.variant(VISUAL_RT_REFLECTIONS);
    assert_ne!(base.variant(VISUAL_RT_REFLECTIONS), active);
    let mut vars = Vec::new();
    active.add_defines(&mut vars, false);
    assert!(vars.contains(&("rt_hybrid", "1")));
    assert!(vars.contains(&("rt_rough", "1")));
    opt.roughness = 1.5;
    assert_eq!(active, opt.variant(VISUAL_RT_REFLECTIONS));
    opt.reflection_hybrid = false;
    let rough_only = opt.variant(VISUAL_RT_REFLECTIONS);
    assert!(rough_only.rough && !rough_only.hybrid);
}

#[test]
fn second_bounce_gain_only_changes_the_secondary_path() {
    let mut opt = RayOptions {
        gi_bounces: 2,
        gi_second_strength: 0.0,
        ..Default::default()
    };
    assert_eq!(opt.bounce_limit(), 1);
    assert!(!opt.variant(VISUAL_RT_GI).extra);
    opt.gi_dynamic = true;
    assert!(opt.variant(VISUAL_RT_GI).extra);
    opt.gi_dynamic = false;
    opt.gi_second_strength = 0.5;
    let active = opt.variant(VISUAL_RT_GI);
    assert!(active.extra);
    opt.gi_second_strength = 2.0;
    assert_eq!(active, opt.variant(VISUAL_RT_GI));
    for n in 0..=1 {
        opt.gi_bounces = n;
        assert_eq!(opt.bounce_limit(), n);
        assert!(!opt.variant(VISUAL_RT_GI).extra);
    }
}

#[test]
fn gi_surface_requires_primary_rays_and_keeps_the_extra_segment_optional() {
    let mut opt = RayOptions::default();
    let base = opt.variant(0);
    opt.gi_surface = true;
    assert_eq!(base, opt.variant(0));
    let active = opt.variant(VISUAL_RT_GI);
    assert!(active.extra && active.surface);
    assert_eq!(opt.bounce_limit(), 1);
    opt.gi_bounces = 0;
    assert!(!opt.variant(VISUAL_RT_GI).surface);
}
#[test]
fn half_gi_omits_only_zero_weight_taps() {
    for size in [1, 2, 7, 540, 960] {
        for pixel in 0..size * 2 {
            let px = (pixel as f32 + 0.5) * 0.5 - 0.5;
            let weights = |first: i32, count: i32| {
                (first..first + count).filter(|&i| i >= 0 && i < size)
                    .map(|i| (i, 1.25 - (i as f32 - px).abs()))
                    .filter(|&(_, w)| w > 0.0).collect::<Vec<_>>()
            };
            let fast = (0..2).filter_map(|offset| {
                let i = (pixel + 1) / 2 - 1 + offset;
                let weight = if offset == 1 - (pixel & 1) { 1.0 } else { 0.5 };
                (i >= 0 && i < size).then_some((i, weight))
            }).collect::<Vec<_>>();
            assert_eq!(weights((px + 0.5).floor() as i32 - 1, 3), fast);
        }
    }
}
