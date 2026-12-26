//! Bullet and weather FX registry (plan 45 section 4.8, stage API-2b).
//!
//! `crate::bullet_fx` (tracers, muzzle flashes, impacts) and
//! `crate::weather_fx` (lightning bolts, lens flares) already carry their
//! default sizes / lifetimes / colours as constants. This module mirrors the
//! built-in visual effects into an owner-tagged [`Registry`]:
//!
//! * [`FxRegistry::builtin`] registers the **6** built-in effects:
//!   `tracer`, `muzzle_flash`, `impact_dust`, `impact_sparks` (`bullet_fx.wgsl`,
//!   defaults of `TRACER_DEFAULT_*`, `FLASH_DEFAULT_*`, `IMPACT_DEFAULT_*`,
//!   enabled from `BulletFxSettings::default().enabled`) and `lightning`,
//!   `flare` (`lightning.wgsl`, the shared additive FX shader; colour of the
//!   bolt from `BOLT_COLOR`, flare source radius from
//!   `FlareSettings::default().source_radius`, enabled from
//!   `WeatherFxSettings::default()`).
//! * Fields that the weather file drives (`bolt_duration`, the `flares.ltx`
//!   colours) stay `None` instead of inventing a value.
//! * [`fx_value`] projects a record to a patchable [`Value`] map.
//!
//! The registry is data only: the FX pools and the frame path are untouched.

use gwe_registry::{
    Ctx, HubError, Owner, RegisterOutcome, Registry, RegistryError, RegistryHub, RegistryRef, Value,
};

use crate::bullet_fx::{
    BulletFxSettings, FLASH_DEFAULT_COLOR, FLASH_DEFAULT_LIFE, FLASH_DEFAULT_SIZE,
    IMPACT_DEFAULT_COLOR, IMPACT_DEFAULT_LIFE, IMPACT_DEFAULT_SIZE, TRACER_DEFAULT_COLOR,
    TRACER_DEFAULT_LIFE, TRACER_DEFAULT_WIDTH,
};
use crate::shader_registry::ShaderSourceRegistry;
use crate::weather_fx::{FlareSettings, WeatherFxSettings, BOLT_COLOR};

/// Builtin provider id of the built-in render data (dogfooding section 7.5).
pub const BUILTIN_PROVIDER: &str = "gwe-render";

/// Registry name of the FX records.
pub const FX_REGISTRY_NAME: &str = "render_fx";

/// Effect kinds a record may declare.
const FX_KINDS: &[&str] = &["tracer", "flash", "impact", "bolt", "flare"];

/// One visual effect record (plan 45 section 4.8): the FX kind, its shader and
/// the default lifetime / size / colour of one spawned instance.
#[derive(Clone, Debug, PartialEq)]
pub struct FxDef {
    /// Lower-case effect id (`tracer`, `impact_dust`, `my_mod_plasma`, ...).
    pub id: String,
    /// Effect kind (`tracer`, `flash`, `impact`, `bolt`, `flare`).
    pub kind: String,
    /// Canonical WGSL shader of the effect (`bullet_fx.wgsl`,
    /// `lightning.wgsl`).
    pub shader: String,
    /// Default lifetime in seconds; `None` when the weather file drives it
    /// (`bolt_duration`).
    pub lifetime: Option<f32>,
    /// Default size / width in metres; `None` when the weather file or
    /// `thunderbolt.ltx` drives it.
    pub size: Option<f32>,
    /// Default linear RGB tint; `None` when `flares.ltx` / the material drives
    /// it.
    pub color: Option<[f32; 3]>,
    /// Enable flag.
    pub enabled: bool,
}

/// Owner-tagged FX registry (plan 45 section 4.8).
#[derive(Clone, Debug)]
pub struct FxRegistry {
    effects: Registry<String, FxDef>,
}

impl Default for FxRegistry {
    fn default() -> Self {
        Self::empty()
    }
}

impl FxRegistry {
    /// Empty registry.
    pub fn empty() -> Self {
        Self {
            effects: Registry::new(FX_REGISTRY_NAME),
        }
    }

    /// Registry pre-populated with the 6 built-in effects with the defaults of
    /// the crate constants and settings structs.
    pub fn builtin() -> Self {
        let mut out = Self::empty();
        let mut ctx = Ctx::builtin(BUILTIN_PROVIDER);
        let bullet = BulletFxSettings::default();
        let weather = WeatherFxSettings::default();
        let flare = FlareSettings::default();
        let builtins = [
            FxDef {
                id: "tracer".to_string(),
                kind: "tracer".to_string(),
                shader: "bullet_fx.wgsl".to_string(),
                lifetime: Some(TRACER_DEFAULT_LIFE),
                size: Some(TRACER_DEFAULT_WIDTH),
                color: Some(TRACER_DEFAULT_COLOR),
                enabled: bullet.enabled,
            },
            FxDef {
                id: "muzzle_flash".to_string(),
                kind: "flash".to_string(),
                shader: "bullet_fx.wgsl".to_string(),
                lifetime: Some(FLASH_DEFAULT_LIFE),
                size: Some(FLASH_DEFAULT_SIZE),
                color: Some(FLASH_DEFAULT_COLOR),
                enabled: bullet.enabled,
            },
            FxDef {
                id: "impact_dust".to_string(),
                kind: "impact".to_string(),
                shader: "bullet_fx.wgsl".to_string(),
                lifetime: Some(IMPACT_DEFAULT_LIFE),
                size: Some(IMPACT_DEFAULT_SIZE),
                color: Some(IMPACT_DEFAULT_COLOR),
                enabled: bullet.enabled,
            },
            FxDef {
                id: "impact_sparks".to_string(),
                kind: "impact".to_string(),
                shader: "bullet_fx.wgsl".to_string(),
                lifetime: Some(IMPACT_DEFAULT_LIFE),
                size: Some(IMPACT_DEFAULT_SIZE),
                color: Some(IMPACT_DEFAULT_COLOR),
                enabled: bullet.enabled,
            },
            FxDef {
                id: "lightning".to_string(),
                kind: "bolt".to_string(),
                shader: "lightning.wgsl".to_string(),
                lifetime: None,
                size: None,
                color: Some(BOLT_COLOR),
                enabled: weather.lightning,
            },
            FxDef {
                id: "flare".to_string(),
                kind: "flare".to_string(),
                shader: "lightning.wgsl".to_string(),
                lifetime: None,
                size: Some(flare.source_radius),
                color: None,
                enabled: weather.flares,
            },
        ];
        for (index, def) in builtins.into_iter().enumerate() {
            let key = def.id.clone();
            let _ = out
                .effects
                .register_ordered(key, def, index as i32, &mut ctx);
        }
        out
    }

    /// Register (or override) one FX record (key = lower-cased id).
    pub fn register(&mut self, def: FxDef, ctx: &mut Ctx) -> Result<RegisterOutcome, RegistryError> {
        let key = def.id.to_ascii_lowercase();
        self.effects.register(key, def, ctx)
    }

    /// FX record by id (ASCII case-insensitive).
    pub fn lookup(&self, id: &str) -> Option<&FxDef> {
        self.effects.get(&id.to_ascii_lowercase())
    }

    /// Ids of the registered effects in iteration order.
    pub fn names(&self) -> Vec<&str> {
        self.effects.iter().map(|(key, _)| key.as_str()).collect()
    }

    /// Number of registered effects.
    pub fn len(&self) -> usize {
        self.effects.len()
    }

    /// True when no effect is registered.
    pub fn is_empty(&self) -> bool {
        self.effects.is_empty()
    }

    /// Owner of an effect record, if registered.
    pub fn owner_of(&self, id: &str) -> Option<&Owner> {
        self.effects
            .get_entry(&id.to_ascii_lowercase())
            .map(|entry| &entry.owner)
    }

    /// Remove every effect owned by `owner` (addon scope cleanup).
    pub fn remove_owner(&mut self, owner: &Owner) -> usize {
        self.effects.remove_owner(owner)
    }

    /// Move the registry into a shared [`RegistryHub`] as `gwe-render.fx`.
    pub fn into_hub(self, hub: &RegistryHub) -> Result<RegistryRef<Self>, HubError> {
        hub.insert("gwe-render.fx", self)
    }

    /// Underlying registry.
    pub fn registry(&self) -> &Registry<String, FxDef> {
        &self.effects
    }

    /// Mutable access to the underlying registry (conflict policy, `patch`).
    pub fn registry_mut(&mut self) -> &mut Registry<String, FxDef> {
        &mut self.effects
    }

    /// Self-consistency check: lower-case id, known kind, `.wgsl` shader,
    /// positive finite lifetime/size when set and finite non-negative colour
    /// when set.
    pub fn validate(&self) -> Vec<String> {
        let mut issues = Vec::new();
        for (key, entry) in self.effects.iter() {
            let def = &entry.value;
            if def.id.is_empty() || def.id != def.id.to_ascii_lowercase() {
                issues.push(format!("fx '{key}': id must be lower-case and non-empty"));
            }
            if key.as_str() != def.id {
                issues.push(format!(
                    "fx '{key}': key does not match the id '{}'",
                    def.id
                ));
            }
            if !FX_KINDS.contains(&def.kind.as_str()) {
                issues.push(format!(
                    "fx '{key}': unknown kind '{}' (expected one of {})",
                    def.kind,
                    FX_KINDS.join(", ")
                ));
            }
            if !def.shader.ends_with(".wgsl") || def.shader.len() <= ".wgsl".len() {
                issues.push(format!(
                    "fx '{key}': shader '{}' is not a '<name>.wgsl' key",
                    def.shader
                ));
            }
            if let Some(lifetime) = def.lifetime {
                if !lifetime.is_finite() || lifetime <= 0.0 {
                    issues.push(format!("fx '{key}': lifetime must be finite and > 0"));
                }
            }
            if let Some(size) = def.size {
                if !size.is_finite() || size <= 0.0 {
                    issues.push(format!("fx '{key}': size must be finite and > 0"));
                }
            }
            if let Some(color) = def.color {
                if color.iter().any(|c| !c.is_finite() || *c < 0.0) {
                    issues.push(format!("fx '{key}': color must be finite and >= 0"));
                }
            }
        }
        issues
    }

    /// Reference check: every [`FxDef::shader`] must be a shader source known
    /// to `shaders` (built-in or registered).
    pub fn validate_shaders(&self, shaders: &ShaderSourceRegistry) -> Vec<String> {
        let mut issues = Vec::new();
        for (key, entry) in self.effects.iter() {
            if shaders.lookup(&entry.value.shader).is_none() {
                issues.push(format!(
                    "fx '{key}': shader '{}' is not a registered shader source",
                    entry.value.shader
                ));
            }
        }
        issues
    }
}

/// Project an FX record to a patchable [`Value`] map (`id`, `kind`, `shader`,
/// `lifetime`, `size`, `color`, `enabled`).
pub fn fx_value(def: &FxDef) -> Value {
    Value::map([
        ("id", Value::Str(def.id.clone())),
        ("kind", Value::Str(def.kind.clone())),
        ("shader", Value::Str(def.shader.clone())),
        (
            "lifetime",
            match def.lifetime {
                Some(v) => Value::Float(f64::from(v)),
                None => Value::Null,
            },
        ),
        (
            "size",
            match def.size {
                Some(v) => Value::Float(f64::from(v)),
                None => Value::Null,
            },
        ),
        (
            "color",
            match def.color {
                Some(rgb) => Value::List(rgb.iter().map(|c| Value::Float(f64::from(*c))).collect()),
                None => Value::Null,
            },
        ),
        ("enabled", Value::Bool(def.enabled)),
    ])
}

#[cfg(test)]
mod tests {
    use gwe_registry::{AddonId, ConflictPolicy, Ctx, Owner, RegistryError, Scope, Value};

    use super::*;

    fn addon() -> AddonId {
        AddonId::parse("test_addon").unwrap()
    }

    #[test]
    fn builtins_cover_six_fx_records_with_real_defaults() {
        let reg = FxRegistry::builtin();
        assert_eq!(reg.len(), 6);
        assert_eq!(
            reg.names(),
            vec![
                "tracer",
                "muzzle_flash",
                "impact_dust",
                "impact_sparks",
                "lightning",
                "flare"
            ]
        );
        let tracer = reg.lookup("tracer").unwrap();
        assert_eq!(tracer.kind, "tracer");
        assert_eq!(tracer.shader, "bullet_fx.wgsl");
        assert_eq!(tracer.lifetime, Some(TRACER_DEFAULT_LIFE));
        assert_eq!(tracer.size, Some(TRACER_DEFAULT_WIDTH));
        assert_eq!(tracer.color, Some(TRACER_DEFAULT_COLOR));
        assert!(tracer.enabled);
        assert_eq!(reg.lookup("muzzle_flash").unwrap().kind, "flash");
        assert_eq!(
            reg.lookup("muzzle_flash").unwrap().lifetime,
            Some(FLASH_DEFAULT_LIFE)
        );
        assert_eq!(reg.lookup("impact_dust").unwrap().kind, "impact");
        assert_eq!(reg.lookup("impact_sparks").unwrap().kind, "impact");
        assert_eq!(
            reg.lookup("impact_dust").unwrap().size,
            Some(IMPACT_DEFAULT_SIZE)
        );
        // Weather-driven fields stay `None` (no invented values).
        let lightning = reg.lookup("LIGHTNING").unwrap();
        assert_eq!(lightning.kind, "bolt");
        assert_eq!(lightning.shader, "lightning.wgsl");
        assert!(lightning.lifetime.is_none() && lightning.size.is_none());
        assert_eq!(lightning.color, Some(BOLT_COLOR));
        let flare = reg.lookup("flare").unwrap();
        assert_eq!(flare.kind, "flare");
        assert_eq!(flare.shader, "lightning.wgsl");
        assert_eq!(flare.size, Some(FlareSettings::default().source_radius));
        assert!(flare.lifetime.is_none() && flare.color.is_none());
        assert_eq!(
            reg.owner_of("tracer"),
            Some(&Owner::builtin(BUILTIN_PROVIDER))
        );
        assert!(reg.lookup("nope").is_none());
        assert!(reg.validate().is_empty(), "{:?}", reg.validate());
        assert!(reg.validate_shaders(&ShaderSourceRegistry::builtin()).is_empty());
        let value = fx_value(lightning);
        assert_eq!(value.get("lifetime"), Some(&Value::Null));
        assert_eq!(
            fx_value(tracer).get("color").and_then(Value::as_list).map(Vec::len),
            Some(3)
        );
    }

    #[test]
    fn addon_fx_override_deny_scope_and_validation() {
        let mut reg = FxRegistry::builtin();
        let mut ctx = Ctx::addon(addon());
        let mut copy = reg.lookup("tracer").unwrap().clone();
        copy.lifetime = Some(0.25);
        assert_eq!(
            reg.register(copy.clone(), &mut ctx).unwrap(),
            RegisterOutcome::ReplacedConflict
        );
        assert_eq!(reg.lookup("tracer").unwrap().lifetime, Some(0.25));
        assert_eq!(reg.registry().conflicts().len(), 1);
        assert_eq!(reg.owner_of("tracer"), Some(&Owner::addon(addon())));
        reg.registry_mut().set_policy(ConflictPolicy::Deny);
        let err = reg
            .register(copy, &mut Ctx::addon(AddonId::parse("other").unwrap()))
            .unwrap_err();
        assert!(matches!(err, RegistryError::Duplicate { .. }), "{err}");
        let mut ctx = Ctx::addon(addon());
        assert_eq!(
            reg.register(
                FxDef {
                    id: "mod_plasma".to_string(),
                    kind: "tracer".to_string(),
                    shader: "bullet_fx.wgsl".to_string(),
                    lifetime: Some(0.4),
                    size: Some(0.1),
                    color: Some([0.2, 0.8, 1.0]),
                    enabled: true,
                },
                &mut ctx,
            )
            .unwrap(),
            RegisterOutcome::Inserted
        );
        assert_eq!(reg.len(), 7);
        assert!(reg.validate().is_empty(), "{:?}", reg.validate());
        let scope = Scope::new(Owner::addon(addon()));
        assert_eq!(reg.remove_owner(scope.owner()), 2);
        assert_eq!(reg.len(), 5);
        // The overridden builtin record is removed with the scope.
        assert!(reg.lookup("tracer").is_none());
        assert!(reg.lookup("mod_plasma").is_none());
        assert!(reg.lookup("muzzle_flash").is_some());
        // Invalid record.
        let mut bad = FxRegistry::builtin();
        let mut bad_ctx = Ctx::addon(addon());
        let _ = bad.register(
            FxDef {
                id: "Broken".to_string(),
                kind: "laser".to_string(),
                shader: "nope".to_string(),
                lifetime: Some(0.0),
                size: Some(-1.0),
                color: Some([-0.5, 0.0, 0.0]),
                enabled: true,
            },
            &mut bad_ctx,
        );
        let issues = bad.validate();
        assert_eq!(issues.len(), 7, "{issues:?}");
        assert!(issues.iter().any(|i| i.contains("lower-case")));
        assert!(issues.iter().any(|i| i.contains("key does not match")));
        assert!(issues.iter().any(|i| i.contains("unknown kind")));
        assert!(issues.iter().any(|i| i.contains("shader 'nope'")));
        assert!(issues.iter().any(|i| i.contains("lifetime")));
        assert!(issues.iter().any(|i| i.contains("size")));
        assert!(issues.iter().any(|i| i.contains("color")));
        assert_eq!(bad.validate_shaders(&ShaderSourceRegistry::builtin()).len(), 1);
    }
}
