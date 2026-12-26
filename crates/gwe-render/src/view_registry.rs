//! Render view registry (plan 45 section 4.8, stage API-2b).
//!
//! [`crate::view`] defines the first-class cameras of a frame (`ViewId`,
//! `RenderView`, `ViewPriority`) and ships the default multi-camera set
//! (`default_views`). This module mirrors those views into an owner-tagged
//! [`Registry`]:
//!
//! * [`RenderViewRegistry::builtin`] registers the **3** built-in views of
//!   `default_views` - `primary` (`ViewId::PRIMARY`, swapchain, critical,
//!   every frame), `scope_lens` (`ViewId::SCOPE_LENS`, 320x320 offscreen,
//!   high) and `rear_view` (`ViewId::REAR_VIEW`, 320x180 offscreen, low,
//!   every 2nd frame) - with their real priority, interval, resolution scale,
//!   layer mask, LOD bias and distance.
//! * [`view_value`] projects a view to a patchable [`Value`] map.
//!
//! The registry is data only: the multi-view renderer keeps its own
//! `Vec<RenderView>` and is untouched.

use gwe_registry::{
    Ctx, HubError, Owner, RegisterOutcome, Registry, RegistryError, RegistryHub, RegistryRef, Value,
};

use crate::view::{default_views, RenderView, ViewId, ViewPriority, ViewTarget};

/// Builtin provider id of the built-in render data (dogfooding section 7.5).
pub const BUILTIN_PROVIDER: &str = "gwe-render";

/// Registry name of the render views.
pub const VIEW_REGISTRY_NAME: &str = "render_views";

/// Registry key of a view id: the three built-in ids have stable names,
/// other ids become `view_<n>`.
pub fn view_key(id: ViewId) -> String {
    match id {
        ViewId::PRIMARY => "primary".to_string(),
        ViewId::SCOPE_LENS => "scope_lens".to_string(),
        ViewId::REAR_VIEW => "rear_view".to_string(),
        other => format!("view_{}", other.0),
    }
}

/// Stable lower-case name of a view priority (`critical`, `high`, `low`).
pub fn view_priority_name(priority: ViewPriority) -> &'static str {
    match priority {
        ViewPriority::Critical => "critical",
        ViewPriority::High => "high",
        ViewPriority::Low => "low",
    }
}

/// One render view descriptor (plan 45 section 4.8): the camera id, its
/// priority / cadence and the target geometry of the view.
#[derive(Clone, Debug, PartialEq)]
pub struct ViewDef {
    /// Numeric view id (`ViewId::0`).
    pub id: u32,
    /// Lower-case registry key (`primary`, `scope_lens`, `rear_view`).
    pub name: String,
    /// Display name of the view as built by `default_views` (`Primary`).
    pub title: String,
    /// Scheduling priority (critical views render every frame).
    pub priority: ViewPriority,
    /// Render every Nth frame (`1` = every frame).
    pub frame_interval: u32,
    /// Resolution scale applied to the offscreen target size.
    pub resolution_scale: f32,
    /// Layer mask selecting which scene layers are visible.
    pub layer_mask: u32,
    /// LOD bias of the view.
    pub lod_bias: f32,
    /// Maximum draw distance in metres.
    pub max_distance: f32,
    /// `true` when the view presents to the window swapchain.
    pub swapchain: bool,
    /// Offscreen target size `(width, height)` for non-swapchain views.
    pub offscreen: Option<(u32, u32)>,
}

/// Converts a `RenderView` of the default set into a registry record.
fn view_def(view: &RenderView) -> ViewDef {
    let (swapchain, offscreen) = match view.target {
        ViewTarget::Swapchain => (true, None),
        ViewTarget::Offscreen { width, height } => (false, Some((width, height))),
    };
    ViewDef {
        id: view.id.0,
        name: view_key(view.id),
        title: view.name.clone(),
        priority: view.priority,
        frame_interval: view.frame_interval,
        resolution_scale: view.resolution_scale,
        layer_mask: view.layer_mask,
        lod_bias: view.lod_bias,
        max_distance: view.max_distance,
        swapchain,
        offscreen,
    }
}

/// Owner-tagged render view registry (plan 45 section 4.8).
#[derive(Clone, Debug)]
pub struct RenderViewRegistry {
    views: Registry<String, ViewDef>,
}

impl Default for RenderViewRegistry {
    fn default() -> Self {
        Self::empty()
    }
}

impl RenderViewRegistry {
    /// Empty registry.
    pub fn empty() -> Self {
        Self {
            views: Registry::new(VIEW_REGISTRY_NAME),
        }
    }

    /// Registry pre-populated with the 3 built-in views of `default_views`.
    pub fn builtin() -> Self {
        let mut out = Self::empty();
        let mut ctx = Ctx::builtin(BUILTIN_PROVIDER);
        for (index, view) in default_views((1280, 720)).iter().enumerate() {
            let def = view_def(view);
            let _ = out
                .views
                .register_ordered(def.name.clone(), def, index as i32, &mut ctx);
        }
        out
    }

    /// Register (or override) one view (key = lower-cased name).
    pub fn register(
        &mut self,
        def: ViewDef,
        ctx: &mut Ctx,
    ) -> Result<RegisterOutcome, RegistryError> {
        let key = def.name.to_ascii_lowercase();
        self.views.register(key, def, ctx)
    }

    /// View by registry name (ASCII case-insensitive).
    pub fn lookup(&self, name: &str) -> Option<&ViewDef> {
        self.views.get(&name.to_ascii_lowercase())
    }

    /// View by numeric id (`ViewId`).
    pub fn lookup_id(&self, id: ViewId) -> Option<&ViewDef> {
        self.views
            .iter()
            .find(|(_, entry)| entry.value.id == id.0)
            .map(|(_, entry)| &entry.value)
    }

    /// Registered view names in iteration order.
    pub fn names(&self) -> Vec<&str> {
        self.views.iter().map(|(key, _)| key.as_str()).collect()
    }

    /// Number of registered views.
    pub fn len(&self) -> usize {
        self.views.len()
    }

    /// True when no view is registered.
    pub fn is_empty(&self) -> bool {
        self.views.is_empty()
    }

    /// Owner of a view, if registered.
    pub fn owner_of(&self, name: &str) -> Option<&Owner> {
        self.views
            .get_entry(&name.to_ascii_lowercase())
            .map(|entry| &entry.owner)
    }

    /// Remove every view owned by `owner` (addon scope cleanup).
    pub fn remove_owner(&mut self, owner: &Owner) -> usize {
        self.views.remove_owner(owner)
    }

    /// Move the registry into a shared [`RegistryHub`] as
    /// `gwe-render.views`.
    pub fn into_hub(self, hub: &RegistryHub) -> Result<RegistryRef<Self>, HubError> {
        hub.insert("gwe-render.views", self)
    }

    /// Underlying registry.
    pub fn registry(&self) -> &Registry<String, ViewDef> {
        &self.views
    }

    /// Mutable access to the underlying registry (conflict policy, `patch`).
    pub fn registry_mut(&mut self) -> &mut Registry<String, ViewDef> {
        &mut self.views
    }

    /// Self-consistency check: lower-case name, `frame_interval >= 1`,
    /// resolution scale inside the `0.05..=4.0` clamp of
    /// `RenderView::render_size`, finite LOD bias, positive distance and
    /// non-zero offscreen dimensions.
    pub fn validate(&self) -> Vec<String> {
        let mut issues = Vec::new();
        for (key, entry) in self.views.iter() {
            let def = &entry.value;
            if def.name.is_empty() || def.name != def.name.to_ascii_lowercase() {
                issues.push(format!("view '{key}': name must be lower-case and non-empty"));
            }
            if key.as_str() != def.name {
                issues.push(format!(
                    "view '{key}': key does not match the name '{}'",
                    def.name
                ));
            }
            if def.frame_interval == 0 {
                issues.push(format!("view '{key}': frame_interval must be >= 1"));
            }
            if !def.resolution_scale.is_finite() || !(0.05..=4.0).contains(&def.resolution_scale) {
                issues.push(format!(
                    "view '{key}': resolution_scale {} outside 0.05..=4.0",
                    def.resolution_scale
                ));
            }
            if !def.lod_bias.is_finite() {
                issues.push(format!("view '{key}': lod_bias is not finite"));
            }
            if !def.max_distance.is_finite() || def.max_distance <= 0.0 {
                issues.push(format!("view '{key}': max_distance must be finite and > 0"));
            }
            if let Some((width, height)) = def.offscreen {
                if width == 0 || height == 0 {
                    issues.push(format!("view '{key}': offscreen target must be non-zero"));
                }
            }
        }
        issues
    }
}

/// Project a view descriptor to a patchable [`Value`] map (`id`, `name`,
/// `title`, `priority`, `frame_interval`, `resolution_scale`, `layer_mask`,
/// `lod_bias`, `max_distance`, `swapchain`, `offscreen`).
pub fn view_value(def: &ViewDef) -> Value {
    Value::map([
        ("id", Value::Int(i64::from(def.id))),
        ("name", Value::Str(def.name.clone())),
        ("title", Value::Str(def.title.clone())),
        (
            "priority",
            Value::Str(view_priority_name(def.priority).to_string()),
        ),
        (
            "frame_interval",
            Value::Int(i64::from(def.frame_interval)),
        ),
        (
            "resolution_scale",
            Value::Float(f64::from(def.resolution_scale)),
        ),
        ("layer_mask", Value::Int(i64::from(def.layer_mask))),
        ("lod_bias", Value::Float(f64::from(def.lod_bias))),
        ("max_distance", Value::Float(f64::from(def.max_distance))),
        ("swapchain", Value::Bool(def.swapchain)),
        (
            "offscreen",
            match def.offscreen {
                Some((width, height)) => Value::List(vec![
                    Value::Int(i64::from(width)),
                    Value::Int(i64::from(height)),
                ]),
                None => Value::Null,
            },
        ),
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
    fn builtins_cover_the_three_default_views() {
        let reg = RenderViewRegistry::builtin();
        assert_eq!(reg.len(), 3);
        assert_eq!(reg.names(), vec!["primary", "scope_lens", "rear_view"]);
        let primary = reg.lookup("primary").unwrap();
        assert_eq!(primary.id, ViewId::PRIMARY.0);
        assert_eq!(primary.title, "Primary");
        assert_eq!(primary.priority, ViewPriority::Critical);
        assert!(primary.swapchain && primary.offscreen.is_none());
        assert_eq!(primary.frame_interval, 1);
        assert_eq!(primary.resolution_scale, 1.0);
        assert_eq!(primary.layer_mask, 0xFFFF_FFFF);
        assert_eq!(primary.max_distance, 200.0);
        let scope = reg.lookup_id(ViewId::SCOPE_LENS).unwrap();
        assert_eq!(scope.name, "scope_lens");
        assert_eq!(scope.priority, ViewPriority::High);
        assert_eq!(scope.offscreen, Some((320, 320)));
        assert!(!scope.swapchain);
        let rear = reg.lookup("REAR_VIEW").unwrap();
        assert_eq!(rear.id, ViewId::REAR_VIEW.0);
        assert_eq!(rear.priority, ViewPriority::Low);
        assert_eq!(rear.frame_interval, 2);
        assert_eq!(rear.offscreen, Some((320, 180)));
        assert_eq!(rear.lod_bias, 1.0);
        assert_eq!(
            reg.owner_of("primary"),
            Some(&Owner::builtin(BUILTIN_PROVIDER))
        );
        assert!(reg.lookup("nope").is_none());
        assert!(reg.lookup_id(ViewId(99)).is_none());
        assert!(reg.validate().is_empty(), "{:?}", reg.validate());
        let value = view_value(primary);
        assert_eq!(value.get("priority").and_then(Value::as_str), Some("critical"));
        assert_eq!(value.get("offscreen"), Some(&Value::Null));
        assert_eq!(
            view_value(rear).get("offscreen").and_then(Value::as_list).map(Vec::len),
            Some(2)
        );
        assert_eq!(view_key(ViewId(7)), "view_7");
        assert_eq!(view_priority_name(ViewPriority::Low), "low");
    }

    #[test]
    fn addon_view_override_deny_scope_and_validation() {
        let mut reg = RenderViewRegistry::builtin();
        let mut ctx = Ctx::addon(addon());
        let mut copy = reg.lookup("scope_lens").unwrap().clone();
        copy.resolution_scale = 0.5;
        assert_eq!(
            reg.register(copy.clone(), &mut ctx).unwrap(),
            RegisterOutcome::ReplacedConflict
        );
        assert_eq!(reg.lookup("scope_lens").unwrap().resolution_scale, 0.5);
        assert_eq!(reg.registry().conflicts().len(), 1);
        assert_eq!(reg.owner_of("scope_lens"), Some(&Owner::addon(addon())));
        reg.registry_mut().set_policy(ConflictPolicy::Deny);
        let err = reg
            .register(copy, &mut Ctx::addon(AddonId::parse("other").unwrap()))
            .unwrap_err();
        assert!(matches!(err, RegistryError::Duplicate { .. }), "{err}");
        let mut ctx = Ctx::addon(addon());
        assert_eq!(
            reg.register(
                ViewDef {
                    id: 5,
                    name: "mod_radar".to_string(),
                    title: "ModRadar".to_string(),
                    priority: ViewPriority::Low,
                    frame_interval: 3,
                    resolution_scale: 0.25,
                    layer_mask: 0x0000_FFFF,
                    lod_bias: 0.0,
                    max_distance: 50.0,
                    swapchain: false,
                    offscreen: Some((128, 128)),
                },
                &mut ctx,
            )
            .unwrap(),
            RegisterOutcome::Inserted
        );
        assert_eq!(reg.len(), 4);
        assert_eq!(reg.lookup_id(ViewId(5)).unwrap().name, "mod_radar");
        assert!(reg.validate().is_empty(), "{:?}", reg.validate());
        let scope = Scope::new(Owner::addon(addon()));
        assert_eq!(reg.remove_owner(scope.owner()), 2);
        assert_eq!(reg.len(), 2);
        // The overridden builtin view went to the addon owner and is removed
        // with the scope; the untouched views stay.
        assert!(reg.lookup("scope_lens").is_none());
        assert!(reg.lookup("mod_radar").is_none());
        assert!(reg.lookup("primary").is_some());
        // Invalid view.
        let mut bad = RenderViewRegistry::builtin();
        let mut bad_ctx = Ctx::addon(addon());
        let _ = bad.register(
            ViewDef {
                id: 9,
                name: "Broken".to_string(),
                title: "Broken".to_string(),
                priority: ViewPriority::Low,
                frame_interval: 0,
                resolution_scale: 9.0,
                layer_mask: 0,
                lod_bias: f32::NAN,
                max_distance: 0.0,
                swapchain: false,
                offscreen: Some((0, 64)),
            },
            &mut bad_ctx,
        );
        let issues = bad.validate();
        assert_eq!(issues.len(), 7, "{issues:?}");
        assert!(issues.iter().any(|i| i.contains("lower-case")));
        assert!(issues.iter().any(|i| i.contains("key does not match")));
        assert!(issues.iter().any(|i| i.contains("frame_interval")));
        assert!(issues.iter().any(|i| i.contains("resolution_scale")));
        assert!(issues.iter().any(|i| i.contains("lod_bias")));
        assert!(issues.iter().any(|i| i.contains("max_distance")));
        assert!(issues.iter().any(|i| i.contains("offscreen")));
    }
}
