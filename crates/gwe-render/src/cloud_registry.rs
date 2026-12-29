//! Cloud layer (profile deck) registry (plan 45 section 4.8, stage API-2b).
//!
//! The cloud system describes every weather look as an ordered stack of
//! [`CloudLayer`] decks plus a shadow / storm / tint block
//! (`clouds_profile::CloudProfile`). This module mirrors those profiles into
//! an owner-tagged [`Registry`]:
//!
//! * [`CloudLayerRegistry::builtin`] registers the **8** built-in cloud
//!   profiles exactly as `CloudProfiles::by_kind` builds them: `clear`,
//!   `cirrus`, `altocumulus`, `cumulus`, `stratus`, `nimbus`, `storm`, `mixed`
//!   (keys = `CloudProfileKind::as_str`).
//! * [`cloud_layer_value`] projects a deck to a patchable [`Value`] map
//!   (each layer of the stack is a nested map).
//!
//! The registry is data only: `resolve_clouds` / `effective_profile` and the
//! cloud shaders are untouched.

use gwe_registry::{
    Ctx, HubError, Owner, RegisterOutcome, Registry, RegistryError, RegistryHub, RegistryRef, Value,
};

use crate::clouds::CloudProfileKind;
use crate::clouds_profile::{CloudLayer, CloudProfiles};

/// Builtin provider id of the built-in render data (dogfooding section 7.5).
pub const BUILTIN_PROVIDER: &str = "gwe-render";

/// Registry name of the cloud layer decks.
pub const CLOUD_REGISTRY_NAME: &str = "render_cloud_layers";

/// Built-in cloud profile kinds in `CloudProfileKind` order.
const BUILTIN_CLOUD_KINDS: &[CloudProfileKind] = &[
    CloudProfileKind::Clear,
    CloudProfileKind::Cirrus,
    CloudProfileKind::Altocumulus,
    CloudProfileKind::Cumulus,
    CloudProfileKind::Stratus,
    CloudProfileKind::Nimbus,
    CloudProfileKind::Storm,
    CloudProfileKind::Mixed,
];

/// One cloud layer deck (plan 45 section 4.8): the ordered [`CloudLayer`]
/// stack of one weather profile plus its cloud-shadow, storm and tint block.
#[derive(Clone, Debug, PartialEq)]
pub struct CloudLayerDef {
    /// Lower-case profile name (`clear`, `cumulus`, `storm`, ...).
    pub name: String,
    /// Profile kind of the deck.
    pub kind: CloudProfileKind,
    /// Layers ordered from the highest (drawn first) to the lowest.
    pub layers: Vec<CloudLayer>,
    /// Ground shadow strength at full sun (`0` = no cloud shadows).
    pub shadow_strength: f32,
    /// Shadow threshold of the fully lit sky (`0..1`).
    pub shadow_lo: f32,
    /// Shadow threshold of the fully shadowed sky (`0..1`).
    pub shadow_hi: f32,
    /// `> 0.5` = soft cloud shadow edge.
    pub shadow_soft: f32,
    /// Storm darkening `0..1`.
    pub storm: f32,
    /// Global linear RGB tint.
    pub tint: [f32; 3],
}

/// Owner-tagged cloud layer (profile deck) registry (plan 45 section 4.8).
#[derive(Clone, Debug)]
pub struct CloudLayerRegistry {
    layers: Registry<String, CloudLayerDef>,
}

impl Default for CloudLayerRegistry {
    fn default() -> Self {
        Self::empty()
    }
}

impl CloudLayerRegistry {
    /// Empty registry.
    pub fn empty() -> Self {
        Self {
            layers: Registry::new(CLOUD_REGISTRY_NAME),
        }
    }

    /// Registry pre-populated with the 7 built-in cloud profiles of
    /// `CloudProfiles::by_kind`.
    pub fn builtin() -> Self {
        let mut out = Self::empty();
        let mut ctx = Ctx::builtin(BUILTIN_PROVIDER);
        for (index, kind) in BUILTIN_CLOUD_KINDS.iter().enumerate() {
            let profile = CloudProfiles::by_kind(*kind);
            let def = CloudLayerDef {
                name: kind.as_str().to_string(),
                kind: profile.kind,
                layers: profile.layers.clone(),
                shadow_strength: profile.shadow_strength,
                shadow_lo: profile.shadow_lo,
                shadow_hi: profile.shadow_hi,
                shadow_soft: profile.shadow_soft,
                storm: profile.storm,
                tint: profile.tint,
            };
            let _ = out
                .layers
                .register_ordered(def.name.clone(), def, index as i32, &mut ctx);
        }
        out
    }

    /// Register (or override) one cloud layer deck (key = lower-cased name).
    pub fn register(
        &mut self,
        def: CloudLayerDef,
        ctx: &mut Ctx,
    ) -> Result<RegisterOutcome, RegistryError> {
        let key = def.name.to_ascii_lowercase();
        self.layers.register(key, def, ctx)
    }

    /// Cloud layer deck by name (ASCII case-insensitive).
    pub fn lookup(&self, name: &str) -> Option<&CloudLayerDef> {
        self.layers.get(&name.to_ascii_lowercase())
    }

    /// Registered deck names in iteration order.
    pub fn names(&self) -> Vec<&str> {
        self.layers.iter().map(|(key, _)| key.as_str()).collect()
    }

    /// Number of registered decks.
    pub fn len(&self) -> usize {
        self.layers.len()
    }

    /// True when no deck is registered.
    pub fn is_empty(&self) -> bool {
        self.layers.is_empty()
    }

    /// Owner of a deck, if registered.
    pub fn owner_of(&self, name: &str) -> Option<&Owner> {
        self.layers
            .get_entry(&name.to_ascii_lowercase())
            .map(|entry| &entry.owner)
    }

    /// Remove every deck owned by `owner` (addon scope cleanup).
    pub fn remove_owner(&mut self, owner: &Owner) -> usize {
        self.layers.remove_owner(owner)
    }

    /// Move the registry into a shared [`RegistryHub`] as
    /// `gwe-render.clouds`.
    pub fn into_hub(self, hub: &RegistryHub) -> Result<RegistryRef<Self>, HubError> {
        hub.insert("gwe-render.clouds", self)
    }

    /// Underlying registry.
    pub fn registry(&self) -> &Registry<String, CloudLayerDef> {
        &self.layers
    }

    /// Mutable access to the underlying registry (conflict policy, `patch`).
    pub fn registry_mut(&mut self) -> &mut Registry<String, CloudLayerDef> {
        &mut self.layers
    }

    /// Self-consistency check of every deck: lower-case name matching the
    /// profile kind, per-layer coverage/opacity in `0..=1`, non-negative
    /// altitude, positive scale/stretch, finite tint and `shadow_lo <=
    /// shadow_hi`.
    pub fn validate(&self) -> Vec<String> {
        let mut issues = Vec::new();
        for (key, entry) in self.layers.iter() {
            let def = &entry.value;
            if def.name.is_empty() || def.name != def.name.to_ascii_lowercase() {
                issues.push(format!("clouds '{key}': name must be lower-case"));
            }
            if key.as_str() != def.kind.as_str() {
                issues.push(format!(
                    "clouds '{key}': key does not match the profile kind '{}'",
                    def.kind.as_str()
                ));
            }
            if def.shadow_lo > def.shadow_hi {
                issues.push(format!("clouds '{key}': shadow_lo > shadow_hi"));
            }
            if !def.storm.is_finite() || !(0.0..=1.0).contains(&def.storm) {
                issues.push(format!("clouds '{key}': storm must be in 0..=1"));
            }
            if def.tint.iter().any(|c| !c.is_finite() || *c < 0.0) {
                issues.push(format!("clouds '{key}': tint must be finite and >= 0"));
            }
            for (index, layer) in def.layers.iter().enumerate() {
                let id = format!("clouds '{key}' layer {index}");
                if !(0.0..=1.0).contains(&layer.coverage) {
                    issues.push(format!("{id}: coverage {} outside 0..=1", layer.coverage));
                }
                if !(0.0..=1.0).contains(&layer.opacity) {
                    issues.push(format!("{id}: opacity {} outside 0..=1", layer.opacity));
                }
                if !layer.altitude.is_finite() || layer.altitude < 0.0 {
                    issues.push(format!("{id}: altitude {} must be >= 0", layer.altitude));
                }
                if !layer.scale.is_finite() || layer.scale <= 0.0 {
                    issues.push(format!("{id}: scale {} must be > 0", layer.scale));
                }
                if !layer.stretch.is_finite() || layer.stretch <= 0.0 {
                    issues.push(format!("{id}: stretch {} must be > 0", layer.stretch));
                }
                if !layer.speed.is_finite() || layer.speed < 0.0 {
                    issues.push(format!("{id}: speed {} must be >= 0", layer.speed));
                }
                if layer.tint.iter().any(|c| !c.is_finite() || *c < 0.0) {
                    issues.push(format!("{id}: tint must be finite and >= 0"));
                }
            }
        }
        issues
    }
}

/// Project a cloud layer deck to a patchable [`Value`] map (`name`, `kind`,
/// `layers`, `shadow_strength`, `shadow_lo`, `shadow_hi`, `shadow_soft`,
/// `storm`, `tint`).
pub fn cloud_layer_value(def: &CloudLayerDef) -> Value {
    let layers: Vec<Value> = def
        .layers
        .iter()
        .map(|layer| {
            Value::map([
                ("kind", Value::Str(layer.kind.as_str().to_string())),
                ("altitude", Value::Float(f64::from(layer.altitude))),
                ("scale", Value::Float(f64::from(layer.scale))),
                ("stretch", Value::Float(f64::from(layer.stretch))),
                ("speed", Value::Float(f64::from(layer.speed))),
                ("coverage", Value::Float(f64::from(layer.coverage))),
                ("opacity", Value::Float(f64::from(layer.opacity))),
                ("sharpness", Value::Float(f64::from(layer.sharpness))),
                ("swirl", Value::Float(f64::from(layer.swirl))),
                ("channel", Value::Float(f64::from(layer.channel))),
                (
                    "tint",
                    Value::List(
                        layer
                            .tint
                            .iter()
                            .map(|c| Value::Float(f64::from(*c)))
                            .collect(),
                    ),
                ),
            ])
        })
        .collect();
    Value::map([
        ("name", Value::Str(def.name.clone())),
        ("kind", Value::Str(def.kind.as_str().to_string())),
        ("layers", Value::List(layers)),
        (
            "shadow_strength",
            Value::Float(f64::from(def.shadow_strength)),
        ),
        ("shadow_lo", Value::Float(f64::from(def.shadow_lo))),
        ("shadow_hi", Value::Float(f64::from(def.shadow_hi))),
        ("shadow_soft", Value::Float(f64::from(def.shadow_soft))),
        ("storm", Value::Float(f64::from(def.storm))),
        (
            "tint",
            Value::List(
                def.tint
                    .iter()
                    .map(|c| Value::Float(f64::from(*c)))
                    .collect(),
            ),
        ),
    ])
}

#[cfg(test)]
mod tests {
    use gwe_registry::{AddonId, ConflictPolicy, Ctx, Owner, RegistryError, Scope, Value};

    use crate::clouds::CloudType;

    use super::*;

    fn addon() -> AddonId {
        AddonId::parse("test_addon").unwrap()
    }

    #[test]
    fn builtins_cover_the_eight_cloud_profiles() {
        let reg = CloudLayerRegistry::builtin();
        assert_eq!(reg.len(), 8);
        assert_eq!(
            reg.names(),
            vec![
                "clear",
                "cirrus",
                "altocumulus",
                "cumulus",
                "stratus",
                "nimbus",
                "storm",
                "mixed"
            ]
        );
        let clear = reg.lookup("clear").unwrap();
        assert_eq!(clear.kind, CloudProfileKind::Clear);
        assert_eq!(clear.layers.len(), 1);
        assert_eq!(clear.layers[0].kind, CloudType::Cumulus);
        assert!((0.1..1.0).contains(&clear.shadow_strength));
        let storm = reg.lookup("STORM").unwrap();
        assert_eq!(storm.kind, CloudProfileKind::Storm);
        assert_eq!(storm.layers.len(), 2);
        assert_eq!(storm.layers[0].kind, CloudType::Cyclone);
        assert_eq!(storm.storm, 0.8);
        assert_eq!(reg.owner_of("cumulus"), Some(&Owner::builtin(BUILTIN_PROVIDER)));
        assert!(reg.lookup("nope").is_none());
        assert!(reg.validate().is_empty(), "{:?}", reg.validate());
        // Every profile kind has a deck matching CloudProfiles::by_kind.
        for kind in BUILTIN_CLOUD_KINDS {
            let def = reg.lookup(kind.as_str()).expect("builtin deck");
            let profile = CloudProfiles::by_kind(*kind);
            assert_eq!(def.layers.len(), profile.layers.len());
            assert_eq!(def.tint, profile.tint);
            assert_eq!(def.shadow_strength, profile.shadow_strength);
        }
        let value = cloud_layer_value(storm);
        assert_eq!(value.get("kind").and_then(Value::as_str), Some("storm"));
        assert_eq!(
            value.get("layers").and_then(Value::as_list).map(Vec::len),
            Some(2)
        );
    }

    #[test]
    fn addon_deck_override_deny_and_scope_cleanup() {
        let mut reg = CloudLayerRegistry::builtin();
        let mut ctx = Ctx::addon(addon());
        let mut custom = reg.lookup("cumulus").unwrap().clone();
        custom.layers.clear();
        assert_eq!(
            reg.register(custom.clone(), &mut ctx).unwrap(),
            RegisterOutcome::ReplacedConflict
        );
        assert_eq!(reg.owner_of("cumulus"), Some(&Owner::addon(addon())));
        assert!(reg.lookup("cumulus").unwrap().layers.is_empty());
        assert_eq!(reg.registry().conflicts().len(), 1);
        reg.registry_mut().set_policy(ConflictPolicy::Deny);
        let err = reg
            .register(custom, &mut Ctx::addon(AddonId::parse("other").unwrap()))
            .unwrap_err();
        assert!(matches!(err, RegistryError::Duplicate { .. }), "{err}");
        let mut ctx = Ctx::addon(addon());
        let mut extra = reg.lookup("cirrus").unwrap().clone();
        extra.name = "cirrus_mod".to_string();
        assert_eq!(
            reg.register(extra, &mut ctx).unwrap(),
            RegisterOutcome::Inserted
        );
        assert_eq!(reg.len(), 9);
        let scope = Scope::new(Owner::addon(addon()));
        assert_eq!(reg.remove_owner(scope.owner()), 2);
        assert_eq!(reg.len(), 7);
        // The overridden builtin deck went to the addon owner and is removed
        // with the scope; untouched builtins stay.
        assert!(reg.lookup("cumulus").is_none());
        assert!(reg.lookup("cirrus_mod").is_none());
        assert!(reg.lookup("clear").is_some());
    }

    #[test]
    fn invalid_deck_is_reported_by_validate() {
        let mut reg = CloudLayerRegistry::builtin();
        let mut ctx = Ctx::addon(addon());
        let mut broken = reg.lookup("nimbus").unwrap().clone();
        broken.shadow_lo = 0.9;
        broken.shadow_hi = 0.1;
        broken.storm = 2.0;
        broken.layers[0].coverage = 1.5;
        broken.layers[0].altitude = -5.0;
        broken.layers[0].scale = 0.0;
        let _ = reg.register(broken, &mut ctx);
        let issues = reg.validate();
        assert_eq!(issues.len(), 5, "{issues:?}");
        assert!(issues.iter().any(|i| i.contains("shadow_lo > shadow_hi")));
        assert!(issues.iter().any(|i| i.contains("storm")));
        assert!(issues.iter().any(|i| i.contains("coverage")));
        assert!(issues.iter().any(|i| i.contains("altitude")));
        assert!(issues.iter().any(|i| i.contains("scale")));
    }
}
