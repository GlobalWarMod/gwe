//! Render pass and post-effect registries (plan 45 section 4.8, stage API-2b).
//!
//! [`crate::framegraph`] builds the pass graph per view and per frame; the
//! renderer owns the real passes (`ViewPass`: shadow, scene, gbuffer,
//! lighting, sky, water depth, transparent, water, composite, ui, present).
//! This module describes those stages as data so addons can register,
//! override or patch descriptors with owners, order and conflict policy:
//!
//! * [`RenderPassRegistry::builtin`] registers the **11** built-in pass stages
//!   of the current graph with the logical resources they read and write
//!   (derived from the `PassNode` attachments and `reads`/`writes` lists the
//!   renderer builds) in pipeline order (`shadow` 0 ... `present` 100).
//! * [`PostFxRegistry::builtin`] registers the **3** built-in visual effects:
//!   `weather_visual` (height fog / wetness / rain layers, `env.wgsl`,
//!   in-shader stage), `cutaway` (cutaway occlusion, `cutaway.wgsl`,
//!   in-shader stage) and `tonemap` (tone-mapping quad of the composite pass,
//!   `tonemap_quad.wgsl`) with the values of `WeatherVisualSettings::default`,
//!   `CutawaySettings::default` and `TonemapSettings::default`.
//! * [`render_pass_value`] / [`post_fx_value`] project a record to a patchable
//!   [`Value`] map.
//!
//! Both registries are descriptors only: the FrameGraph is not rewritten and
//! nothing in the frame path reads them yet (inserting real passes into the
//! graph is a later stage).

use std::collections::BTreeMap;

use gwe_registry::{
    Ctx, HubError, Owner, RegisterOutcome, Registry, RegistryError, RegistryHub, RegistryRef, Value,
};

use crate::cutaway::CutawaySettings;
use crate::shader_registry::ShaderSourceRegistry;
use crate::shadow::TonemapSettings;
use crate::weather_visual::WeatherVisualSettings;

/// Builtin provider id of the built-in render data (dogfooding section 7.5).
pub const BUILTIN_PROVIDER: &str = "gwe-render";

/// Registry name of the pass descriptors (conflict records, patch targets).
pub const PASS_REGISTRY_NAME: &str = "render_passes";

/// Registry name of the post effects (conflict records, patch targets).
pub const POSTFX_REGISTRY_NAME: &str = "render_postfx";

/// One render pass descriptor (plan 45 section 4.8): the pipeline stage it
/// belongs to, its position, the logical resources it reads and writes and
/// the enable flag.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RenderPassDef {
    /// Unique lower-case pass id (`scene`, `my_mod_bloom`, ...).
    pub id: String,
    /// Pipeline stage the pass belongs to (`shadow`, `scene`, `gbuffer`,
    /// `lighting`, `sky`, `water_depth`, `transparent`, `water`, `composite`,
    /// `ui`, `present`; addon passes name the stage they attach to).
    pub stage: String,
    /// Position in the pipeline (ascending; higher runs later).
    pub order: i32,
    /// Logical resources read by the pass (`shadow_maps`, `depth`, `hdr`, ...).
    pub reads: Vec<String>,
    /// Logical resources written by the pass (`hdr`, `ldr`, `depth`, ...).
    pub writes: Vec<String>,
    /// `true` when the pass writes its depth attachment.
    pub depth_write: bool,
    /// Enable flag (a disabled pass is skipped by consumers).
    pub enabled: bool,
}

/// Built-in pass stages: `(stage, reads, writes, depth_write)` in pipeline
/// order. Resource names are logical: `shadow_maps`, `depth`, `g0`..`g2`,
/// `hdr` (HDR scene target), `linear_depth` (depth copy of the `high` water
/// shader), `ldr` (composited output) and `swapchain`.
const BUILTIN_PASSES: &[(&str, &[&str], &[&str], bool)] = &[
    ("shadow", &[], &["shadow_maps"], true),
    ("scene", &["shadow_maps"], &["hdr", "depth"], true),
    ("gbuffer", &[], &["g0", "g1", "g2", "depth"], true),
    (
        "lighting",
        &["g0", "g1", "g2", "depth", "shadow_maps"],
        &["hdr"],
        false,
    ),
    ("sky", &["depth"], &["hdr"], false),
    ("water_depth", &["depth"], &["linear_depth"], false),
    ("transparent", &["depth", "shadow_maps"], &["hdr"], false),
    ("water", &["depth", "linear_depth"], &["hdr"], false),
    ("composite", &["hdr"], &["ldr"], false),
    ("ui", &["ldr"], &["ldr"], false),
    ("present", &["ldr"], &["swapchain"], false),
];

/// Owner-tagged render pass registry (plan 45 section 4.8).
#[derive(Clone, Debug)]
pub struct RenderPassRegistry {
    passes: Registry<String, RenderPassDef>,
}

impl Default for RenderPassRegistry {
    fn default() -> Self {
        Self::empty()
    }
}

impl RenderPassRegistry {
    /// Empty registry.
    pub fn empty() -> Self {
        Self {
            passes: Registry::new(PASS_REGISTRY_NAME),
        }
    }

    /// Registry pre-populated with the 11 built-in pass stages (registered
    /// through the same `register_ordered` path addons use).
    pub fn builtin() -> Self {
        let mut out = Self::empty();
        let mut ctx = Ctx::builtin(BUILTIN_PROVIDER);
        for (index, (stage, reads, writes, depth_write)) in BUILTIN_PASSES.iter().enumerate() {
            let order = (index as i32) * 10;
            let def = RenderPassDef {
                id: (*stage).to_string(),
                stage: (*stage).to_string(),
                order,
                reads: reads.iter().map(|r| (*r).to_string()).collect(),
                writes: writes.iter().map(|w| (*w).to_string()).collect(),
                depth_write: *depth_write,
                enabled: true,
            };
            let _ = out
                .passes
                .register_ordered(def.id.clone(), def, order, &mut ctx);
        }
        out
    }

    /// Register (or override) one pass descriptor; the record order follows
    /// [`RenderPassDef::order`]. The key is the lower-cased id.
    pub fn register(
        &mut self,
        def: RenderPassDef,
        ctx: &mut Ctx,
    ) -> Result<RegisterOutcome, RegistryError> {
        let key = def.id.to_ascii_lowercase();
        let order = def.order;
        self.passes.register_ordered(key, def, order, ctx)
    }

    /// Pass descriptor by id (ASCII case-insensitive).
    pub fn lookup(&self, id: &str) -> Option<&RenderPassDef> {
        self.passes.get(&id.to_ascii_lowercase())
    }

    /// Ids of the enabled passes in pipeline order.
    pub fn enabled_ids(&self) -> Vec<&str> {
        self.passes
            .iter()
            .filter(|(_, entry)| entry.value.enabled)
            .map(|(key, _)| key.as_str())
            .collect()
    }

    /// Number of registered passes.
    pub fn len(&self) -> usize {
        self.passes.len()
    }

    /// True when no pass is registered.
    pub fn is_empty(&self) -> bool {
        self.passes.is_empty()
    }

    /// Owner of a pass entry, if registered.
    pub fn owner_of(&self, id: &str) -> Option<&Owner> {
        self.passes
            .get_entry(&id.to_ascii_lowercase())
            .map(|entry| &entry.owner)
    }

    /// Remove every pass owned by `owner` (addon scope cleanup).
    pub fn remove_owner(&mut self, owner: &Owner) -> usize {
        self.passes.remove_owner(owner)
    }

    /// Move the registry into a shared [`RegistryHub`] as `gwe-render.passes`.
    pub fn into_hub(self, hub: &RegistryHub) -> Result<RegistryRef<Self>, HubError> {
        hub.insert("gwe-render.passes", self)
    }

    /// Underlying registry.
    pub fn registry(&self) -> &Registry<String, RenderPassDef> {
        &self.passes
    }

    /// Mutable access to the underlying registry (conflict policy, `patch`).
    pub fn registry_mut(&mut self) -> &mut Registry<String, RenderPassDef> {
        &mut self.passes
    }

    /// Graph reference check of every record: a lower-case id, a known stage
    /// name, non-empty resource names and every read resource produced by an
    /// earlier enabled pass. An empty vector means the graph is consistent.
    pub fn validate(&self) -> Vec<String> {
        let mut issues = Vec::new();
        for (key, entry) in self.passes.iter() {
            let def = &entry.value;
            if def.id.is_empty() || def.id != def.id.to_ascii_lowercase() {
                issues.push(format!("pass '{key}': id must be lower-case and non-empty"));
            }
            if key.as_str() != def.id {
                issues.push(format!(
                    "pass '{key}': key does not match the id '{}'",
                    def.id
                ));
            }
            if !BUILTIN_PASSES.iter().any(|(stage, ..)| *stage == def.stage) {
                issues.push(format!(
                    "pass '{key}': unknown stage '{}' (expected one of the built-in stages)",
                    def.stage
                ));
            }
            for resource in def.reads.iter().chain(def.writes.iter()) {
                if resource.is_empty() {
                    issues.push(format!("pass '{key}': empty resource name"));
                }
            }
            for resource in &def.reads {
                let produced = self.passes.iter().any(|(_, other)| {
                    other.value.id != def.id
                        && other.value.enabled
                        && other.value.order < def.order
                        && other.value.writes.iter().any(|w| w == resource)
                });
                if !produced {
                    issues.push(format!(
                        "pass '{key}': reads '{resource}' that no earlier enabled pass writes"
                    ));
                }
            }
        }
        issues
    }
}

/// One post-effect descriptor (plan 45 section 4.8).
#[derive(Clone, Debug, PartialEq)]
pub struct PostFxDef {
    /// Unique lower-case effect id (`tonemap`, `my_mod_bloom`, ...).
    pub id: String,
    /// Where the effect is applied: `composite` (full-screen after the scene
    /// passes) or `material` (inside the scene / world shaders).
    pub stage: String,
    /// Canonical WGSL shader file of the effect (`tonemap_quad.wgsl`).
    pub shader: String,
    /// Effect order (ascending; higher is applied later).
    pub order: i32,
    /// Enable flag.
    pub enabled: bool,
    /// Numeric parameters (sorted by name for determinism).
    pub params: BTreeMap<String, f32>,
}

/// Stages a post effect may declare.
const POSTFX_STAGES: &[&str] = &["material", "composite"];

/// Owner-tagged post-effect registry (plan 45 section 4.8).
#[derive(Clone, Debug)]
pub struct PostFxRegistry {
    effects: Registry<String, PostFxDef>,
}

impl Default for PostFxRegistry {
    fn default() -> Self {
        Self::empty()
    }
}

impl PostFxRegistry {
    /// Empty registry.
    pub fn empty() -> Self {
        Self {
            effects: Registry::new(POSTFX_REGISTRY_NAME),
        }
    }

    /// Registry pre-populated with the built-in effects (`weather_visual`,
    /// `cutaway`, `tonemap`) with the defaults of the crate types they
    /// describe.
    pub fn builtin() -> Self {
        let mut out = Self::empty();
        let mut ctx = Ctx::builtin(BUILTIN_PROVIDER);
        let visual = WeatherVisualSettings::default();
        let cutaway = CutawaySettings::default();
        let tonemap = TonemapSettings::default();

        let mut visual_params = BTreeMap::new();
        visual_params.insert("wetness".to_string(), visual.wetness);
        visual_params.insert("rain_layers".to_string(), f32::from(visual.rain_layers));
        visual_params.insert("fog_density".to_string(), visual.fog.density);
        visual_params.insert("fog_falloff".to_string(), visual.fog.falloff);
        visual_params.insert("wind_gust_factor".to_string(), visual.wind_gust_factor);
        let mut cutaway_params = BTreeMap::new();
        cutaway_params.insert("mode".to_string(), cutaway.mode.code());
        cutaway_params.insert("alpha".to_string(), cutaway.alpha);
        cutaway_params.insert("radius".to_string(), cutaway.radius);
        let mut tonemap_params = BTreeMap::new();
        tonemap_params.insert("exposure".to_string(), tonemap.exposure);
        tonemap_params.insert("mode".to_string(), tonemap.mode.code());

        let builtins = [
            PostFxDef {
                id: "weather_visual".to_string(),
                stage: "material".to_string(),
                shader: "env.wgsl".to_string(),
                order: 0,
                enabled: visual.active(),
                params: visual_params,
            },
            PostFxDef {
                id: "cutaway".to_string(),
                stage: "material".to_string(),
                shader: "cutaway.wgsl".to_string(),
                order: 10,
                enabled: cutaway.enabled,
                params: cutaway_params,
            },
            PostFxDef {
                id: "tonemap".to_string(),
                stage: "composite".to_string(),
                shader: "tonemap_quad.wgsl".to_string(),
                order: 100,
                enabled: true,
                params: tonemap_params,
            },
        ];
        for def in builtins {
            let order = def.order;
            let key = def.id.clone();
            let _ = out.effects.register_ordered(key, def, order, &mut ctx);
        }
        out
    }

    /// Register (or override) one post effect; the record order follows
    /// [`PostFxDef::order`]. The key is the lower-cased id.
    pub fn register(
        &mut self,
        def: PostFxDef,
        ctx: &mut Ctx,
    ) -> Result<RegisterOutcome, RegistryError> {
        let key = def.id.to_ascii_lowercase();
        let order = def.order;
        self.effects.register_ordered(key, def, order, ctx)
    }

    /// Post effect by id (ASCII case-insensitive).
    pub fn lookup(&self, id: &str) -> Option<&PostFxDef> {
        self.effects.get(&id.to_ascii_lowercase())
    }

    /// Ids of the enabled effects in application order.
    pub fn enabled_ids(&self) -> Vec<&str> {
        self.effects
            .iter()
            .filter(|(_, entry)| entry.value.enabled)
            .map(|(key, _)| key.as_str())
            .collect()
    }

    /// Number of registered effects.
    pub fn len(&self) -> usize {
        self.effects.len()
    }

    /// True when no effect is registered.
    pub fn is_empty(&self) -> bool {
        self.effects.is_empty()
    }

    /// Owner of an effect entry, if registered.
    pub fn owner_of(&self, id: &str) -> Option<&Owner> {
        self.effects
            .get_entry(&id.to_ascii_lowercase())
            .map(|entry| &entry.owner)
    }

    /// Remove every effect owned by `owner` (addon scope cleanup).
    pub fn remove_owner(&mut self, owner: &Owner) -> usize {
        self.effects.remove_owner(owner)
    }

    /// Move the registry into a shared [`RegistryHub`] as
    /// `gwe-render.postfx`.
    pub fn into_hub(self, hub: &RegistryHub) -> Result<RegistryRef<Self>, HubError> {
        hub.insert("gwe-render.postfx", self)
    }

    /// Underlying registry.
    pub fn registry(&self) -> &Registry<String, PostFxDef> {
        &self.effects
    }

    /// Mutable access to the underlying registry (conflict policy, `patch`).
    pub fn registry_mut(&mut self) -> &mut Registry<String, PostFxDef> {
        &mut self.effects
    }

    /// Self-consistency check of every record (lower-case id, known stage,
    /// `.wgsl` shader key, lower-case finite parameters).
    pub fn validate(&self) -> Vec<String> {
        let mut issues = Vec::new();
        for (key, entry) in self.effects.iter() {
            let def = &entry.value;
            if def.id.is_empty() || def.id != def.id.to_ascii_lowercase() {
                issues.push(format!("postfx '{key}': id must be lower-case and non-empty"));
            }
            if key.as_str() != def.id {
                issues.push(format!(
                    "postfx '{key}': key does not match the id '{}'",
                    def.id
                ));
            }
            if !POSTFX_STAGES.contains(&def.stage.as_str()) {
                issues.push(format!(
                    "postfx '{key}': unknown stage '{}' (expected 'material' or 'composite')",
                    def.stage
                ));
            }
            if !def.shader.ends_with(".wgsl") || def.shader.len() <= ".wgsl".len() {
                issues.push(format!(
                    "postfx '{key}': shader '{}' is not a '<name>.wgsl' key",
                    def.shader
                ));
            }
            for (param, value) in &def.params {
                if param.is_empty() || param != &param.to_ascii_lowercase() {
                    issues.push(format!(
                        "postfx '{key}': parameter '{param}' must be lower-case"
                    ));
                }
                if !value.is_finite() {
                    issues.push(format!("postfx '{key}': parameter '{param}' is not finite"));
                }
            }
        }
        issues
    }

    /// Reference check: every [`PostFxDef::shader`] must be a shader source
    /// known to `shaders` (built-in or registered).
    pub fn validate_shaders(&self, shaders: &ShaderSourceRegistry) -> Vec<String> {
        let mut issues = Vec::new();
        for (key, entry) in self.effects.iter() {
            if shaders.lookup(&entry.value.shader).is_none() {
                issues.push(format!(
                    "postfx '{key}': shader '{}' is not a registered shader source",
                    entry.value.shader
                ));
            }
        }
        issues
    }
}

/// Project a pass descriptor to a patchable [`Value`] map (`id`, `stage`,
/// `order`, `reads`, `writes`, `depth_write`, `enabled`).
pub fn render_pass_value(def: &RenderPassDef) -> Value {
    Value::map([
        ("id", Value::Str(def.id.clone())),
        ("stage", Value::Str(def.stage.clone())),
        ("order", Value::Int(i64::from(def.order))),
        (
            "reads",
            Value::List(def.reads.iter().cloned().map(Value::Str).collect()),
        ),
        (
            "writes",
            Value::List(def.writes.iter().cloned().map(Value::Str).collect()),
        ),
        ("depth_write", Value::Bool(def.depth_write)),
        ("enabled", Value::Bool(def.enabled)),
    ])
}

/// Project a post effect to a patchable [`Value`] map (`id`, `stage`,
/// `shader`, `order`, `enabled`, `params`).
pub fn post_fx_value(def: &PostFxDef) -> Value {
    Value::map([
        ("id", Value::Str(def.id.clone())),
        ("stage", Value::Str(def.stage.clone())),
        ("shader", Value::Str(def.shader.clone())),
        ("order", Value::Int(i64::from(def.order))),
        ("enabled", Value::Bool(def.enabled)),
        (
            "params",
            Value::map(
                def.params
                    .iter()
                    .map(|(key, value)| (key.clone(), Value::Float(f64::from(*value)))),
            ),
        ),
    ])
}

#[cfg(test)]
mod tests {
    use gwe_registry::{AddonId, ConflictPolicy, Ctx, Owner, RegistryError, Scope};

    use super::*;

    fn addon() -> AddonId {
        AddonId::parse("test_addon").unwrap()
    }

    #[test]
    fn builtins_cover_eleven_pass_stages_in_pipeline_order() {
        let reg = RenderPassRegistry::builtin();
        assert_eq!(reg.len(), 11);
        assert_eq!(
            reg.enabled_ids(),
            vec![
                "shadow",
                "scene",
                "gbuffer",
                "lighting",
                "sky",
                "water_depth",
                "transparent",
                "water",
                "composite",
                "ui",
                "present"
            ]
        );
        let shadow = reg.lookup("shadow").unwrap();
        assert_eq!(shadow.order, 0);
        assert!(shadow.reads.is_empty() && shadow.depth_write);
        assert_eq!(shadow.writes, vec!["shadow_maps".to_string()]);
        let lighting = reg.lookup("lighting").unwrap();
        assert_eq!(lighting.order, 30);
        assert!(!lighting.depth_write);
        assert_eq!(lighting.reads.len(), 5);
        let water = reg.lookup("WATER").unwrap();
        assert_eq!(water.order, 70);
        assert!(water.reads.iter().any(|r| r == "linear_depth"));
        assert_eq!(reg.lookup("present").unwrap().order, 100);
        assert_eq!(reg.lookup("nope"), None);
        assert_eq!(
            reg.owner_of("scene"),
            Some(&Owner::builtin(BUILTIN_PROVIDER))
        );
        assert!(reg.validate().is_empty(), "{:?}", reg.validate());
    }

    #[test]
    fn builtins_cover_three_post_effects_with_real_defaults() {
        let reg = PostFxRegistry::builtin();
        assert_eq!(reg.len(), 3);
        // Only the composite tone map is enabled by default: the weather
        // visual and cutaway defaults are off (bit-identical frame).
        assert_eq!(reg.enabled_ids(), vec!["tonemap"]);
        let tonemap = reg.lookup("tonemap").unwrap();
        assert_eq!(tonemap.stage, "composite");
        assert_eq!(tonemap.shader, "tonemap_quad.wgsl");
        assert_eq!(tonemap.order, 100);
        assert_eq!(tonemap.params.get("exposure"), Some(&1.0));
        assert_eq!(tonemap.params.get("mode"), Some(&0.0));
        let cutaway = reg.lookup("cutaway").unwrap();
        assert_eq!(cutaway.stage, "material");
        assert_eq!(cutaway.shader, "cutaway.wgsl");
        assert!(!cutaway.enabled);
        assert_eq!(cutaway.params.get("alpha"), Some(&0.75));
        assert_eq!(cutaway.params.get("radius"), Some(&1.5));
        let visual = reg.lookup("weather_visual").unwrap();
        assert_eq!(visual.shader, "env.wgsl");
        assert_eq!(visual.params.get("wetness"), Some(&0.0));
        assert_eq!(visual.params.get("fog_density"), Some(&0.004));
        assert_eq!(visual.params.get("rain_layers"), Some(&1.0));
        assert!(!visual.enabled);
        assert!(reg.lookup("nope").is_none());
        assert!(reg.validate().is_empty(), "{:?}", reg.validate());
    }

    #[test]
    fn addon_pass_and_effect_are_removed_with_the_scope() {
        let mut passes = RenderPassRegistry::builtin();
        let mut effects = PostFxRegistry::builtin();
        let mut ctx = Ctx::addon(addon());
        assert_eq!(
            passes
                .register(
                    RenderPassDef {
                        id: "my_mod_bloom".to_string(),
                        stage: "composite".to_string(),
                        order: 85,
                        reads: vec!["hdr".to_string()],
                        writes: vec!["ldr".to_string()],
                        depth_write: false,
                        enabled: true,
                    },
                    &mut ctx,
                )
                .unwrap(),
            RegisterOutcome::Inserted
        );
        assert_eq!(passes.len(), 12);
        assert!(passes.enabled_ids().contains(&"my_mod_bloom"));
        assert!(passes.validate().is_empty(), "{:?}", passes.validate());
        assert_eq!(
            effects
                .register(
                    PostFxDef {
                        id: "my_mod_bloom".to_string(),
                        stage: "composite".to_string(),
                        shader: "quad.wgsl".to_string(),
                        order: 110,
                        enabled: true,
                        params: BTreeMap::new(),
                    },
                    &mut ctx,
                )
                .unwrap(),
            RegisterOutcome::Inserted
        );
        assert_eq!(effects.len(), 4);
        assert_eq!(effects.enabled_ids(), vec!["tonemap", "my_mod_bloom"]);
        assert!(effects.validate().is_empty(), "{:?}", effects.validate());
        assert!(effects.validate_shaders(&ShaderSourceRegistry::builtin()).is_empty());
        let scope = Scope::new(Owner::addon(addon()));
        assert_eq!(passes.remove_owner(scope.owner()), 1);
        assert_eq!(effects.remove_owner(scope.owner()), 1);
        assert_eq!(passes.len(), 11);
        assert_eq!(effects.len(), 3);
        assert!(passes.lookup("my_mod_bloom").is_none());
    }

    #[test]
    fn override_deny_and_graph_validation() {
        let mut reg = RenderPassRegistry::builtin();
        let mut ctx = Ctx::addon(addon());
        let mut copy = reg.lookup("sky").unwrap().clone();
        copy.enabled = false;
        assert_eq!(
            reg.register(copy.clone(), &mut ctx).unwrap(),
            RegisterOutcome::ReplacedConflict
        );
        assert!(!reg.lookup("sky").unwrap().enabled);
        assert_eq!(reg.registry().conflicts().len(), 1);
        reg.registry_mut().set_policy(ConflictPolicy::Deny);
        let err = reg
            .register(copy, &mut Ctx::addon(AddonId::parse("other").unwrap()))
            .unwrap_err();
        assert!(matches!(err, RegistryError::Duplicate { .. }), "{err}");
        // A pass that reads a resource nobody produces and a bad stage.
        let mut broken = RenderPassRegistry::builtin();
        let mut bad_ctx = Ctx::addon(addon());
        let _ = broken.register(
            RenderPassDef {
                id: "ghost".to_string(),
                stage: "post_magic".to_string(),
                order: 200,
                reads: vec!["nonexistent_target".to_string()],
                writes: vec!["ghost_out".to_string()],
                depth_write: false,
                enabled: true,
            },
            &mut bad_ctx,
        );
        let issues = broken.validate();
        assert_eq!(issues.len(), 2, "{issues:?}");
        assert!(issues.iter().any(|i| i.contains("unknown stage")));
        assert!(issues.iter().any(|i| i.contains("no earlier enabled pass writes")));
    }
}
