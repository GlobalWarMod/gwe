//! Navigation registries (plan 45 §4.7, API-2b).
//!
//! The `filter` and `search` modules keep owning the query model; this
//! module adds owner-tagged [`gwe_registry::Registry`] tables for the
//! extension points of the crate:
//!
//! | registry | record | built-in entries (source) |
//! |---|---|---|
//! | `nav.filters` | [`NavFilterDef`] | `default` ([`PathOptions::default`] + [`PathLimits::default`]), `no_steep` ([`PathOptions::forbid_steep`]) |
//! | `nav.links` | [`NavLinkDef`] | `flat`, `steep` ([`SteepThreshold::DEFAULT`] link classification) |
//! | `nav.area_costs` | [`AreaCostDef`] | `default` (neutral multiplier `1.0`, the default steep penalty) |
//!
//! * Built-ins go through `register_ordered` with `Ctx::builtin("gwe-nav")`
//!   (dogfooding §7.5).
//! * `*_value` projections turn records into patchable
//!   [`gwe_registry::Value`] maps.
//! * [`NavRegistries::validate`] checks the record invariants (a concrete link
//!   needs both endpoints, a cost multiplier must be finite and positive).
//!
//! The Lua side (`gwe.nav.*`) and `nav/*.toml` loading are wired to these
//! registries in API-2b (application integration).

use gwe_registry::{
    Ctx, HubError, Owner, Registry, RegistryError, RegistryHub, RegistryRef, RegisterOutcome,
    Value,
};

use crate::filter::SteepThreshold;
use crate::graph::NodeId;
use crate::search::{PathLimits, PathOptions};

/// Builtin provider id of the navigation layer.
pub const BUILTIN_PROVIDER: &str = "gwe-nav";

/// Registry name of the navigation filter profiles.
pub const REGISTRY_FILTERS: &str = "nav.filters";
/// Registry name of the dynamic navigation links.
pub const REGISTRY_LINKS: &str = "nav.links";
/// Registry name of the area cost multipliers.
pub const REGISTRY_AREA_COSTS: &str = "nav.area_costs";

/// Name of the neutral filter profile ([`PathOptions::default`]).
pub const FILTER_DEFAULT: &str = "default";
/// Name of the filter profile that forbids steep links.
pub const FILTER_NO_STEEP: &str = "no_steep";

/// Navigation filter profile: link policy plus query limits.
#[derive(Clone, Debug, PartialEq)]
pub struct NavFilterDef {
    /// Filter name (lower-case).
    pub name: String,
    /// Whether steep links may be traversed ([`PathOptions::allow_steep`]).
    pub allow_steep: bool,
    /// Cost multiplier of a steep link ([`PathOptions::steep_penalty`]).
    pub steep_penalty: f32,
    /// Threshold that classifies a link as steep ([`PathOptions::steep`]).
    pub steep: SteepThreshold,
    /// Limits applied to the queries of this profile.
    pub limits: PathLimits,
}

/// Kind of a navigation link.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum NavLinkKind {
    /// A normal link below the steep threshold.
    Flat,
    /// A link over the steep threshold ([`SteepThreshold::DEFAULT`]).
    Steep,
}

impl NavLinkKind {
    /// Stable lower-case name (`flat`, `steep`).
    pub fn name(self) -> &'static str {
        match self {
            NavLinkKind::Flat => "flat",
            NavLinkKind::Steep => "steep",
        }
    }
}

/// Dynamic navigation link descriptor (plan 45 §4.7 `NavLinkRegistry`):
/// doors, portals, teleports and other runtime links.
#[derive(Clone, Debug, PartialEq)]
pub struct NavLinkDef {
    /// Link name (lower-case).
    pub name: String,
    /// Kind of the link.
    pub kind: NavLinkKind,
    /// Whether the link can currently be traversed (doors toggle this).
    pub passable: bool,
    /// Cost multiplier of the link (`1.0` = unchanged).
    pub cost_scale: f32,
    /// Source node of a concrete link (`None` for a link-kind template).
    pub from: Option<NodeId>,
    /// Target node of a concrete link (`None` for a link-kind template).
    pub to: Option<NodeId>,
}

/// Area cost multiplier descriptor (plan 45 §4.7 `AreaCostRegistry`).
#[derive(Clone, Debug, PartialEq)]
pub struct AreaCostDef {
    /// Area name (lower-case).
    pub name: String,
    /// Cost multiplier of the area (`1.0` = neutral).
    pub cost_scale: f32,
}

/// Entry counts (and removed-entry counts) per navigation registry.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct NavRegistryCounts {
    /// Filter profiles.
    pub filters: usize,
    /// Dynamic links.
    pub links: usize,
    /// Area cost multipliers.
    pub areas: usize,
}

impl NavRegistryCounts {
    /// Total number of records across every registry.
    pub fn total(&self) -> usize {
        self.filters + self.links + self.areas
    }
}

/// Inconsistency found by [`NavRegistries::validate`].
#[derive(Clone, Debug, PartialEq)]
pub enum NavRegistryIssue {
    /// A concrete link has only one of `from`/`to`.
    IncompleteLink {
        /// Key of the offending record.
        key: String,
    },
    /// A cost multiplier is not finite or not positive.
    InvalidCostScale {
        /// Key of the offending record.
        key: String,
        /// The invalid multiplier.
        scale: f32,
    },
}

/// Owner-tagged navigation registries (plan 45 §4.7).
#[derive(Clone, Debug)]
pub struct NavRegistries {
    filters: Registry<String, NavFilterDef>,
    links: Registry<String, NavLinkDef>,
    areas: Registry<String, AreaCostDef>,
}

impl Default for NavRegistries {
    fn default() -> Self {
        Self::empty()
    }
}

impl NavRegistries {
    /// Empty registries (no built-in records).
    pub fn empty() -> Self {
        Self {
            filters: Registry::new(REGISTRY_FILTERS),
            links: Registry::new(REGISTRY_LINKS),
            areas: Registry::new(REGISTRY_AREA_COSTS),
        }
    }

    /// Empty registries pre-populated with the built-in navigation records
    /// ([`NavRegistries::register_builtins`]).
    pub fn with_builtins() -> Self {
        let mut out = Self::empty();
        out.register_builtins();
        out
    }

    /// Register the built-in records: the `default` and `no_steep` filter
    /// profiles, the `flat`/`steep` link kinds and the `default` area cost.
    /// Returns the number of registered records.
    pub fn register_builtins(&mut self) -> usize {
        let mut ctx = Ctx::builtin(BUILTIN_PROVIDER);
        let mut count = 0usize;
        let neutral = PathOptions::default();
        let filters = [
            NavFilterDef {
                name: FILTER_DEFAULT.to_string(),
                allow_steep: neutral.allow_steep,
                steep_penalty: neutral.steep_penalty,
                steep: neutral.steep,
                limits: PathLimits::default(),
            },
            NavFilterDef {
                name: FILTER_NO_STEEP.to_string(),
                allow_steep: neutral.forbid_steep().allow_steep,
                steep_penalty: neutral.steep_penalty,
                steep: neutral.steep,
                limits: PathLimits::default(),
            },
        ];
        for (index, def) in filters.into_iter().enumerate() {
            if self
                .filters
                .register_ordered(def.name.clone(), def, index as i32, &mut ctx)
                .is_ok()
            {
                count += 1;
            }
        }
        for (index, kind) in [NavLinkKind::Flat, NavLinkKind::Steep]
            .into_iter()
            .enumerate()
        {
            let def = NavLinkDef {
                name: kind.name().to_string(),
                kind,
                passable: true,
                cost_scale: 1.0,
                from: None,
                to: None,
            };
            if self
                .links
                .register_ordered(def.name.clone(), def, index as i32, &mut ctx)
                .is_ok()
            {
                count += 1;
            }
        }
        let area = AreaCostDef {
            name: "default".to_string(),
            cost_scale: 1.0,
        };
        if self
            .areas
            .register_ordered(area.name.clone(), area, 0, &mut ctx)
            .is_ok()
        {
            count += 1;
        }
        count
    }

    /// Register (or override) one filter profile; the key is the lower-cased
    /// name.
    pub fn register_filter(
        &mut self,
        def: NavFilterDef,
        ctx: &mut Ctx,
    ) -> Result<RegisterOutcome, RegistryError> {
        let key = def.name.to_ascii_lowercase();
        self.filters.register(key, def, ctx)
    }

    /// Register (or override) one dynamic link; the key is the lower-cased
    /// name.
    pub fn register_link(
        &mut self,
        def: NavLinkDef,
        ctx: &mut Ctx,
    ) -> Result<RegisterOutcome, RegistryError> {
        let key = def.name.to_ascii_lowercase();
        self.links.register(key, def, ctx)
    }

    /// Register (or override) one area cost; the key is the lower-cased name.
    pub fn register_area(
        &mut self,
        def: AreaCostDef,
        ctx: &mut Ctx,
    ) -> Result<RegisterOutcome, RegistryError> {
        let key = def.name.to_ascii_lowercase();
        self.areas.register(key, def, ctx)
    }

    /// Filter profile by name (ASCII case-insensitive).
    pub fn filter(&self, name: &str) -> Option<&NavFilterDef> {
        self.filters.get(&name.to_ascii_lowercase())
    }

    /// Dynamic link by name (ASCII case-insensitive).
    pub fn link(&self, name: &str) -> Option<&NavLinkDef> {
        self.links.get(&name.to_ascii_lowercase())
    }

    /// Area cost by name (ASCII case-insensitive).
    pub fn area(&self, name: &str) -> Option<&AreaCostDef> {
        self.areas.get(&name.to_ascii_lowercase())
    }

    /// Cost multiplier of an area; `1.0` (neutral) when the area is unknown.
    pub fn area_cost_scale(&self, name: &str) -> f32 {
        self.area(name).map_or(1.0, |area| area.cost_scale)
    }

    /// Filter profile registry.
    pub fn filters(&self) -> &Registry<String, NavFilterDef> {
        &self.filters
    }

    /// Mutable access to the filter profile registry.
    pub fn filters_mut(&mut self) -> &mut Registry<String, NavFilterDef> {
        &mut self.filters
    }

    /// Dynamic link registry.
    pub fn links(&self) -> &Registry<String, NavLinkDef> {
        &self.links
    }

    /// Mutable access to the dynamic link registry.
    pub fn links_mut(&mut self) -> &mut Registry<String, NavLinkDef> {
        &mut self.links
    }

    /// Area cost registry.
    pub fn areas(&self) -> &Registry<String, AreaCostDef> {
        &self.areas
    }

    /// Mutable access to the area cost registry.
    pub fn areas_mut(&mut self) -> &mut Registry<String, AreaCostDef> {
        &mut self.areas
    }

    /// Entry counts per registry.
    pub fn counts(&self) -> NavRegistryCounts {
        NavRegistryCounts {
            filters: self.filters.len(),
            links: self.links.len(),
            areas: self.areas.len(),
        }
    }

    /// Remove every record owned by `owner` (addon scope cleanup). Returns the
    /// number of removed records per registry.
    pub fn remove_owner(&mut self, owner: &Owner) -> NavRegistryCounts {
        NavRegistryCounts {
            filters: self.filters.remove_owner(owner),
            links: self.links.remove_owner(owner),
            areas: self.areas.remove_owner(owner),
        }
    }

    /// Check the record invariants: a concrete link needs both endpoints and
    /// every cost multiplier must be finite and positive.
    pub fn validate(&self) -> Result<(), Vec<NavRegistryIssue>> {
        let mut issues = Vec::new();
        for (key, entry) in self.links.iter() {
            if entry.value.from.is_some() != entry.value.to.is_some() {
                issues.push(NavRegistryIssue::IncompleteLink { key: key.clone() });
            }
            let scale = entry.value.cost_scale;
            if !scale.is_finite() || scale <= 0.0 {
                issues.push(NavRegistryIssue::InvalidCostScale {
                    key: key.clone(),
                    scale,
                });
            }
        }
        for (key, entry) in self.filters.iter() {
            let scale = entry.value.steep_penalty;
            if !scale.is_finite() || scale <= 0.0 {
                issues.push(NavRegistryIssue::InvalidCostScale {
                    key: key.clone(),
                    scale,
                });
            }
        }
        for (key, entry) in self.areas.iter() {
            let scale = entry.value.cost_scale;
            if !scale.is_finite() || scale <= 0.0 {
                issues.push(NavRegistryIssue::InvalidCostScale {
                    key: key.clone(),
                    scale,
                });
            }
        }
        if issues.is_empty() {
            Ok(())
        } else {
            Err(issues)
        }
    }

    /// Move the registries into a shared [`RegistryHub`] under
    /// `gwe-nav.registries`.
    pub fn into_hub(self, hub: &RegistryHub) -> Result<RegistryRef<Self>, HubError> {
        hub.insert("gwe-nav.registries", self)
    }
}

/// Project a filter profile to a patchable [`Value`] map (`name`,
/// `allow_steep`, `steep_penalty`, `max_dy`, `max_angle_deg`,
/// `max_expansions`, `max_path_nodes`, `heuristic_weight`, `snap_distance`).
pub fn filter_value(def: &NavFilterDef) -> Value {
    Value::map([
        ("name", Value::Str(def.name.clone())),
        ("allow_steep", Value::Bool(def.allow_steep)),
        ("steep_penalty", Value::Float(f64::from(def.steep_penalty))),
        ("max_dy", Value::Float(f64::from(def.steep.max_dy))),
        ("max_angle_deg", Value::Float(f64::from(def.steep.max_angle_deg))),
        (
            "max_expansions",
            Value::Int(i64::from(def.limits.max_expansions)),
        ),
        (
            "max_path_nodes",
            Value::Int(i64::from(def.limits.max_path_nodes)),
        ),
        (
            "heuristic_weight",
            Value::Float(f64::from(def.limits.heuristic_weight)),
        ),
        (
            "snap_distance",
            Value::Float(f64::from(def.limits.snap_distance)),
        ),
    ])
}

/// Project a dynamic link to a patchable [`Value`] map (`name`, `kind`,
/// `passable`, `cost_scale`, `from`, `to`).
pub fn link_value(def: &NavLinkDef) -> Value {
    Value::map([
        ("name", Value::Str(def.name.clone())),
        ("kind", Value::Str(def.kind.name().to_string())),
        ("passable", Value::Bool(def.passable)),
        ("cost_scale", Value::Float(f64::from(def.cost_scale))),
        (
            "from",
            def.from.map(|id| Value::Int(i64::from(id))).unwrap_or(Value::Null),
        ),
        (
            "to",
            def.to.map(|id| Value::Int(i64::from(id))).unwrap_or(Value::Null),
        ),
    ])
}

/// Project an area cost to a patchable [`Value`] map (`name`, `cost_scale`).
pub fn area_cost_value(def: &AreaCostDef) -> Value {
    Value::map([
        ("name", Value::Str(def.name.clone())),
        ("cost_scale", Value::Float(f64::from(def.cost_scale))),
    ])
}
