//! Bundle of the `gwe-render` registries (plan 45 section 4.8, stage API-2b).
//!
//! [`RenderRegistries`] groups the nine owner-tagged registries of the crate
//! so the application can create them once, publish them through the
//! [`RegistryHub`] and drop everything an addon registered with a single
//! [`RenderRegistries::remove_owner`] call:
//!
//! | field | type | builtins |
//! |---|---|---|
//! | `materials` | [`MaterialRegistry`] | 6 forward-pipeline material presets |
//! | `shaders` | [`ShaderSourceRegistry`] | canonical WGSL files |
//! | `passes` | [`RenderPassRegistry`] | 11 pass stages of the frame graph |
//! | `postfx` | [`PostFxRegistry`] | 3 built-in visual effects |
//! | `weather` | [`WeatherProfileRegistry`] | 4 weather classes |
//! | `clouds` | [`CloudLayerRegistry`] | 7 cloud profiles |
//! | `water` | [`WaterPresetRegistry`] | 2 water modes |
//! | `fx` | [`FxRegistry`] | 6 bullet / weather FX records |
//! | `views` | [`RenderViewRegistry`] | 3 default render views |
//!
//! The bundle is data only: the renderer, the FrameGraph, the shader resolver
//! and the weather / cloud / water code paths do not read it yet.

use gwe_registry::{Ctx, HubError, Owner, RegistryHub, RegistryRef};

use crate::cloud_registry::CloudLayerRegistry;
use crate::fx_registry::FxRegistry;
use crate::material_registry::MaterialRegistry;
use crate::pass_registry::{PostFxRegistry, RenderPassRegistry};
use crate::shader_registry::ShaderSourceRegistry;
use crate::view_registry::RenderViewRegistry;
use crate::water_registry::WaterPresetRegistry;
use crate::weather_registry::WeatherProfileRegistry;

/// Number of entries per registry of a [`RenderRegistries`] bundle.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct RenderRegistryCounts {
    /// Material presets.
    pub materials: usize,
    /// Shader sources.
    pub shaders: usize,
    /// Render pass descriptors.
    pub passes: usize,
    /// Post effects.
    pub postfx: usize,
    /// Weather profiles.
    pub weather_profiles: usize,
    /// Cloud layer decks.
    pub cloud_layers: usize,
    /// Water presets.
    pub water_presets: usize,
    /// FX records.
    pub fx: usize,
    /// Render views.
    pub views: usize,
}

impl RenderRegistryCounts {
    /// Total number of registered entries across all registries.
    pub fn total(&self) -> usize {
        self.materials
            + self.shaders
            + self.passes
            + self.postfx
            + self.weather_profiles
            + self.cloud_layers
            + self.water_presets
            + self.fx
            + self.views
    }
}

/// Number of entries removed per registry by
/// [`RenderRegistries::remove_owner`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct RenderRegistryRemoved {
    /// Removed material presets.
    pub materials: usize,
    /// Removed shader sources.
    pub shaders: usize,
    /// Removed render passes.
    pub passes: usize,
    /// Removed post effects.
    pub postfx: usize,
    /// Removed weather profiles.
    pub weather_profiles: usize,
    /// Removed cloud layer decks.
    pub cloud_layers: usize,
    /// Removed water presets.
    pub water_presets: usize,
    /// Removed FX records.
    pub fx: usize,
    /// Removed render views.
    pub views: usize,
}

impl RenderRegistryRemoved {
    /// Total number of removed entries.
    pub fn total(&self) -> usize {
        self.materials
            + self.shaders
            + self.passes
            + self.postfx
            + self.weather_profiles
            + self.cloud_layers
            + self.water_presets
            + self.fx
            + self.views
    }
}

/// All render registries of the crate (plan 45 section 4.8).
#[derive(Clone, Debug)]
pub struct RenderRegistries {
    materials: MaterialRegistry,
    shaders: ShaderSourceRegistry,
    passes: RenderPassRegistry,
    postfx: PostFxRegistry,
    weather: WeatherProfileRegistry,
    clouds: CloudLayerRegistry,
    water: WaterPresetRegistry,
    fx: FxRegistry,
    views: RenderViewRegistry,
}

impl Default for RenderRegistries {
    fn default() -> Self {
        Self::empty()
    }
}

impl RenderRegistries {
    /// Empty registries.
    pub fn empty() -> Self {
        Self {
            materials: MaterialRegistry::empty(),
            shaders: ShaderSourceRegistry::empty(),
            passes: RenderPassRegistry::empty(),
            postfx: PostFxRegistry::empty(),
            weather: WeatherProfileRegistry::empty(),
            clouds: CloudLayerRegistry::empty(),
            water: WaterPresetRegistry::empty(),
            fx: FxRegistry::empty(),
            views: RenderViewRegistry::empty(),
        }
    }

    /// Registries pre-populated with all built-in records (dogfooding: the
    /// builtins go through the same registration calls addons use).
    pub fn builtin() -> Self {
        Self {
            materials: MaterialRegistry::builtin(),
            shaders: ShaderSourceRegistry::builtin(),
            passes: RenderPassRegistry::builtin(),
            postfx: PostFxRegistry::builtin(),
            weather: WeatherProfileRegistry::builtin(),
            clouds: CloudLayerRegistry::builtin(),
            water: WaterPresetRegistry::builtin(),
            fx: FxRegistry::builtin(),
            views: RenderViewRegistry::builtin(),
        }
    }

    /// Number of entries per registry.
    pub fn counts(&self) -> RenderRegistryCounts {
        RenderRegistryCounts {
            materials: self.materials.len(),
            shaders: self.shaders.len(),
            passes: self.passes.len(),
            postfx: self.postfx.len(),
            weather_profiles: self.weather.len(),
            cloud_layers: self.clouds.len(),
            water_presets: self.water.len(),
            fx: self.fx.len(),
            views: self.views.len(),
        }
    }

    /// Remove every entry owned by `owner` in all registries (addon scope
    /// cleanup).
    pub fn remove_owner(&mut self, owner: &Owner) -> RenderRegistryRemoved {
        RenderRegistryRemoved {
            materials: self.materials.remove_owner(owner),
            shaders: self.shaders.remove_owner(owner),
            passes: self.passes.remove_owner(owner),
            postfx: self.postfx.remove_owner(owner),
            weather_profiles: self.weather.remove_owner(owner),
            cloud_layers: self.clouds.remove_owner(owner),
            water_presets: self.water.remove_owner(owner),
            fx: self.fx.remove_owner(owner),
            views: self.views.remove_owner(owner),
        }
    }

    /// Move the bundle into a shared [`RegistryHub`] as
    /// `gwe-render.registries`.
    pub fn into_hub(self, hub: &RegistryHub) -> Result<RegistryRef<Self>, HubError> {
        hub.insert("gwe-render.registries", self)
    }

    /// Material registry.
    pub fn materials(&self) -> &MaterialRegistry {
        &self.materials
    }

    /// Mutable material registry.
    pub fn materials_mut(&mut self) -> &mut MaterialRegistry {
        &mut self.materials
    }

    /// Shader source registry.
    pub fn shaders(&self) -> &ShaderSourceRegistry {
        &self.shaders
    }

    /// Mutable shader source registry.
    pub fn shaders_mut(&mut self) -> &mut ShaderSourceRegistry {
        &mut self.shaders
    }

    /// Render pass registry.
    pub fn passes(&self) -> &RenderPassRegistry {
        &self.passes
    }

    /// Mutable render pass registry.
    pub fn passes_mut(&mut self) -> &mut RenderPassRegistry {
        &mut self.passes
    }

    /// Post-effect registry.
    pub fn postfx(&self) -> &PostFxRegistry {
        &self.postfx
    }

    /// Mutable post-effect registry.
    pub fn postfx_mut(&mut self) -> &mut PostFxRegistry {
        &mut self.postfx
    }

    /// Weather profile registry.
    pub fn weather(&self) -> &WeatherProfileRegistry {
        &self.weather
    }

    /// Mutable weather profile registry.
    pub fn weather_mut(&mut self) -> &mut WeatherProfileRegistry {
        &mut self.weather
    }

    /// Cloud layer registry.
    pub fn clouds(&self) -> &CloudLayerRegistry {
        &self.clouds
    }

    /// Mutable cloud layer registry.
    pub fn clouds_mut(&mut self) -> &mut CloudLayerRegistry {
        &mut self.clouds
    }

    /// Water preset registry.
    pub fn water(&self) -> &WaterPresetRegistry {
        &self.water
    }

    /// Mutable water preset registry.
    pub fn water_mut(&mut self) -> &mut WaterPresetRegistry {
        &mut self.water
    }

    /// FX registry.
    pub fn fx(&self) -> &FxRegistry {
        &self.fx
    }

    /// Mutable FX registry.
    pub fn fx_mut(&mut self) -> &mut FxRegistry {
        &mut self.fx
    }

    /// Render view registry.
    pub fn views(&self) -> &RenderViewRegistry {
        &self.views
    }

    /// Mutable render view registry.
    pub fn views_mut(&mut self) -> &mut RenderViewRegistry {
        &mut self.views
    }

    /// Validation of every registry, including the cross-registry shader
    /// references (materials, post effects and FX records must name a
    /// registered shader source). An empty vector means the bundle is
    /// consistent.
    pub fn validate(&self) -> Vec<String> {
        let mut issues = Vec::new();
        issues.extend(self.materials.validate());
        issues.extend(self.materials.validate_shaders(&self.shaders));
        issues.extend(self.shaders.validate());
        issues.extend(self.passes.validate());
        issues.extend(self.postfx.validate());
        issues.extend(self.postfx.validate_shaders(&self.shaders));
        issues.extend(self.weather.validate());
        issues.extend(self.clouds.validate());
        issues.extend(self.water.validate());
        issues.extend(self.fx.validate());
        issues.extend(self.fx.validate_shaders(&self.shaders));
        issues.extend(self.views.validate());
        issues
    }

    /// Register the built-in records of every registry through a shared
    /// context of the built-in provider (`Owner::Builtin("gwe-render")`).
    pub fn builtin_ctx() -> Ctx {
        Ctx::builtin(crate::material_registry::BUILTIN_PROVIDER)
    }
}

#[cfg(test)]
mod tests {
    use gwe_registry::{AddonId, Ctx, Owner, Scope};

    use super::*;
    use crate::fx_registry::FxDef;
    use crate::pass_registry::{PostFxDef, RenderPassDef};
    use crate::shader_registry::ShaderSourceRegistry;
    use crate::view_registry::ViewDef;
    use crate::weather_registry::WeatherProfileDef;

    fn addon() -> AddonId {
        AddonId::parse("test_addon").unwrap()
    }

    #[test]
    fn builtin_bundle_counts_and_validation() {
        let reg = RenderRegistries::builtin();
        let counts = reg.counts();
        assert_eq!(counts.materials, 6);
        assert_eq!(counts.shaders, ShaderSourceRegistry::builtin().len());
        assert_eq!(counts.passes, 11);
        assert_eq!(counts.postfx, 3);
        assert_eq!(counts.weather_profiles, 4);
        assert_eq!(counts.cloud_layers, 7);
        assert_eq!(counts.water_presets, 2);
        assert_eq!(counts.fx, 6);
        assert_eq!(counts.views, 3);
        assert_eq!(counts.total(), 42 + counts.shaders);
        assert!(reg.validate().is_empty(), "{:?}", reg.validate());
        let empty = RenderRegistries::empty();
        assert_eq!(empty.counts(), RenderRegistryCounts::default());
        assert_eq!(empty.counts().total(), 0);
        assert!(empty.validate().is_empty());
        // A dangling shader reference is caught by the cross-registry check.
        let mut broken = RenderRegistries::builtin();
        let mut ctx = Ctx::addon(addon());
        let _ = broken.shaders_mut().register(
            crate::shader_registry::ShaderSourceDef {
                name: "mod_only.wgsl".to_string(),
                key: "mod_only".to_string(),
                layer: "addons/test_addon".to_string(),
                source: Some("// mod".to_string()),
                hdr: false,
            },
            &mut ctx,
        );
        let mut material = broken.materials().lookup("world_opaque").unwrap().clone();
        material.name = "mod_material".to_string();
        material.shader = "mod_missing.wgsl".to_string();
        let _ = broken.materials_mut().register(material, &mut ctx);
        let issues = broken.validate();
        assert_eq!(issues.len(), 1, "{issues:?}");
        assert!(issues[0].contains("mod_missing.wgsl"));
    }

    #[test]
    fn bundle_remove_owner_drops_every_addon_record() {
        let mut reg = RenderRegistries::builtin();
        let before = reg.counts();
        let mut ctx = Ctx::addon(addon());
        let mut material = reg.materials().lookup("world_opaque").unwrap().clone();
        material.name = "mod_mat".to_string();
        let _ = reg.materials_mut().register(material, &mut ctx).unwrap();
        let _ = reg
            .shaders_mut()
            .register_virtual("mod_fx", "addons/test_addon", "// fx", false, 0, &mut ctx)
            .unwrap();
        let _ = reg
            .passes_mut()
            .register(
                RenderPassDef {
                    id: "mod_pass".to_string(),
                    stage: "composite".to_string(),
                    order: 85,
                    reads: vec!["hdr".to_string()],
                    writes: vec!["ldr".to_string()],
                    depth_write: false,
                    enabled: true,
                },
                &mut ctx,
            )
            .unwrap();
        let _ = reg
            .postfx_mut()
            .register(
                PostFxDef {
                    id: "mod_fx".to_string(),
                    stage: "composite".to_string(),
                    shader: "quad.wgsl".to_string(),
                    order: 110,
                    enabled: true,
                    params: Default::default(),
                },
                &mut ctx,
            )
            .unwrap();
        let _ = reg
            .weather_mut()
            .register(
                WeatherProfileDef {
                    name: "mod_weather".to_string(),
                    weight: 0.0,
                    hold_secs: 10.0,
                    blend_secs: 1.0,
                    cloud_kind: crate::clouds::CloudProfileKind::Stratus,
                    rain: false,
                },
                &mut ctx,
            )
            .unwrap();
        let mut deck = reg.clouds().lookup("clear").unwrap().clone();
        deck.name = "mod_deck".to_string();
        let _ = reg.clouds_mut().register(deck, &mut ctx).unwrap();
        let mut preset = reg.water().lookup("xray").unwrap().clone();
        preset.name = "mod_water".to_string();
        preset.intensity = 0.75;
        let _ = reg.water_mut().register(preset, &mut ctx).unwrap();
        let _ = reg
            .fx_mut()
            .register(
                FxDef {
                    id: "mod_fx".to_string(),
                    kind: "tracer".to_string(),
                    shader: "bullet_fx.wgsl".to_string(),
                    lifetime: Some(0.2),
                    size: None,
                    color: None,
                    enabled: true,
                },
                &mut ctx,
            )
            .unwrap();
        let _ = reg
            .views_mut()
            .register(
                ViewDef {
                    id: 8,
                    name: "mod_view".to_string(),
                    title: "ModView".to_string(),
                    priority: crate::view::ViewPriority::Low,
                    frame_interval: 4,
                    resolution_scale: 0.5,
                    layer_mask: 1,
                    lod_bias: 0.0,
                    max_distance: 30.0,
                    swapchain: false,
                    offscreen: Some((64, 64)),
                },
                &mut ctx,
            )
            .unwrap();
        let scope = Scope::new(Owner::addon(addon()));
        let removed = reg.remove_owner(scope.owner());
        assert_eq!(removed.materials, 1);
        assert_eq!(removed.shaders, 1);
        assert_eq!(removed.passes, 1);
        assert_eq!(removed.postfx, 1);
        assert_eq!(removed.weather_profiles, 1);
        assert_eq!(removed.cloud_layers, 1);
        assert_eq!(removed.water_presets, 1);
        assert_eq!(removed.fx, 1);
        assert_eq!(removed.views, 1);
        assert_eq!(removed.total(), 9);
        assert_eq!(reg.counts(), before);
        assert!(reg.materials().lookup("mod_mat").is_none());
        assert!(reg.shaders().lookup("mod_fx").is_none());
        assert!(reg.views().lookup("mod_view").is_none());
        assert!(reg.validate().is_empty(), "{:?}", reg.validate());
        // The built-in provider context is the crate builtin owner.
        let _ = RenderRegistries::builtin_ctx();
        assert!(ShaderSourceRegistry::builtin().lookup("rain_cover").is_some());
    }
}
