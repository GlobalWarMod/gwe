//! Weather profile registry (plan 45 section 4.8, stage API-2b).
//!
//! The dynamic-weather side of `gwe-render` already has real data
//! (`weather_dynamic`: the `[weathers]` table, the hourly transition sections
//! and the graph weights). This module mirrors the weather classes of the
//! default graph into an owner-tagged [`Registry`]:
//!
//! * [`WeatherProfileRegistry::builtin`] registers the **4** weather classes
//!   of `DEFAULT_GRAPH_WEIGHTS` (`clear`, `pasmurno`, `rain`, `groza`) with
//!   their graph weight, the dwell/blend timings of `DEFAULT_HOLD_SECS` /
//!   `DEFAULT_BLEND_SECS`, the cloud profile kind the class maps to (the name
//!   rules of `CloudProfiles::for_weather`, see [`weather_class_cloud_kind`])
//!   and the `rain` flag derived from that kind.
//! * [`weather_profile_value`] projects a record to a patchable [`Value`] map.
//!
//! The registry is data only: `DynamicWeather` and the weather files are
//! untouched and read their existing types.

use gwe_registry::{
    Ctx, HubError, Owner, RegisterOutcome, Registry, RegistryError, RegistryHub, RegistryRef, Value,
};

use crate::clouds::CloudProfileKind;
use crate::weather_dynamic::{
    clamp_blend_secs, clamp_hold_secs, DEFAULT_BLEND_SECS, DEFAULT_GRAPH_WEIGHTS, DEFAULT_HOLD_SECS,
};

/// Builtin provider id of the built-in render data (dogfooding section 7.5).
pub const BUILTIN_PROVIDER: &str = "gwe-render";

/// Registry name of the weather profiles.
pub const WEATHER_REGISTRY_NAME: &str = "render_weather_profiles";

/// Maps a weather class name onto a cloud profile kind, mirroring the name
/// rules of `CloudProfiles::for_weather` (`clear` -> `Clear`, `groza`/`storm`/
/// `thunder`/`surge` -> `Storm`, `rain` -> `Nimbus`, `pasmurno`/`overcast`/
/// `cloudy` -> `Stratus`, `default` -> `Cumulus`); other names fall back to
/// `Cumulus` (the real mapping falls back to the `clouds_color` /
/// `rain_density` attributes of the weather file instead).
pub fn weather_class_cloud_kind(name: &str) -> CloudProfileKind {
    let lowered = name.trim().to_ascii_lowercase();
    if lowered.contains("clear") {
        CloudProfileKind::Clear
    } else if lowered.contains("groza")
        || lowered.contains("storm")
        || lowered.contains("thunder")
        || lowered.contains("surge")
    {
        CloudProfileKind::Storm
    } else if lowered.contains("rain") {
        CloudProfileKind::Nimbus
    } else if lowered.contains("pasmurno")
        || lowered.contains("overcast")
        || lowered.contains("cloudy")
    {
        CloudProfileKind::Stratus
    } else if lowered.contains("default") {
        CloudProfileKind::Cumulus
    } else {
        CloudProfileKind::Cumulus
    }
}

/// One weather profile (plan 45 section 4.8): the dynamic-weather graph
/// weight of the class, its dwell/blend timings, the cloud profile it selects
/// and whether it is a rainy class.
#[derive(Clone, Debug, PartialEq)]
pub struct WeatherProfileDef {
    /// Lower-case weather class name (`clear`, `pasmurno`, `rain`, `groza`).
    pub name: String,
    /// Graph weight (`DEFAULT_GRAPH_WEIGHTS`; the weights sum to 1.0).
    pub weight: f32,
    /// Dwell duration in seconds (`DEFAULT_HOLD_SECS`).
    pub hold_secs: f32,
    /// Blend duration in seconds (`DEFAULT_BLEND_SECS`).
    pub blend_secs: f32,
    /// Cloud profile kind selected by this class.
    pub cloud_kind: CloudProfileKind,
    /// `true` for the rainy classes (`Nimbus` / `Storm` cloud profiles).
    pub rain: bool,
}

/// Owner-tagged weather profile registry (plan 45 section 4.8).
///
/// Not to be confused with `crate::weather_dynamic::WeatherRegistry`, which is
/// the parsed `[weathers]` table of `environment.ltx`.
#[derive(Clone, Debug)]
pub struct WeatherProfileRegistry {
    profiles: Registry<String, WeatherProfileDef>,
}

impl Default for WeatherProfileRegistry {
    fn default() -> Self {
        Self::empty()
    }
}

impl WeatherProfileRegistry {
    /// Empty registry.
    pub fn empty() -> Self {
        Self {
            profiles: Registry::new(WEATHER_REGISTRY_NAME),
        }
    }

    /// Registry pre-populated with the 4 weather classes of the default
    /// dynamic-weather graph.
    pub fn builtin() -> Self {
        let mut out = Self::empty();
        let mut ctx = Ctx::builtin(BUILTIN_PROVIDER);
        for (index, (name, weight)) in DEFAULT_GRAPH_WEIGHTS.iter().enumerate() {
            let cloud_kind = weather_class_cloud_kind(name);
            let rain = matches!(
                cloud_kind,
                CloudProfileKind::Nimbus | CloudProfileKind::Storm
            );
            let def = WeatherProfileDef {
                name: (*name).to_string(),
                weight: *weight,
                hold_secs: DEFAULT_HOLD_SECS,
                blend_secs: DEFAULT_BLEND_SECS,
                cloud_kind,
                rain,
            };
            let _ = out
                .profiles
                .register_ordered(def.name.clone(), def, index as i32, &mut ctx);
        }
        out
    }

    /// Register (or override) one weather profile (key = lower-cased name).
    pub fn register(
        &mut self,
        def: WeatherProfileDef,
        ctx: &mut Ctx,
    ) -> Result<RegisterOutcome, RegistryError> {
        let key = def.name.to_ascii_lowercase();
        self.profiles.register(key, def, ctx)
    }

    /// Weather profile by name (ASCII case-insensitive).
    pub fn lookup(&self, name: &str) -> Option<&WeatherProfileDef> {
        self.profiles.get(&name.to_ascii_lowercase())
    }

    /// Registered class names in iteration order.
    pub fn names(&self) -> Vec<&str> {
        self.profiles.iter().map(|(key, _)| key.as_str()).collect()
    }

    /// Number of registered weather profiles.
    pub fn len(&self) -> usize {
        self.profiles.len()
    }

    /// True when no weather profile is registered.
    pub fn is_empty(&self) -> bool {
        self.profiles.is_empty()
    }

    /// Owner of a weather profile, if registered.
    pub fn owner_of(&self, name: &str) -> Option<&Owner> {
        self.profiles
            .get_entry(&name.to_ascii_lowercase())
            .map(|entry| &entry.owner)
    }

    /// Remove every weather profile owned by `owner` (addon scope cleanup).
    pub fn remove_owner(&mut self, owner: &Owner) -> usize {
        self.profiles.remove_owner(owner)
    }

    /// Move the registry into a shared [`RegistryHub`] as
    /// `gwe-render.weather`.
    pub fn into_hub(self, hub: &RegistryHub) -> Result<RegistryRef<Self>, HubError> {
        hub.insert("gwe-render.weather", self)
    }

    /// Underlying registry.
    pub fn registry(&self) -> &Registry<String, WeatherProfileDef> {
        &self.profiles
    }

    /// Mutable access to the underlying registry (conflict policy, `patch`).
    pub fn registry_mut(&mut self) -> &mut Registry<String, WeatherProfileDef> {
        &mut self.profiles
    }

    /// Self-consistency check: lower-case non-empty name, finite non-negative
    /// weight, timings inside the `clamp_hold_secs` / `clamp_blend_secs`
    /// ranges and the `rain` flag matching the cloud kind.
    pub fn validate(&self) -> Vec<String> {
        let mut issues = Vec::new();
        for (key, entry) in self.profiles.iter() {
            let def = &entry.value;
            if def.name.is_empty() || def.name != def.name.to_ascii_lowercase() {
                issues.push(format!(
                    "weather '{key}': name must be lower-case and non-empty"
                ));
            }
            if key.as_str() != def.name {
                issues.push(format!(
                    "weather '{key}': key does not match the name '{}'",
                    def.name
                ));
            }
            if !def.weight.is_finite() || def.weight < 0.0 {
                issues.push(format!("weather '{key}': weight must be finite and >= 0"));
            }
            if clamp_hold_secs(def.hold_secs) != def.hold_secs {
                issues.push(format!(
                    "weather '{key}': hold_secs {} is outside the supported range",
                    def.hold_secs
                ));
            }
            if clamp_blend_secs(def.blend_secs) != def.blend_secs {
                issues.push(format!(
                    "weather '{key}': blend_secs {} is outside the supported range",
                    def.blend_secs
                ));
            }
            let expected_rain = matches!(
                def.cloud_kind,
                CloudProfileKind::Nimbus | CloudProfileKind::Storm
            );
            if def.rain != expected_rain {
                issues.push(format!(
                    "weather '{key}': rain flag does not match the cloud kind '{}'",
                    def.cloud_kind.as_str()
                ));
            }
        }
        issues
    }
}

/// Project a weather profile to a patchable [`Value`] map (`name`, `weight`,
/// `hold_secs`, `blend_secs`, `cloud_kind`, `rain`).
pub fn weather_profile_value(def: &WeatherProfileDef) -> Value {
    Value::map([
        ("name", Value::Str(def.name.clone())),
        ("weight", Value::Float(f64::from(def.weight))),
        ("hold_secs", Value::Float(f64::from(def.hold_secs))),
        ("blend_secs", Value::Float(f64::from(def.blend_secs))),
        (
            "cloud_kind",
            Value::Str(def.cloud_kind.as_str().to_string()),
        ),
        ("rain", Value::Bool(def.rain)),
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
    fn builtins_cover_four_weather_classes_of_the_default_graph() {
        let reg = WeatherProfileRegistry::builtin();
        assert_eq!(reg.len(), 4);
        assert_eq!(reg.names(), vec!["clear", "pasmurno", "rain", "groza"]);
        let clear = reg.lookup("clear").unwrap();
        assert_eq!(clear.weight, 0.5);
        assert_eq!(clear.hold_secs, DEFAULT_HOLD_SECS);
        assert_eq!(clear.blend_secs, DEFAULT_BLEND_SECS);
        assert_eq!(clear.cloud_kind, CloudProfileKind::Clear);
        assert!(!clear.rain);
        assert_eq!(
            reg.lookup("pasmurno").unwrap().cloud_kind,
            CloudProfileKind::Stratus
        );
        assert_eq!(
            reg.lookup("rain").unwrap().cloud_kind,
            CloudProfileKind::Nimbus
        );
        assert!(reg.lookup("rain").unwrap().rain);
        assert_eq!(
            reg.lookup("groza").unwrap().cloud_kind,
            CloudProfileKind::Storm
        );
        assert!(reg.lookup("GROZA").unwrap().rain);
        let sum: f32 = reg.registry().iter().map(|(_, e)| e.value.weight).sum();
        assert!((sum - 1.0).abs() < 1e-6, "graph weights sum to 1: {sum}");
        assert_eq!(
            reg.owner_of("clear"),
            Some(&Owner::builtin(BUILTIN_PROVIDER))
        );
        assert!(reg.lookup("nope").is_none());
        assert!(reg.validate().is_empty(), "{:?}", reg.validate());
        let value = weather_profile_value(clear);
        assert_eq!(value.get("name").and_then(Value::as_str), Some("clear"));
        assert_eq!(value.get("cloud_kind").and_then(Value::as_str), Some("clear"));
        assert_eq!(value.get("rain").and_then(Value::as_bool), Some(false));
        assert_eq!(
            weather_class_cloud_kind("weather_default_clear"),
            CloudProfileKind::Clear
        );
        assert_eq!(
            weather_class_cloud_kind("weather_default"),
            CloudProfileKind::Cumulus
        );
        assert_eq!(weather_class_cloud_kind("mystery"), CloudProfileKind::Cumulus);
    }

    #[test]
    fn addon_profile_override_deny_scope_and_validation() {
        let mut reg = WeatherProfileRegistry::builtin();
        let mut ctx = Ctx::addon(addon());
        let mut copy = reg.lookup("rain").unwrap().clone();
        copy.weight = 0.4;
        assert_eq!(
            reg.register(copy.clone(), &mut ctx).unwrap(),
            RegisterOutcome::ReplacedConflict
        );
        assert_eq!(reg.lookup("rain").unwrap().weight, 0.4);
        assert_eq!(reg.registry().conflicts().len(), 1);
        assert_eq!(reg.owner_of("rain"), Some(&Owner::addon(addon())));
        reg.registry_mut().set_policy(ConflictPolicy::Deny);
        let err = reg
            .register(copy, &mut Ctx::addon(AddonId::parse("other").unwrap()))
            .unwrap_err();
        assert!(matches!(err, RegistryError::Duplicate { .. }), "{err}");
        // Addon-only class and scope cleanup.
        let mut ctx = Ctx::addon(addon());
        assert_eq!(
            reg.register(
                WeatherProfileDef {
                    name: "mod_fog".to_string(),
                    weight: 0.05,
                    hold_secs: 30.0,
                    blend_secs: 5.0,
                    cloud_kind: CloudProfileKind::Stratus,
                    rain: false,
                },
                &mut ctx,
            )
            .unwrap(),
            RegisterOutcome::Inserted
        );
        assert!(reg.lookup("mod_fog").is_some());
        assert!(reg.validate().is_empty(), "{:?}", reg.validate());
        let scope = Scope::new(Owner::addon(addon()));
        assert_eq!(reg.remove_owner(scope.owner()), 2);
        assert!(reg.lookup("mod_fog").is_none());
        // The overridden builtin class went to the addon owner and is removed
        // with the scope; untouched classes stay.
        assert!(reg.lookup("rain").is_none());
        assert!(reg.lookup("clear").is_some());
        // Invalid record.
        let mut bad = WeatherProfileRegistry::builtin();
        let mut bad_ctx = Ctx::addon(addon());
        let _ = bad.register(
            WeatherProfileDef {
                name: "Foggy".to_string(),
                weight: -1.0,
                hold_secs: 1.0e9,
                blend_secs: 0.0,
                cloud_kind: CloudProfileKind::Nimbus,
                rain: false,
            },
            &mut bad_ctx,
        );
        let issues = bad.validate();
        assert_eq!(issues.len(), 6, "{issues:?}");
        assert!(issues.iter().any(|i| i.contains("key does not match")));
        assert!(issues.iter().any(|i| i.contains("lower-case")));
        assert!(issues.iter().any(|i| i.contains("weight")));
        assert!(issues.iter().any(|i| i.contains("hold_secs")));
        assert!(issues.iter().any(|i| i.contains("blend_secs")));
        assert!(issues.iter().any(|i| i.contains("rain flag")));
    }
}
