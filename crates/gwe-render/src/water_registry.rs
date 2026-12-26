//! Water preset registry (plan 45 section 4.8, stage API-2b).
//!
//! `crate::water` implements two water surfaces (`--water xray|high`) with
//! their own WGSL shaders and optics constants. This module mirrors them into
//! an owner-tagged [`Registry`]:
//!
//! * [`WaterPresetRegistry::builtin`] registers the **2** water modes: `xray`
//!   (`water_xray.wgsl`, the Wave 20B port, default) and `high`
//!   (`water_high.wgsl` plus the `water_depth_copy.wgsl` depth pass, the
//!   absorption vector of `WATER_ABSORPTION_RGB`), both with the Fresnel
//!   `WATER_F0` and the default `water_intensity` of 1.0.
//! * [`water_preset_value`] projects a preset to a patchable [`Value`] map.
//!
//! The registry is data only: the water shaders and the renderer's water pass
//! are untouched.

use gwe_registry::{
    Ctx, HubError, Owner, RegisterOutcome, Registry, RegistryError, RegistryHub, RegistryRef, Value,
};

use crate::water::{WaterMode, WATER_ABSORPTION_RGB, WATER_F0};

/// Builtin provider id of the built-in render data (dogfooding section 7.5).
pub const BUILTIN_PROVIDER: &str = "gwe-render";

/// Registry name of the water presets.
pub const WATER_REGISTRY_NAME: &str = "render_water_presets";

/// One water preset (plan 45 section 4.8): a `--water` mode with its surface
/// shader, the optional depth-copy shader, the absorption vector and the
/// Fresnel `F0` of the shader.
#[derive(Clone, Debug, PartialEq)]
pub struct WaterPresetDef {
    /// Lower-case preset name (`xray`, `high`; addons pick their own name).
    pub name: String,
    /// Water mode the preset implements.
    pub mode: WaterMode,
    /// Canonical WGSL surface shader (`water_xray.wgsl`, `water_high.wgsl`).
    pub shader: String,
    /// Depth-copy shader of the `high` mode (`water_depth_copy.wgsl`); the
    /// `xray` mode has none.
    pub depth_shader: Option<String>,
    /// Linear RGB absorption of the `high` mode (`WATER_ABSORPTION_RGB`).
    pub absorption: Option<[f32; 3]>,
    /// Fresnel reflectance at normal incidence (`WATER_F0`).
    pub f0: f32,
    /// Absorption scale taken from the weather `water_intensity` key
    /// (default `1.0`).
    pub intensity: f32,
}

/// Owner-tagged water preset registry (plan 45 section 4.8).
#[derive(Clone, Debug)]
pub struct WaterPresetRegistry {
    presets: Registry<String, WaterPresetDef>,
}

impl Default for WaterPresetRegistry {
    fn default() -> Self {
        Self::empty()
    }
}

impl WaterPresetRegistry {
    /// Empty registry.
    pub fn empty() -> Self {
        Self {
            presets: Registry::new(WATER_REGISTRY_NAME),
        }
    }

    /// Registry pre-populated with the 2 water modes (`xray` and `high`).
    pub fn builtin() -> Self {
        let mut out = Self::empty();
        let mut ctx = Ctx::builtin(BUILTIN_PROVIDER);
        let presets = [
            WaterPresetDef {
                name: "xray".to_string(),
                mode: WaterMode::Xray,
                shader: "water_xray.wgsl".to_string(),
                depth_shader: None,
                absorption: None,
                f0: WATER_F0,
                intensity: 1.0,
            },
            WaterPresetDef {
                name: "high".to_string(),
                mode: WaterMode::High,
                shader: "water_high.wgsl".to_string(),
                depth_shader: Some("water_depth_copy.wgsl".to_string()),
                absorption: Some(WATER_ABSORPTION_RGB),
                f0: WATER_F0,
                intensity: 1.0,
            },
        ];
        for (index, def) in presets.into_iter().enumerate() {
            let key = def.name.clone();
            let _ = out
                .presets
                .register_ordered(key, def, index as i32, &mut ctx);
        }
        out
    }

    /// Register (or override) one water preset (key = lower-cased name).
    pub fn register(
        &mut self,
        def: WaterPresetDef,
        ctx: &mut Ctx,
    ) -> Result<RegisterOutcome, RegistryError> {
        let key = def.name.to_ascii_lowercase();
        self.presets.register(key, def, ctx)
    }

    /// Water preset by name (ASCII case-insensitive).
    pub fn lookup(&self, name: &str) -> Option<&WaterPresetDef> {
        self.presets.get(&name.to_ascii_lowercase())
    }

    /// Registered preset names in iteration order.
    pub fn names(&self) -> Vec<&str> {
        self.presets.iter().map(|(key, _)| key.as_str()).collect()
    }

    /// Number of registered presets.
    pub fn len(&self) -> usize {
        self.presets.len()
    }

    /// True when no preset is registered.
    pub fn is_empty(&self) -> bool {
        self.presets.is_empty()
    }

    /// Owner of a preset, if registered.
    pub fn owner_of(&self, name: &str) -> Option<&Owner> {
        self.presets
            .get_entry(&name.to_ascii_lowercase())
            .map(|entry| &entry.owner)
    }

    /// Remove every preset owned by `owner` (addon scope cleanup).
    pub fn remove_owner(&mut self, owner: &Owner) -> usize {
        self.presets.remove_owner(owner)
    }

    /// Move the registry into a shared [`RegistryHub`] as `gwe-render.water`.
    pub fn into_hub(self, hub: &RegistryHub) -> Result<RegistryRef<Self>, HubError> {
        hub.insert("gwe-render.water", self)
    }

    /// Underlying registry.
    pub fn registry(&self) -> &Registry<String, WaterPresetDef> {
        &self.presets
    }

    /// Mutable access to the underlying registry (conflict policy, `patch`).
    pub fn registry_mut(&mut self) -> &mut Registry<String, WaterPresetDef> {
        &mut self.presets
    }

    /// Self-consistency check: lower-case name, `.wgsl` shaders, `f0` in
    /// `0..=1`, positive finite intensity and finite absorption.
    pub fn validate(&self) -> Vec<String> {
        let mut issues = Vec::new();
        for (key, entry) in self.presets.iter() {
            let def = &entry.value;
            if def.name.is_empty() || def.name != def.name.to_ascii_lowercase() {
                issues.push(format!(
                    "water '{key}': name must be lower-case and non-empty"
                ));
            }
            if key.as_str() != def.name {
                issues.push(format!(
                    "water '{key}': key does not match the name '{}'",
                    def.name
                ));
            }
            if !def.shader.ends_with(".wgsl") || def.shader.len() <= ".wgsl".len() {
                issues.push(format!(
                    "water '{key}': shader '{}' is not a '<name>.wgsl' key",
                    def.shader
                ));
            }
            if let Some(depth) = &def.depth_shader {
                if !depth.ends_with(".wgsl") || depth.len() <= ".wgsl".len() {
                    issues.push(format!(
                        "water '{key}': depth shader '{depth}' is not a '<name>.wgsl' key"
                    ));
                }
            }
            if !def.f0.is_finite() || !(0.0..=1.0).contains(&def.f0) {
                issues.push(format!("water '{key}': f0 must be in 0..=1"));
            }
            if !def.intensity.is_finite() || def.intensity <= 0.0 {
                issues.push(format!("water '{key}': intensity must be finite and > 0"));
            }
            if let Some(absorption) = def.absorption {
                if absorption.iter().any(|c| !c.is_finite() || *c < 0.0) {
                    issues.push(format!("water '{key}': absorption must be finite and >= 0"));
                }
            }
        }
        issues
    }
}

/// Project a water preset to a patchable [`Value`] map (`name`, `mode`,
/// `shader`, `depth_shader`, `absorption`, `f0`, `intensity`).
pub fn water_preset_value(def: &WaterPresetDef) -> Value {
    Value::map([
        ("name", Value::Str(def.name.clone())),
        ("mode", Value::Str(def.mode.as_str().to_string())),
        ("shader", Value::Str(def.shader.clone())),
        (
            "depth_shader",
            match &def.depth_shader {
                Some(shader) => Value::Str(shader.clone()),
                None => Value::Null,
            },
        ),
        (
            "absorption",
            match def.absorption {
                Some(rgb) => Value::List(
                    rgb.iter()
                        .map(|c| Value::Float(f64::from(*c)))
                        .collect(),
                ),
                None => Value::Null,
            },
        ),
        ("f0", Value::Float(f64::from(def.f0))),
        ("intensity", Value::Float(f64::from(def.intensity))),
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
    fn builtins_cover_the_two_water_modes() {
        let reg = WaterPresetRegistry::builtin();
        assert_eq!(reg.len(), 2);
        assert_eq!(reg.names(), vec!["xray", "high"]);
        let xray = reg.lookup("xray").unwrap();
        assert_eq!(xray.mode, WaterMode::Xray);
        assert_eq!(xray.shader, "water_xray.wgsl");
        assert!(xray.depth_shader.is_none() && xray.absorption.is_none());
        assert_eq!(xray.f0, WATER_F0);
        assert_eq!(xray.intensity, 1.0);
        let high = reg.lookup("HIGH").unwrap();
        assert_eq!(high.mode, WaterMode::High);
        assert_eq!(high.shader, "water_high.wgsl");
        assert_eq!(high.depth_shader.as_deref(), Some("water_depth_copy.wgsl"));
        assert_eq!(high.absorption, Some(WATER_ABSORPTION_RGB));
        assert_eq!(
            reg.owner_of("high"),
            Some(&Owner::builtin(BUILTIN_PROVIDER))
        );
        assert!(reg.lookup("nope").is_none());
        assert!(reg.validate().is_empty(), "{:?}", reg.validate());
        let value = water_preset_value(high);
        assert_eq!(value.get("mode").and_then(Value::as_str), Some("high"));
        assert_eq!(
            value
                .get("absorption")
                .and_then(Value::as_list)
                .map(Vec::len),
            Some(3)
        );
        assert_eq!(
            water_preset_value(xray).get("depth_shader"),
            Some(&Value::Null)
        );
    }

    #[test]
    fn addon_preset_override_deny_scope_and_validation() {
        let mut reg = WaterPresetRegistry::builtin();
        let mut ctx = Ctx::addon(addon());
        let mut custom = reg.lookup("high").unwrap().clone();
        custom.intensity = 0.5;
        assert_eq!(
            reg.register(custom.clone(), &mut ctx).unwrap(),
            RegisterOutcome::ReplacedConflict
        );
        assert_eq!(reg.lookup("high").unwrap().intensity, 0.5);
        assert_eq!(reg.registry().conflicts().len(), 1);
        assert_eq!(reg.owner_of("high"), Some(&Owner::addon(addon())));
        reg.registry_mut().set_policy(ConflictPolicy::Deny);
        let err = reg
            .register(custom, &mut Ctx::addon(AddonId::parse("other").unwrap()))
            .unwrap_err();
        assert!(matches!(err, RegistryError::Duplicate { .. }), "{err}");
        // A brand-new addon preset with its own name (the name is free; the
        // mode selects which water shader the preset describes).
        let mut ctx = Ctx::addon(addon());
        let mut extra = reg.lookup("xray").unwrap().clone();
        extra.name = "xray_mod".to_string();
        assert_eq!(
            reg.register(extra, &mut ctx).unwrap(),
            RegisterOutcome::Inserted
        );
        assert_eq!(reg.len(), 3);
        assert!(reg.validate().is_empty(), "{:?}", reg.validate());
        let scope = Scope::new(Owner::addon(addon()));
        assert_eq!(reg.remove_owner(scope.owner()), 2);
        assert_eq!(reg.len(), 1);
        // The overridden builtin preset went to the addon owner and is removed
        // with the scope; the untouched preset stays.
        assert!(reg.lookup("high").is_none());
        assert!(reg.lookup("xray_mod").is_none());
        assert!(reg.lookup("xray").is_some());
        // Invalid preset.
        let mut bad = WaterPresetRegistry::builtin();
        let mut bad_ctx = Ctx::addon(addon());
        let _ = bad.register(
            WaterPresetDef {
                name: "Weird".to_string(),
                mode: WaterMode::High,
                shader: "nope".to_string(),
                depth_shader: Some("also_nope".to_string()),
                absorption: Some([-1.0, 0.0, 0.0]),
                f0: 2.0,
                intensity: 0.0,
            },
            &mut bad_ctx,
        );
        let issues = bad.validate();
        assert_eq!(issues.len(), 7, "{issues:?}");
        assert!(issues.iter().any(|i| i.contains("lower-case")));
        assert!(issues.iter().any(|i| i.contains("key does not match")));
        assert!(issues.iter().any(|i| i.contains("shader 'nope'")));
        assert!(issues.iter().any(|i| i.contains("depth shader")));
        assert!(issues.iter().any(|i| i.contains("f0")));
        assert!(issues.iter().any(|i| i.contains("intensity")));
        assert!(issues.iter().any(|i| i.contains("absorption")));
    }
}
