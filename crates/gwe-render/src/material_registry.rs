//! Material registry (plan 45 §4.8, stage API-2b).
//!
//! `gwe-render` has no material *table* of its own: level materials arrive as
//! [`crate::world::MaterialBatch`] records (blend mode, lightmap / detail
//! slots, bump encoding) and skinned materials as
//! [`crate::skinned::SkinnedMaterial`]. This module adds an owner-tagged
//! [`Registry`] over the material kinds the renderer actually implements, so
//! addons can register, override or patch material definitions with explicit
//! owners, order and conflict policy:
//!
//! * [`MaterialRegistry::builtin`] registers the **6** built-in material
//!   presets of the GWE forward world pipeline (`world_opaque`, `world_aref`,
//!   `world_blend`, `world_additive`, `skinned_opaque`, `skinned_aref`): the
//!   canonical WGSL shader of the pipeline (`world.wgsl` / `skinned.wgsl`), the
//!   [`GweShaderFamily::Deffer`] family (the forward world pipeline), the
//!   [`WorldBlendMode`] of the batch and the alpha-test flag (the skinned pair
//!   takes it from `SkinnedMaterial::opaque()` / `SkinnedMaterial::alpha_test()`).
//! * [`material_value`] projects a definition to a patchable [`Value`] map for
//!   `PatchLayer` data patches.
//!
//! The registry is pure data: nothing in the frame path reads it yet (wiring
//! the renderer to it is a later stage).

use std::collections::BTreeMap;

use gwe_registry::{
    Ctx, HubError, Owner, RegisterOutcome, Registry, RegistryError, RegistryHub, RegistryRef, Value,
};

use crate::shader_names::GweShaderFamily;
use crate::shader_registry::ShaderSourceRegistry;
use crate::skinned::SkinnedMaterial;
use crate::world::{WorldBlendMode, WorldBumpEncoding};

/// Builtin provider id of the built-in render data (dogfooding §7.5).
pub const BUILTIN_PROVIDER: &str = "gwe-render";

/// Registry name used in conflict records, traces and patch targets.
pub const REGISTRY_NAME: &str = "render_materials";

/// One material definition (plan 45 §4.8): the shader keys / family, the
/// blend and raster flags, free-form tags, numeric parameters and texture
/// references (slot -> logical texture name).
#[derive(Clone, Debug, PartialEq)]
pub struct MaterialDef {
    /// Stable lower-case name (`world_opaque`, `my_mod_glass`, ...).
    pub name: String,
    /// Canonical WGSL shader key of the pipeline (`world.wgsl`, `skinned.wgsl`).
    pub shader: String,
    /// Shader family of the material (classifier contract).
    pub family: GweShaderFamily,
    /// Blend mode passed to the world shader (`MaterialUniform::params.z`).
    pub blend: WorldBlendMode,
    /// Alpha-test cutout (`WorldBlendMode::AlphaTest` / skinned cutout casters).
    pub alpha_test: bool,
    /// Advisory two-sided flag. The current forward pipeline never culls, so
    /// every built-in record keeps `false`; addons may set it for their own
    /// materials.
    pub double_sided: bool,
    /// Bump / normal-map channel layout (THM `bump_name`).
    pub bump: WorldBumpEncoding,
    /// Free-form lower-case tags (`world`, `cutout`, `transparent`, ...).
    pub tags: Vec<String>,
    /// Numeric material parameters (sorted by name for determinism).
    pub params: BTreeMap<String, f32>,
    /// Texture references by slot (`diffuse`, `bump`, `detail`, ...); the
    /// value is a logical texture name, never a GPU handle.
    pub textures: BTreeMap<String, String>,
}

/// One built-in material preset of the forward world pipeline.
struct BuiltinMaterial {
    name: &'static str,
    shader: &'static str,
    blend: WorldBlendMode,
    alpha_test: bool,
    tags: &'static [&'static str],
}

/// Built-in material presets: the world batches (opaque / alpha-test / alpha
/// blend / additive) and the skinned casters (opaque / alpha-test).
const BUILTIN_MATERIALS: &[BuiltinMaterial] = &[
    BuiltinMaterial {
        name: "world_opaque",
        shader: "world.wgsl",
        blend: WorldBlendMode::Opaque,
        alpha_test: false,
        tags: &["world", "opaque"],
    },
    BuiltinMaterial {
        name: "world_aref",
        shader: "world.wgsl",
        blend: WorldBlendMode::AlphaTest,
        alpha_test: true,
        tags: &["world", "cutout"],
    },
    BuiltinMaterial {
        name: "world_blend",
        shader: "world.wgsl",
        blend: WorldBlendMode::AlphaBlend,
        alpha_test: false,
        tags: &["world", "transparent"],
    },
    BuiltinMaterial {
        name: "world_additive",
        shader: "world.wgsl",
        blend: WorldBlendMode::Additive,
        alpha_test: false,
        tags: &["world", "transparent"],
    },
    BuiltinMaterial {
        name: "skinned_opaque",
        shader: "skinned.wgsl",
        blend: WorldBlendMode::Opaque,
        alpha_test: false,
        tags: &["skinned", "opaque"],
    },
    BuiltinMaterial {
        name: "skinned_aref",
        shader: "skinned.wgsl",
        blend: WorldBlendMode::AlphaTest,
        alpha_test: true,
        tags: &["skinned", "cutout"],
    },
];

/// Owner-tagged material registry (plan 45 §4.8).
#[derive(Clone, Debug)]
pub struct MaterialRegistry {
    materials: Registry<String, MaterialDef>,
}

impl Default for MaterialRegistry {
    fn default() -> Self {
        Self::empty()
    }
}

impl MaterialRegistry {
    /// Empty registry.
    pub fn empty() -> Self {
        Self {
            materials: Registry::new(REGISTRY_NAME),
        }
    }

    /// Registry pre-populated with the built-in material presets (registered
    /// through the same `register_ordered` path addons use).
    pub fn builtin() -> Self {
        let mut out = Self::empty();
        let mut ctx = Ctx::builtin(BUILTIN_PROVIDER);
        let skinned_opaque = SkinnedMaterial::opaque();
        let skinned_aref = SkinnedMaterial::alpha_test();
        for (index, builtin) in BUILTIN_MATERIALS.iter().enumerate() {
            let alpha_test = match builtin.name {
                "skinned_opaque" => skinned_opaque.alpha_test,
                "skinned_aref" => skinned_aref.alpha_test,
                _ => builtin.alpha_test,
            };
            let def = MaterialDef {
                name: builtin.name.to_string(),
                shader: builtin.shader.to_string(),
                family: GweShaderFamily::Deffer,
                blend: builtin.blend,
                alpha_test,
                double_sided: false,
                bump: WorldBumpEncoding::Rgb,
                tags: builtin.tags.iter().map(|t| (*t).to_string()).collect(),
                params: BTreeMap::new(),
                textures: BTreeMap::new(),
            };
            let _ = out
                .materials
                .register_ordered(builtin.name.to_string(), def, index as i32, &mut ctx);
        }
        out
    }

    /// Register (or override) one material definition. The key is the
    /// lower-cased [`MaterialDef::name`].
    pub fn register(
        &mut self,
        def: MaterialDef,
        ctx: &mut Ctx,
    ) -> Result<RegisterOutcome, RegistryError> {
        let key = def.name.to_ascii_lowercase();
        self.materials.register(key, def, ctx)
    }

    /// Material definition by name (ASCII case-insensitive).
    pub fn lookup(&self, name: &str) -> Option<&MaterialDef> {
        self.materials.get(&name.to_ascii_lowercase())
    }

    /// Registered names in iteration order (ascending `Order`).
    pub fn names(&self) -> Vec<&str> {
        self.materials
            .iter()
            .map(|(key, _)| key.as_str())
            .collect()
    }

    /// Number of registered materials.
    pub fn len(&self) -> usize {
        self.materials.len()
    }

    /// True when no material is registered.
    pub fn is_empty(&self) -> bool {
        self.materials.is_empty()
    }

    /// Owner of a material entry, if registered.
    pub fn owner_of(&self, name: &str) -> Option<&Owner> {
        self.materials
            .get_entry(&name.to_ascii_lowercase())
            .map(|entry| &entry.owner)
    }

    /// Remove every material owned by `owner` (addon scope cleanup). Returns
    /// the number of removed entries.
    pub fn remove_owner(&mut self, owner: &Owner) -> usize {
        self.materials.remove_owner(owner)
    }

    /// Move the registry into a shared [`RegistryHub`] as
    /// `gwe-render.materials`.
    pub fn into_hub(self, hub: &RegistryHub) -> Result<RegistryRef<Self>, HubError> {
        hub.insert("gwe-render.materials", self)
    }

    /// Underlying registry.
    pub fn registry(&self) -> &Registry<String, MaterialDef> {
        &self.materials
    }

    /// Mutable access to the underlying registry (conflict policy, `patch`).
    pub fn registry_mut(&mut self) -> &mut Registry<String, MaterialDef> {
        &mut self.materials
    }

    /// Self-consistency check of every record; an empty vector means the
    /// registry is valid. Checks the key/name pair, the shader suffix, the
    /// alpha-test/blend agreement, lower-case tags and finite parameters.
    pub fn validate(&self) -> Vec<String> {
        let mut issues = Vec::new();
        for (key, entry) in self.materials.iter() {
            let def = &entry.value;
            if key.as_str() != def.name.to_ascii_lowercase() {
                issues.push(format!(
                    "material '{key}': key does not match the lower-cased name '{}'",
                    def.name
                ));
            }
            if def.name.is_empty() {
                issues.push(format!("material '{key}': empty name"));
            }
            if !def.shader.ends_with(".wgsl") || def.shader.len() <= ".wgsl".len() {
                issues.push(format!(
                    "material '{key}': shader '{}' is not a '<name>.wgsl' key",
                    def.shader
                ));
            }
            if def.alpha_test && def.blend == WorldBlendMode::Additive {
                issues.push(format!(
                    "material '{key}': alpha_test is set on an additive material"
                ));
            }
            for tag in &def.tags {
                if tag.is_empty() || *tag != tag.to_ascii_lowercase() {
                    issues.push(format!(
                        "material '{key}': tag '{tag}' must be lower-case and non-empty"
                    ));
                }
            }
            for (param, value) in &def.params {
                if param.is_empty() || param != &param.to_ascii_lowercase() {
                    issues.push(format!(
                        "material '{key}': parameter '{param}' must be lower-case"
                    ));
                }
                if !value.is_finite() {
                    issues.push(format!(
                        "material '{key}': parameter '{param}' is not finite"
                    ));
                }
            }
            for (slot, reference) in &def.textures {
                if slot.is_empty() || reference.is_empty() {
                    issues.push(format!(
                        "material '{key}': empty texture slot or reference"
                    ));
                }
            }
        }
        issues
    }

    /// Reference check: every [`MaterialDef::shader`] must be a shader source
    /// known to `shaders` (built-in or registered). Returns the issues found.
    pub fn validate_shaders(&self, shaders: &ShaderSourceRegistry) -> Vec<String> {
        let mut issues = Vec::new();
        for (key, entry) in self.materials.iter() {
            if shaders.lookup(&entry.value.shader).is_none() {
                issues.push(format!(
                    "material '{key}': shader '{}' is not a registered shader source",
                    entry.value.shader
                ));
            }
        }
        issues
    }
}

/// Project a material definition to a patchable [`Value`] map (`name`,
/// `shader`, `family`, `blend`, `alpha_test`, `double_sided`, `bump`, `tags`,
/// `params`, `textures`).
pub fn material_value(def: &MaterialDef) -> Value {
    Value::map([
        ("name", Value::Str(def.name.clone())),
        ("shader", Value::Str(def.shader.clone())),
        ("family", Value::Str(def.family.as_str().to_string())),
        ("blend", Value::Str(def.blend.name().to_string())),
        ("alpha_test", Value::Bool(def.alpha_test)),
        ("double_sided", Value::Bool(def.double_sided)),
        ("bump", Value::Str(def.bump.name().to_string())),
        (
            "tags",
            Value::List(def.tags.iter().cloned().map(Value::Str).collect()),
        ),
        (
            "params",
            Value::map(
                def.params
                    .iter()
                    .map(|(key, value)| (key.clone(), Value::Float(f64::from(*value)))),
            ),
        ),
        (
            "textures",
            Value::map(
                def.textures
                    .iter()
                    .map(|(slot, reference)| (slot.clone(), Value::Str(reference.clone()))),
            ),
        ),
    ])
}

#[cfg(test)]
mod tests {
    use gwe_registry::{
        AddonId, ConflictPolicy, Ctx, Owner, PatchLayer, PatchOp, PatchTarget, Scope, Value,
    };

    use super::*;

    fn addon() -> AddonId {
        AddonId::parse("test_addon").unwrap()
    }

    fn glass() -> MaterialDef {
        let mut params = BTreeMap::new();
        params.insert("alpha".to_string(), 0.5);
        let mut textures = BTreeMap::new();
        textures.insert("diffuse".to_string(), "wpn/glass".to_string());
        MaterialDef {
            name: "Mod_Glass".to_string(),
            shader: "world.wgsl".to_string(),
            family: GweShaderFamily::Deffer,
            blend: WorldBlendMode::AlphaBlend,
            alpha_test: false,
            double_sided: true,
            bump: WorldBumpEncoding::Alpha,
            tags: vec!["mod".to_string(), "transparent".to_string()],
            params,
            textures,
        }
    }

    #[test]
    fn builtins_cover_six_material_presets_in_order() {
        let reg = MaterialRegistry::builtin();
        assert_eq!(reg.len(), 6);
        assert_eq!(
            reg.names(),
            vec![
                "world_opaque",
                "world_aref",
                "world_blend",
                "world_additive",
                "skinned_opaque",
                "skinned_aref"
            ]
        );
        let opaque = reg.lookup("world_opaque").unwrap();
        assert_eq!(opaque.shader, "world.wgsl");
        assert_eq!(opaque.family, GweShaderFamily::Deffer);
        assert_eq!(opaque.blend, WorldBlendMode::Opaque);
        assert!(!opaque.alpha_test && !opaque.double_sided);
        assert_eq!(opaque.bump, WorldBumpEncoding::Rgb);
        assert!(opaque.params.is_empty() && opaque.textures.is_empty());
        assert!(reg.lookup("WORLD_AREF").unwrap().alpha_test);
        assert_eq!(reg.lookup("world_aref").unwrap().blend.name(), "aref");
        assert_eq!(reg.lookup("world_blend").unwrap().blend.name(), "blend");
        assert_eq!(reg.lookup("world_additive").unwrap().blend.name(), "additive");
        // The skinned pair mirrors SkinnedMaterial::opaque()/alpha_test().
        assert!(!reg.lookup("skinned_opaque").unwrap().alpha_test);
        assert_eq!(reg.lookup("skinned_opaque").unwrap().shader, "skinned.wgsl");
        assert!(reg.lookup("skinned_aref").unwrap().alpha_test);
        assert_eq!(
            reg.owner_of("world_opaque"),
            Some(&Owner::builtin(BUILTIN_PROVIDER))
        );
        assert!(reg.lookup("nope").is_none());
        assert!(reg.registry().conflicts().is_empty());
        assert!(reg.validate().is_empty(), "{:?}", reg.validate());
    }

    #[test]
    fn addon_material_added_and_removed_via_scope() {
        let mut reg = MaterialRegistry::builtin();
        let mut ctx = Ctx::addon(addon());
        let before = reg.len();
        assert_eq!(
            reg.register(glass(), &mut ctx).unwrap(),
            RegisterOutcome::Inserted
        );
        assert_eq!(reg.len(), before + 1);
        let stored = reg.lookup("mod_glass").unwrap();
        assert!(stored.double_sided);
        assert_eq!(stored.textures.get("diffuse").map(String::as_str), Some("wpn/glass"));
        assert!(reg.validate().is_empty(), "{:?}", reg.validate());
        let scope = Scope::new(Owner::addon(addon()));
        assert_eq!(reg.remove_owner(scope.owner()), 1);
        assert_eq!(reg.len(), before);
        assert!(reg.lookup("mod_glass").is_none());
        assert!(reg.lookup("world_opaque").is_some(), "builtins stay");
    }

    #[test]
    fn override_and_deny_conflict_policies() {
        let mut reg = MaterialRegistry::builtin();
        let mut ctx = Ctx::addon(addon());
        let mut copy = reg.lookup("world_blend").unwrap().clone();
        copy.name = "world_blend".to_string();
        copy.double_sided = true;
        assert_eq!(
            reg.register(copy.clone(), &mut ctx).unwrap(),
            RegisterOutcome::ReplacedConflict
        );
        assert!(reg.lookup("world_blend").unwrap().double_sided);
        assert_eq!(reg.registry().conflicts().len(), 1);
        assert_eq!(reg.owner_of("world_blend"), Some(&Owner::addon(addon())));
        assert_eq!(
            reg.register(copy.clone(), &mut ctx).unwrap(),
            RegisterOutcome::ReplacedSameOwner
        );
        assert_eq!(reg.registry().conflicts().len(), 1);
        reg.registry_mut().set_policy(ConflictPolicy::Deny);
        let err = reg
            .register(copy, &mut Ctx::addon(AddonId::parse("other").unwrap()))
            .unwrap_err();
        assert!(matches!(err, RegistryError::Duplicate { .. }), "{err}");
    }

    #[test]
    fn patch_layer_applies_and_rolls_back_a_material_record() {
        let reg = MaterialRegistry::builtin();
        let mut value = material_value(reg.lookup("world_blend").unwrap());
        assert_eq!(value.get("blend").and_then(Value::as_str), Some("blend"));
        assert_eq!(
            value.get("tags").and_then(Value::as_list).map(Vec::len),
            Some(2)
        );
        let mut layer = PatchLayer::new();
        let mut ctx = Ctx::addon(addon());
        layer.push_with_ctx(
            PatchTarget::field(REGISTRY_NAME, "world_blend", "blend"),
            PatchOp::Set(Value::Str("additive".into())),
            &mut ctx,
        );
        layer.push_with_ctx(
            PatchTarget::field(REGISTRY_NAME, "world_blend", "tags"),
            PatchOp::Append(Value::Str("patched".into())),
            &mut ctx,
        );
        let report = layer
            .apply_record(REGISTRY_NAME, "world_blend", &mut value, &|_| true)
            .unwrap();
        assert_eq!(report.applied, 2);
        assert_eq!(value.get("blend").and_then(Value::as_str), Some("additive"));
        assert_eq!(
            value.get("tags").and_then(Value::as_list).map(Vec::len),
            Some(3)
        );
        // A failing patch leaves the value untouched (transactional rollback).
        let before = value.clone();
        let mut bad = PatchLayer::new();
        bad.push_with_ctx(
            PatchTarget::field(REGISTRY_NAME, "world_blend", "alpha_test"),
            PatchOp::Set(Value::Bool(true)),
            &mut ctx,
        );
        bad.push_with_ctx(
            PatchTarget::field(REGISTRY_NAME, "world_blend", "alpha_test"),
            PatchOp::Append(Value::Int(1)),
            &mut ctx,
        );
        assert!(bad
            .apply_record(REGISTRY_NAME, "world_blend", &mut value, &|_| true)
            .is_err());
        assert_eq!(value, before, "rollback");
    }

    #[test]
    fn invalid_material_is_reported_by_validate() {
        let mut reg = MaterialRegistry::builtin();
        let mut ctx = Ctx::addon(addon());
        let mut bad = glass();
        bad.name = "bad_mat".to_string();
        bad.shader = "not-a-shader".to_string();
        bad.tags = vec!["UPPER".to_string()];
        bad.params.insert("nan".to_string(), f32::NAN);
        bad.alpha_test = true;
        bad.blend = WorldBlendMode::Additive;
        let _ = reg.register(bad, &mut ctx);
        let issues = reg.validate();
        assert_eq!(issues.len(), 4, "{issues:?}");
        assert!(issues.iter().any(|i| i.contains("not a '<name>.wgsl'")));
        assert!(issues.iter().any(|i| i.contains("tag 'UPPER'")));
        assert!(issues.iter().any(|i| i.contains("not finite")));
        assert!(issues.iter().any(|i| i.contains("alpha_test")));
    }
}
