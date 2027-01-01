//! Shader source registry (plan 45 §4.8, stage API-2b).
//!
//! [`crate::shader_files`] resolves WGSL files from a search list
//! (`--shader-dir` → `<root>/gamedata/shaders/gwe/` → `<exe_dir>/shaders/gwe/`
//! → repository `shaders/gwe/`) and [`crate::shader_cache`] keys the compiled
//! SPIR-V by file name / flags / source hash. This module adds an owner-tagged
//! [`Registry`] of *virtual* shader sources so an addon can register a new
//! source or override an existing one per layer:
//!
//! * [`ShaderSourceRegistry::builtin`] registers the canonical WGSL
//!   files of `shaders/gwe/*.wgsl` (keys = file stems: `world`, `skinned`,
//!   `tonemap_quad`, ...) with `layer = shaders/gwe`, no virtual source and the
//!   `hdr` flag the current renderer loads them with (`#if hdr` branch
//!   selected for `scene`, `world`, `details`, `skinned`, `skinned_batch`,
//!   `sky`, `water_xray`, `water_high`, `lighting`).
//! * An addon override is a record with the same key, its own `layer` and
//!   `source = Some(wgsl)`; the registry order (`Order`: order, rank, seq)
//!   is the layer priority — the highest order wins (`ConflictPolicy::Override`
//!   by default, `Deny` where overrides are forbidden).
//! * [`shader_source_value`] projects a record to a patchable [`Value`] map.
//!
//! The resolver, the preprocessor and the cache are untouched: nothing in the
//! frame path reads this registry yet (wiring it into `shader_files` is a
//! later stage).

use gwe_registry::{
    Ctx, HubError, Owner, RegisterOutcome, Registry, RegistryError, RegistryHub, RegistryRef, Value,
};

/// Builtin provider id of the canonical shader files (dogfooding §7.5).
pub const BUILTIN_PROVIDER: &str = "gwe-render";

/// Registry name used in conflict records, traces and patch targets.
pub const REGISTRY_NAME: &str = "render_shaders";

/// VFS layer of the shipped canonical shader files (`gwe/shaders/gwe`).
pub const BUILTIN_LAYER: &str = "shaders/gwe";

/// Canonical shader files of `shaders/gwe/*.wgsl` with the `hdr` flag the
/// current renderer passes to `shader_source` (`#if hdr` branch).
const BUILTIN_SHADERS: &[(&str, bool)] = &[
    ("bullet_fx", false),
    ("cloud_shadow", false),
    ("cloud_sky", false),
    ("cloud_sky_functions", false),
    ("clouds_common", false),
    ("cutaway", false),
    ("cutaway_shadow", false),
    ("details", true),
    ("env", false),
    ("finish_identity", false),
    ("lighting", true),
    ("lightning", false),
    ("local_volume", false),
    ("models_lense_scope", true),
    ("models_scope_glass", true),
    ("multi_lamps", false),
    ("quad", false),
    ("rain", false),
    ("rain_cover", false),
    ("ray_gather", false),
    ("ray_indirect", false),
    ("ray_reflections", false),
    ("ray_temporal", false),
    ("scene", true),
    ("scene_gbuffer", false),
    ("scope_material", false),
    ("seasonal_leaves", false),
    ("shadow", false),
    ("shadow_alpha", false),
    ("shadow_alpha_skinned", false),
    ("shadow_alpha_skinned_batch", false),
    ("shadow_block", false),
    ("shadow_common", false),
    ("shadow_skinned", false),
    ("shadow_skinned_batch", false),
    ("skinned", true),
    ("skinned_batch", true),
    ("skinned_batch_gbuffer", false),
    ("skinned_gbuffer", false),
    ("sky", true),
    ("sky_moon", false),
    ("sky_sampling", false),
    ("sky_stars", false),
    ("sky_twilight", false),
    ("snow_drift", false),
    ("snow_mesh", true),
    ("snow_mesh_gbuffer", false),
    ("snow_mesh_surface", false),
    ("terrain_detail", false),
    ("tonemap_finish", false),
    ("tonemap_quad", false),
    ("ui", false),
    ("water_depth_copy", false),
    ("water_high", true),
    ("water_ice", false),
    ("water_ice_contact", false),
    ("water_sky", false),
    ("water_xray", true),
    ("world", true),
    ("world_gbuffer", false),
];

/// One WGSL source record (plan 45 §4.8): a canonical file or a virtual
/// override of it from a VFS layer.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ShaderSourceDef {
    /// Canonical file name (`world.wgsl`); the registry key.
    pub name: String,
    /// Cache key / stem (`world`) used by `shader_cache`.
    pub key: String,
    /// VFS layer the source comes from (`shaders/gwe`, `addons/<id>`, ...).
    pub layer: String,
    /// Virtual WGSL text; `None` = read the file from [`Self::layer`].
    pub source: Option<String>,
    /// `true` when the renderer loads the file with `#if hdr` selected.
    pub hdr: bool,
}

impl ShaderSourceDef {
    /// True when the record carries a virtual (in-registry) WGSL source.
    pub fn is_virtual(&self) -> bool {
        self.source.is_some()
    }
}

/// Owner-tagged shader source registry (plan 45 §4.8).
#[derive(Clone, Debug)]
pub struct ShaderSourceRegistry {
    sources: Registry<String, ShaderSourceDef>,
}

impl Default for ShaderSourceRegistry {
    fn default() -> Self {
        Self::empty()
    }
}

impl ShaderSourceRegistry {
    /// Empty registry.
    pub fn empty() -> Self {
        Self {
            sources: Registry::new(REGISTRY_NAME),
        }
    }

    /// Registry pre-populated with the canonical shader files (registered
    /// through the same `register_ordered` path addons use).
    pub fn builtin() -> Self {
        let mut out = Self::empty();
        let mut ctx = Ctx::builtin(BUILTIN_PROVIDER);
        let mut priority = -1;
        for (stem, hdr) in BUILTIN_SHADERS {
            // Keep the original override ranks. New sources share the
            // preceding rank, with registration sequence as the tie-break.
            if !matches!(
                *stem,
                "cloud_sky_functions" | "cutaway_shadow" | "local_volume" | "ray_gather" | "ray_indirect"
                | "multi_lamps" | "ray_temporal" | "ray_reflections" | "rain_cover"
                | "models_lense_scope" | "models_scope_glass" | "scope_material" | "seasonal_leaves"
                | "snow_mesh" | "snow_mesh_gbuffer" | "snow_mesh_surface" | "snow_drift"
                | "terrain_detail" | "water_ice_contact" | "water_ice" | "water_sky" | "sky_moon" | "sky_stars" | "sky_twilight"
            ) {
                priority += 1;
            }
            let def = ShaderSourceDef {
                name: format!("{stem}.wgsl"),
                key: (*stem).to_string(),
                layer: BUILTIN_LAYER.to_string(),
                source: None,
                hdr: *hdr,
            };
            let _ = out
                .sources
                .register_ordered(def.name.clone(), def, priority, &mut ctx);
        }
        out
    }

    /// Register (or override) one shader source. The key is the lower-cased
    /// [`ShaderSourceDef::name`]; the record order is the layer priority.
    pub fn register(
        &mut self,
        def: ShaderSourceDef,
        ctx: &mut Ctx,
    ) -> Result<RegisterOutcome, RegistryError> {
        let key = def.name.to_ascii_lowercase();
        self.sources.register(key, def, ctx)
    }

    /// Register a virtual WGSL override of `name` (`world.wgsl`, `world` or
    /// `WORLD.WGSL` all resolve to the same key) from `layer`.
    pub fn register_virtual(
        &mut self,
        name: &str,
        layer: &str,
        wgsl: impl Into<String>,
        hdr: bool,
        order: i32,
        ctx: &mut Ctx,
    ) -> Result<RegisterOutcome, RegistryError> {
        let def = ShaderSourceDef {
            name: canonical_shader_name(name),
            key: shader_stem(name).to_string(),
            layer: layer.to_string(),
            source: Some(wgsl.into()),
            hdr,
        };
        self.sources.register_ordered(def.name.to_ascii_lowercase(), def, order, ctx)
    }

    /// Shader source by name (`world.wgsl`, `world` or `WORLD` —
    /// ASCII case-insensitive, the `.wgsl` suffix is optional).
    pub fn lookup(&self, name: &str) -> Option<&ShaderSourceDef> {
        self.sources.get(&canonical_shader_name(name))
    }

    /// Registered file names in iteration order (ascending `Order`).
    pub fn names(&self) -> Vec<&str> {
        self.sources.iter().map(|(key, _)| key.as_str()).collect()
    }

    /// Number of registered shader sources.
    pub fn len(&self) -> usize {
        self.sources.len()
    }

    /// True when no shader source is registered.
    pub fn is_empty(&self) -> bool {
        self.sources.is_empty()
    }

    /// Owner of a shader source, if registered.
    pub fn owner_of(&self, name: &str) -> Option<&Owner> {
        self.sources
            .get_entry(&canonical_shader_name(name))
            .map(|entry| &entry.owner)
    }

    /// Remove every shader source owned by `owner` (addon scope cleanup).
    pub fn remove_owner(&mut self, owner: &Owner) -> usize {
        self.sources.remove_owner(owner)
    }

    /// Move the registry into a shared [`RegistryHub`] as
    /// `gwe-render.shaders`.
    pub fn into_hub(self, hub: &RegistryHub) -> Result<RegistryRef<Self>, HubError> {
        hub.insert("gwe-render.shaders", self)
    }

    /// Underlying registry.
    pub fn registry(&self) -> &Registry<String, ShaderSourceDef> {
        &self.sources
    }

    /// Mutable access to the underlying registry (conflict policy, `patch`).
    pub fn registry_mut(&mut self) -> &mut Registry<String, ShaderSourceDef> {
        &mut self.sources
    }

    /// Self-consistency check of every record (key/name pair, `.wgsl` suffix,
    /// stem agreement, non-empty layer, non-empty virtual source when set).
    pub fn validate(&self) -> Vec<String> {
        let mut issues = Vec::new();
        for (key, entry) in self.sources.iter() {
            let def = &entry.value;
            if key.as_str() != def.name.to_ascii_lowercase() {
                issues.push(format!(
                    "shader '{key}': key does not match the lower-cased name '{}'",
                    def.name
                ));
            }
            if !def.name.ends_with(".wgsl") || def.name.len() <= ".wgsl".len() {
                issues.push(format!(
                    "shader '{key}': name '{}' is not a '<stem>.wgsl' file name",
                    def.name
                ));
            }
            if def.key != shader_stem(&def.name) {
                issues.push(format!(
                    "shader '{key}': key '{}' is not the stem of '{}'",
                    def.key, def.name
                ));
            }
            if def.layer.is_empty() {
                issues.push(format!("shader '{key}': empty layer"));
            }
            if matches!(&def.source, Some(text) if text.trim().is_empty()) {
                issues.push(format!("shader '{key}': virtual source is empty"));
            }
        }
        issues
    }
}

/// Stem of a shader file name (`world.wgsl` / `world` -> `world`), lower-case.
pub fn shader_stem(name: &str) -> String {
    let lowered = name.trim().to_ascii_lowercase();
    match lowered.strip_suffix(".wgsl") {
        Some(stem) => stem.to_string(),
        None => lowered,
    }
}

/// Canonical registry key of a shader name: lower-case with the `.wgsl`
/// suffix (`world` -> `world.wgsl`).
pub fn canonical_shader_name(name: &str) -> String {
    format!("{}.wgsl", shader_stem(name))
}

/// Project a shader source record to a patchable [`Value`] map (`name`,
/// `key`, `layer`, `hdr`, `virtual`, `source`).
pub fn shader_source_value(def: &ShaderSourceDef) -> Value {
    Value::map([
        ("name", Value::Str(def.name.clone())),
        ("key", Value::Str(def.key.clone())),
        ("layer", Value::Str(def.layer.clone())),
        ("hdr", Value::Bool(def.hdr)),
        ("virtual", Value::Bool(def.is_virtual())),
        (
            "source",
            match &def.source {
                Some(text) => Value::Str(text.clone()),
                None => Value::Null,
            },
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
    fn builtins_cover_the_canonical_shader_files() {
        let reg = ShaderSourceRegistry::builtin();
        assert_eq!(reg.len(), BUILTIN_SHADERS.len());
        let names = reg.names();
        assert_eq!(names.len(), reg.len());
        assert_eq!(names[0], "bullet_fx.wgsl");
        assert_eq!(names.last().copied(), Some("world_gbuffer.wgsl"));
        assert!(!reg.lookup("rain_cover").unwrap().hdr);
        let priority = |name| reg.registry().get_entry(&canonical_shader_name(name)).unwrap().order.order;
        assert_eq!(priority("rain_cover"), priority("rain"));
        assert_eq!(priority("seasonal_leaves"), priority("scene_gbuffer"));
        assert_eq!(priority("terrain_detail"), priority("sky_sampling"));
        assert_eq!(priority("cloud_sky_functions"), priority("cloud_sky"));
        assert_eq!(priority("water_sky"), priority("water_high"));
        assert_eq!(priority("water_ice_contact"), priority("water_high"));
        assert_eq!(priority("water_ice"), priority("water_high"));
        assert_eq!(priority("scene"), 12);
        assert_eq!(priority("world_gbuffer"), 35);
        assert!(names.windows(2).all(|w| w[0] < w[1]), "sorted by key");
        let world = reg.lookup("world").unwrap();
        assert_eq!(world.name, "world.wgsl");
        assert_eq!(world.key, "world");
        assert_eq!(world.layer, BUILTIN_LAYER);
        assert!(world.hdr && !world.is_virtual());
        assert_eq!(reg.lookup("WORLD.WGSL").unwrap().name, "world.wgsl");
        assert!(!reg.lookup("quad").unwrap().hdr);
        assert!(!reg.lookup("tonemap_quad").unwrap().hdr);
        assert!(reg.lookup("water_high").unwrap().hdr);
        assert_eq!(
            reg.owner_of("world.wgsl"),
            Some(&Owner::builtin(BUILTIN_PROVIDER))
        );
        assert!(reg.lookup("nope").is_none());
        assert!(reg.registry().conflicts().is_empty());
        assert!(reg.validate().is_empty(), "{:?}", reg.validate());
    }

    #[test]
    fn virtual_override_and_scope_cleanup() {
        let mut reg = ShaderSourceRegistry::builtin();
        let mut ctx = Ctx::addon(addon());
        assert_eq!(
            reg.register_virtual("world", "addons/test_addon", "// mod", true, 5, &mut ctx)
                .unwrap(),
            RegisterOutcome::ReplacedConflict
        );
        let def = reg.lookup("world.wgsl").unwrap();
        assert!(def.is_virtual());
        assert_eq!(def.layer, "addons/test_addon");
        assert_eq!(def.source.as_deref(), Some("// mod"));
        assert_eq!(reg.len(), BUILTIN_SHADERS.len(), "override replaces the record");
        assert_eq!(reg.owner_of("world"), Some(&Owner::addon(addon())));
        assert_eq!(reg.registry().conflicts().len(), 1);
        // A brand-new virtual source.
        assert_eq!(
            reg.register_virtual("mod_bloom", "addons/test_addon", "// bloom", false, 0, &mut ctx)
                .unwrap(),
            RegisterOutcome::Inserted
        );
        assert_eq!(reg.len(), BUILTIN_SHADERS.len() + 1);
        assert!(reg.validate().is_empty(), "{:?}", reg.validate());
        let scope = Scope::new(Owner::addon(addon()));
        assert_eq!(reg.remove_owner(scope.owner()), 2);
        // The overridden builtin record was transferred to the addon owner and
        // is removed together with the scope (gwe-registry ownership rules).
        assert_eq!(reg.len(), BUILTIN_SHADERS.len() - 1);
        assert!(reg.lookup("mod_bloom").is_none());
        assert!(reg.lookup("world").is_none());
        assert!(reg.lookup("skinned").is_some(), "untouched builtins stay");
    }

    #[test]
    fn deny_policy_and_invalid_records() {
        let mut reg = ShaderSourceRegistry::builtin();
        reg.registry_mut().set_policy(ConflictPolicy::Deny);
        let mut ctx = Ctx::addon(addon());
        let err = reg
            .register_virtual("world", "addons/test_addon", "// mod", true, 0, &mut ctx)
            .unwrap_err();
        assert!(matches!(err, RegistryError::Duplicate { .. }), "{err}");
        let mut bad = Ctx::addon(AddonId::parse("bad_addon").unwrap());
        let _ = reg.register(
            ShaderSourceDef {
                name: "Broken".to_string(),
                key: "not_the_stem".to_string(),
                layer: String::new(),
                source: Some("  ".to_string()),
                hdr: false,
            },
            &mut bad,
        );
        let issues = reg.validate();
        assert_eq!(issues.len(), 4, "{issues:?}");
        assert!(issues.iter().any(|i| i.contains("not a '<stem>.wgsl'")));
        assert!(issues.iter().any(|i| i.contains("is not the stem")));
        assert!(issues.iter().any(|i| i.contains("empty layer")));
        assert!(issues.iter().any(|i| i.contains("virtual source is empty")));
    }
}
