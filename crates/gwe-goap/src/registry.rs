//! GOAP registries (plan 45 §4.6, API-2b).
//!
//! [`crate::domain::Domain`] stays the planner input; this module describes
//! the built-in domains as owner-tagged [`gwe_registry::Registry`] records so
//! addons can add domains, actions, goals, evaluators, planners and world
//! property types with explicit owners, order and conflict policy:
//!
//! | registry | record | built-in entries (source) |
//! |---|---|---|
//! | `goap.domains` | [`GoapDomainDef`] | 3: `npc` ([`crate::sim::sim_domain`]), `synthetic` and `stalker` ([`crate::demo`]) |
//! | `goap.actions` | [`GoapActionDef`] | 8 + 28 + 9 actions of those domains, keys `<domain>.<action>` |
//! | `goap.goals` | [`GoapGoalDef`] | 3 + 8 + 4 goals, keys `<domain>.<goal>` |
//! | `goap.evaluators` | [`GoapEvaluatorDef`] | every dynamic cost/priority function of those domains, keys `<domain>.<name>.cost`/`.priority` |
//! | `goap.planners` | [`GoapPlannerDef`] | `default` ([`PlanLimits::default`]) |
//! | `goap.world_properties` | [`WorldPropertyDef`] | the fact/number constants of the three domains, keys `<domain>.<property>` |
//!
//! * [`GoapRegistries::register_domain`] fills all five registries from a
//!   [`Domain`] value (built-ins use the same path with
//!   `Ctx::builtin("gwe-goap")`, dogfooding §7.5).
//! * `*_value` projections turn records into patchable
//!   [`gwe_registry::Value`] maps.
//! * [`GoapRegistries::validate`] checks the cross-registry references
//!   (action → domain, action/goal → world property).
//!
//! The Lua side (`gwe.goap.*`) and `goap/*.toml` loading are wired to these
//! registries in API-2b (application integration).

mod properties;
mod values;

pub use properties::PropertyEntry;
pub use values::{
    action_value, domain_value, evaluator_value, goal_value, planner_value, property_value,
};

use properties::{
    property_key, property_name, NPC_PROPERTIES, STALKER_PROPERTIES, SYNTHETIC_PROPERTIES,
};
use gwe_registry::{
    Ctx, HubError, Owner, Registry, RegistryError, RegistryHub, RegistryRef, RegisterOutcome,
};

use crate::demo::{stalker_domain, synthetic_domain};
use crate::domain::{CostDef, Domain, ExecutorKind, PriorityDef};
use crate::planner::PlanLimits;
use crate::sim::sim_domain;

/// Builtin provider id of the GOAP layer.
pub const BUILTIN_PROVIDER: &str = "gwe-goap";

/// Registry name of the GOAP domains.
pub const REGISTRY_DOMAINS: &str = "goap.domains";
/// Registry name of the GOAP actions.
pub const REGISTRY_ACTIONS: &str = "goap.actions";
/// Registry name of the GOAP goals.
pub const REGISTRY_GOALS: &str = "goap.goals";
/// Registry name of the GOAP cost/priority evaluators.
pub const REGISTRY_EVALUATORS: &str = "goap.evaluators";
/// Registry name of the GOAP planners.
pub const REGISTRY_PLANNERS: &str = "goap.planners";
/// Registry name of the GOAP world property types.
pub const REGISTRY_PROPERTIES: &str = "goap.world_properties";

/// Name of the built-in planner ([`PlanLimits::default`]).
pub const PLANNER_DEFAULT: &str = "default";

/// Kind of a world property of a GOAP domain.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum WorldPropertyKind {
    /// Boolean fact ([`crate::state::Fact`]).
    Fact,
    /// Numeric variable ([`crate::state::NumSlot`]).
    Number,
}

impl WorldPropertyKind {
    /// Stable lower-case name (`fact`, `number`).
    pub fn name(self) -> &'static str {
        match self {
            WorldPropertyKind::Fact => "fact",
            WorldPropertyKind::Number => "number",
        }
    }
}

/// World property type descriptor (plan 45 §4.6 `WorldPropertyRegistry`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WorldPropertyDef {
    /// Domain the property belongs to.
    pub domain: String,
    /// Property name (lower-case).
    pub name: String,
    /// Fact or numeric variable.
    pub kind: WorldPropertyKind,
    /// Index of the fact / numeric slot inside the domain.
    pub index: u32,
}

/// GOAP domain descriptor (plan 45 §4.6 `GoapDomainRegistry`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GoapDomainDef {
    /// Domain name (lower-case).
    pub name: String,
    /// Number of registered actions.
    pub actions: usize,
    /// Number of registered goals.
    pub goals: usize,
    /// Number of world properties known to the registry.
    pub properties: usize,
    /// Source of the domain (`gwe-goap::sim::sim_domain`, ...).
    pub source: String,
}

/// Action descriptor (plan 45 §4.6 `GoapActionRegistry`).
#[derive(Clone, Debug, PartialEq)]
pub struct GoapActionDef {
    /// Action name (lower-case, [`ActionDef::name`]).
    pub name: String,
    /// Domain the action belongs to.
    pub domain: String,
    /// Action id inside the domain ([`crate::domain::ActionDef::id`]).
    pub id: u32,
    /// Static cost; `None` when the cost is a dynamic function
    /// ([`CostDef::Dynamic`]).
    pub cost: Option<f32>,
    /// Execution backend ([`ExecutorKind`]).
    pub executor: ExecutorKind,
    /// Free-form tag bits.
    pub tags: u32,
    /// World property keys read by the precondition.
    pub preconditions: Vec<String>,
    /// World property keys written by the effect.
    pub effects: Vec<String>,
}

/// Goal descriptor (plan 45 §4.6 `GoapGoalRegistry`).
#[derive(Clone, Debug, PartialEq)]
pub struct GoapGoalDef {
    /// Goal name (lower-case, [`crate::domain::GoalDef::name`]).
    pub name: String,
    /// Domain the goal belongs to.
    pub domain: String,
    /// Goal id inside the domain ([`crate::domain::GoalDef::id`]).
    pub id: u32,
    /// Static priority; `None` for a dynamic utility function.
    pub priority: Option<f32>,
    /// Whether the goal may preempt the current plan.
    pub interrupt: bool,
    /// World property keys referenced by the goal condition.
    pub properties: Vec<String>,
}

/// Kind of a GOAP evaluator.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum EvaluatorKind {
    /// Dynamic action cost ([`CostDef::Dynamic`]).
    Cost,
    /// Dynamic goal priority ([`PriorityDef::Dynamic`]).
    Priority,
}

impl EvaluatorKind {
    /// Stable lower-case name (`cost`, `priority`).
    pub fn name(self) -> &'static str {
        match self {
            EvaluatorKind::Cost => "cost",
            EvaluatorKind::Priority => "priority",
        }
    }
}

/// Evaluator descriptor (plan 45 §4.6 `GoapEvaluatorRegistry`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GoapEvaluatorDef {
    /// Evaluator name (lower-case, `<domain>.<action>.cost`).
    pub name: String,
    /// Domain the evaluator belongs to.
    pub domain: String,
    /// Cost or priority function.
    pub kind: EvaluatorKind,
}

/// Planner descriptor (plan 45 §4.6 `GoapPlannerRegistry`).
#[derive(Clone, Debug, PartialEq)]
pub struct GoapPlannerDef {
    /// Planner name (lower-case).
    pub name: String,
    /// Limits the planner is configured with ([`PlanLimits`]).
    pub limits: PlanLimits,
    /// True when the planner can run deterministic parallel batches
    /// ([`crate::planner::plan_batch`]).
    pub supports_batch: bool,
    /// True when the planner is resumable time-sliced
    /// ([`crate::planner::Planner::plan_step`]).
    pub time_sliced: bool,
}

/// Entry counts (and removed-entry counts) per GOAP registry.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct GoapRegistryCounts {
    /// Domains.
    pub domains: usize,
    /// Actions.
    pub actions: usize,
    /// Goals.
    pub goals: usize,
    /// Evaluators.
    pub evaluators: usize,
    /// Planners.
    pub planners: usize,
    /// World properties.
    pub properties: usize,
}

impl GoapRegistryCounts {
    /// Total number of records across every registry.
    pub fn total(&self) -> usize {
        self.domains + self.actions + self.goals + self.evaluators + self.planners + self.properties
    }
}

/// Inconsistency found by [`GoapRegistries::validate`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum GoapRegistryIssue {
    /// A record references a domain that is not registered.
    UnknownDomain {
        /// Registry of the offending record.
        registry: String,
        /// Key of the offending record.
        key: String,
        /// Domain referenced by the record.
        domain: String,
    },
    /// An action or goal references a world property that is not registered.
    UnknownProperty {
        /// Registry of the offending record.
        registry: String,
        /// Key of the offending record.
        key: String,
        /// Property key referenced by the record.
        property: String,
    },
}


/// Owner-tagged GOAP registries (plan 45 §4.6).
#[derive(Clone, Debug)]
pub struct GoapRegistries {
    domains: Registry<String, GoapDomainDef>,
    actions: Registry<String, GoapActionDef>,
    goals: Registry<String, GoapGoalDef>,
    evaluators: Registry<String, GoapEvaluatorDef>,
    planners: Registry<String, GoapPlannerDef>,
    properties: Registry<String, WorldPropertyDef>,
}

impl Default for GoapRegistries {
    fn default() -> Self {
        Self::empty()
    }
}

impl GoapRegistries {
    /// Empty registries (no built-in records).
    pub fn empty() -> Self {
        Self {
            domains: Registry::new(REGISTRY_DOMAINS),
            actions: Registry::new(REGISTRY_ACTIONS),
            goals: Registry::new(REGISTRY_GOALS),
            evaluators: Registry::new(REGISTRY_EVALUATORS),
            planners: Registry::new(REGISTRY_PLANNERS),
            properties: Registry::new(REGISTRY_PROPERTIES),
        }
    }

    /// Empty registries pre-populated with the built-in GOAP records
    /// ([`GoapRegistries::register_builtins`]).
    pub fn with_builtins() -> Self {
        let mut out = Self::empty();
        out.register_builtins();
        out
    }

    /// Register the built-in records: the `npc`, `synthetic` and `stalker`
    /// domains with their actions, goals, evaluators and world properties plus
    /// the `default` planner. Returns the number of registered records.
    pub fn register_builtins(&mut self) -> usize {
        let mut ctx = Ctx::builtin(BUILTIN_PROVIDER);
        let mut count = 0usize;
        count += self.register_domain(
            "npc",
            &sim_domain(),
            "gwe-goap::sim::sim_domain",
            &NPC_PROPERTIES,
            &mut ctx,
        );
        count += self.register_domain(
            "synthetic",
            &synthetic_domain(),
            "gwe-goap::demo::synthetic_domain",
            &SYNTHETIC_PROPERTIES,
            &mut ctx,
        );
        count += self.register_domain(
            "stalker",
            &stalker_domain(),
            "gwe-goap::demo::stalker_domain",
            &STALKER_PROPERTIES,
            &mut ctx,
        );
        let planner = GoapPlannerDef {
            name: PLANNER_DEFAULT.to_string(),
            limits: PlanLimits::default(),
            supports_batch: true,
            time_sliced: true,
        };
        if self
            .planners
            .register_ordered(planner.name.clone(), planner, 0, &mut ctx)
            .is_ok()
        {
            count += 1;
        }
        count
    }

    /// Mirror a [`Domain`] into the registries under `name`: the domain record,
    /// its world properties (from `properties`, plus any property index used by
    /// a condition/effect that the table does not name), its actions, goals and
    /// one evaluator per dynamic cost/priority function. Returns the number of
    /// registered records.
    pub fn register_domain(
        &mut self,
        name: &str,
        domain: &Domain,
        source: &str,
        properties: &[PropertyEntry],
        ctx: &mut Ctx,
    ) -> usize {
        let domain_key = name.to_ascii_lowercase();
        let mut count = 0usize;
        for (index, (property, kind, slot)) in properties.iter().enumerate() {
            let def = WorldPropertyDef {
                domain: domain_key.clone(),
                name: (*property).to_string(),
                kind: *kind,
                index: *slot,
            };
            if self
                .properties
                .register_ordered(property_key(&domain_key, property), def, index as i32, ctx)
                .is_ok()
            {
                count += 1;
            }
        }
        // Resolve every property key referenced by the domain, registering the
        // ones without a table entry (`fact_<i>`/`num_<i>`).
        let resolve = |properties_registry: &mut Registry<String, WorldPropertyDef>,
                       kind: WorldPropertyKind,
                       index: u32,
                       ctx: &mut Ctx| {
            let property = property_name(properties, kind, index);
            let key = property_key(&domain_key, &property);
            if !properties_registry.contains(&key) {
                let def = WorldPropertyDef {
                    domain: domain_key.clone(),
                    name: property,
                    kind,
                    index,
                };
                let _ = properties_registry.register(key.clone(), def, ctx);
            }
            key
        };
        let mut actions = 0usize;
        for (index, action) in domain.actions().iter().enumerate() {
            let mut preconditions = Vec::new();
            for fact in action
                .precondition
                .required_facts()
                .into_iter()
                .chain(action.precondition.forbidden_facts())
            {
                preconditions.push(resolve(&mut self.properties, WorldPropertyKind::Fact, u32::from(fact), ctx));
            }
            for cond in action.precondition.num_conditions() {
                preconditions.push(resolve(&mut self.properties, WorldPropertyKind::Number, u32::from(cond.slot), ctx));
            }
            let mut effects = Vec::new();
            for fact in action
                .effect
                .set_facts()
                .into_iter()
                .chain(action.effect.cleared_facts())
            {
                effects.push(resolve(&mut self.properties, WorldPropertyKind::Fact, u32::from(fact), ctx));
            }
            for effect in action.effect.num_effects() {
                effects.push(resolve(&mut self.properties, WorldPropertyKind::Number, u32::from(effect.slot), ctx));
            }
            let action_name = action.name.to_ascii_lowercase();
            let def = GoapActionDef {
                name: action_name.clone(),
                domain: domain_key.clone(),
                id: action.id(),
                cost: match &action.cost {
                    CostDef::Static(cost) => Some(*cost),
                    CostDef::Dynamic(_) => None,
                },
                executor: action.executor,
                tags: action.tags,
                preconditions,
                effects,
            };
            let key = property_key(&domain_key, &action_name);
            if self.actions.register_ordered(key, def, index as i32, ctx).is_ok() {
                actions += 1;
                count += 1;
            }
            if matches!(action.cost, CostDef::Dynamic(_)) {
                let evaluator = GoapEvaluatorDef {
                    name: format!("{domain_key}.{action_name}.cost"),
                    domain: domain_key.clone(),
                    kind: EvaluatorKind::Cost,
                };
                if self
                    .evaluators
                    .register_ordered(evaluator.name.clone(), evaluator, index as i32, ctx)
                    .is_ok()
                {
                    count += 1;
                }
            }
        }
        let mut goals = 0usize;
        for (index, goal) in domain.goals().iter().enumerate() {
            let mut referenced = Vec::new();
            for fact in goal
                .condition
                .required_facts()
                .into_iter()
                .chain(goal.condition.forbidden_facts())
            {
                referenced.push(resolve(&mut self.properties, WorldPropertyKind::Fact, u32::from(fact), ctx));
            }
            for cond in goal.condition.num_conditions() {
                referenced.push(resolve(&mut self.properties, WorldPropertyKind::Number, u32::from(cond.slot), ctx));
            }
            let goal_name = goal.name.to_ascii_lowercase();
            let def = GoapGoalDef {
                name: goal_name.clone(),
                domain: domain_key.clone(),
                id: goal.id(),
                priority: match &goal.priority {
                    PriorityDef::Static(priority) => Some(*priority),
                    PriorityDef::Dynamic(_) => None,
                },
                interrupt: goal.interrupt,
                properties: referenced,
            };
            let key = property_key(&domain_key, &goal_name);
            if self.goals.register_ordered(key, def, index as i32, ctx).is_ok() {
                goals += 1;
                count += 1;
            }
            if matches!(goal.priority, PriorityDef::Dynamic(_)) {
                let evaluator = GoapEvaluatorDef {
                    name: format!("{domain_key}.{goal_name}.priority"),
                    domain: domain_key.clone(),
                    kind: EvaluatorKind::Priority,
                };
                if self
                    .evaluators
                    .register_ordered(evaluator.name.clone(), evaluator, index as i32, ctx)
                    .is_ok()
                {
                    count += 1;
                }
            }
        }
        let properties_known = self
            .properties
            .iter()
            .filter(|(_, entry)| entry.value.domain == domain_key)
            .count();
        let def = GoapDomainDef {
            name: domain_key.clone(),
            actions,
            goals,
            properties: properties_known,
            source: source.to_string(),
        };
        if self.domains.register(domain_key, def, ctx).is_ok() {
            count += 1;
        }
        count
    }

    /// Register (or override) one domain descriptor; the key is the lower-cased
    /// domain name.
    pub fn register_domain_def(
        &mut self,
        def: GoapDomainDef,
        ctx: &mut Ctx,
    ) -> Result<RegisterOutcome, RegistryError> {
        let key = def.name.to_ascii_lowercase();
        self.domains.register(key, def, ctx)
    }

    /// Register (or override) one action; the key is the lower-cased
    /// `<domain>.<name>`.
    pub fn register_action(
        &mut self,
        def: GoapActionDef,
        ctx: &mut Ctx,
    ) -> Result<RegisterOutcome, RegistryError> {
        let key = property_key(&def.domain, &def.name);
        self.actions.register(key, def, ctx)
    }

    /// Register (or override) one goal; the key is the lower-cased
    /// `<domain>.<name>`.
    pub fn register_goal(
        &mut self,
        def: GoapGoalDef,
        ctx: &mut Ctx,
    ) -> Result<RegisterOutcome, RegistryError> {
        let key = property_key(&def.domain, &def.name);
        self.goals.register(key, def, ctx)
    }

    /// Register (or override) one evaluator; the key is the lower-cased
    /// evaluator name.
    pub fn register_evaluator(
        &mut self,
        def: GoapEvaluatorDef,
        ctx: &mut Ctx,
    ) -> Result<RegisterOutcome, RegistryError> {
        let key = def.name.to_ascii_lowercase();
        self.evaluators.register(key, def, ctx)
    }

    /// Register (or override) one planner; the key is the lower-cased planner
    /// name.
    pub fn register_planner(
        &mut self,
        def: GoapPlannerDef,
        ctx: &mut Ctx,
    ) -> Result<RegisterOutcome, RegistryError> {
        let key = def.name.to_ascii_lowercase();
        self.planners.register(key, def, ctx)
    }

    /// Register (or override) one world property; the key is the lower-cased
    /// `<domain>.<name>`.
    pub fn register_property(
        &mut self,
        def: WorldPropertyDef,
        ctx: &mut Ctx,
    ) -> Result<RegisterOutcome, RegistryError> {
        let key = property_key(&def.domain, &def.name);
        self.properties.register(key, def, ctx)
    }

    /// Domain by name (ASCII case-insensitive).
    pub fn domain(&self, name: &str) -> Option<&GoapDomainDef> {
        self.domains.get(&name.to_ascii_lowercase())
    }

    /// Action by `<domain>.<name>` (ASCII case-insensitive).
    pub fn action(&self, domain: &str, name: &str) -> Option<&GoapActionDef> {
        self.actions
            .get(&property_key(&domain.to_ascii_lowercase(), &name.to_ascii_lowercase()))
    }

    /// Goal by `<domain>.<name>` (ASCII case-insensitive).
    pub fn goal(&self, domain: &str, name: &str) -> Option<&GoapGoalDef> {
        self.goals
            .get(&property_key(&domain.to_ascii_lowercase(), &name.to_ascii_lowercase()))
    }

    /// Evaluator by name (ASCII case-insensitive).
    pub fn evaluator(&self, name: &str) -> Option<&GoapEvaluatorDef> {
        self.evaluators.get(&name.to_ascii_lowercase())
    }

    /// Planner by name (ASCII case-insensitive).
    pub fn planner(&self, name: &str) -> Option<&GoapPlannerDef> {
        self.planners.get(&name.to_ascii_lowercase())
    }

    /// World property by `<domain>.<name>` (ASCII case-insensitive).
    pub fn property(&self, domain: &str, name: &str) -> Option<&WorldPropertyDef> {
        self.properties
            .get(&property_key(&domain.to_ascii_lowercase(), &name.to_ascii_lowercase()))
    }

    /// Domain registry.
    pub fn domains(&self) -> &Registry<String, GoapDomainDef> {
        &self.domains
    }

    /// Mutable access to the domain registry.
    pub fn domains_mut(&mut self) -> &mut Registry<String, GoapDomainDef> {
        &mut self.domains
    }

    /// Action registry.
    pub fn actions(&self) -> &Registry<String, GoapActionDef> {
        &self.actions
    }

    /// Mutable access to the action registry.
    pub fn actions_mut(&mut self) -> &mut Registry<String, GoapActionDef> {
        &mut self.actions
    }

    /// Goal registry.
    pub fn goals(&self) -> &Registry<String, GoapGoalDef> {
        &self.goals
    }

    /// Mutable access to the goal registry.
    pub fn goals_mut(&mut self) -> &mut Registry<String, GoapGoalDef> {
        &mut self.goals
    }

    /// Evaluator registry.
    pub fn evaluators(&self) -> &Registry<String, GoapEvaluatorDef> {
        &self.evaluators
    }

    /// Mutable access to the evaluator registry.
    pub fn evaluators_mut(&mut self) -> &mut Registry<String, GoapEvaluatorDef> {
        &mut self.evaluators
    }

    /// Planner registry.
    pub fn planners(&self) -> &Registry<String, GoapPlannerDef> {
        &self.planners
    }

    /// Mutable access to the planner registry.
    pub fn planners_mut(&mut self) -> &mut Registry<String, GoapPlannerDef> {
        &mut self.planners
    }

    /// World property registry.
    pub fn properties(&self) -> &Registry<String, WorldPropertyDef> {
        &self.properties
    }

    /// Mutable access to the world property registry.
    pub fn properties_mut(&mut self) -> &mut Registry<String, WorldPropertyDef> {
        &mut self.properties
    }

    /// Entry counts per registry.
    pub fn counts(&self) -> GoapRegistryCounts {
        GoapRegistryCounts {
            domains: self.domains.len(),
            actions: self.actions.len(),
            goals: self.goals.len(),
            evaluators: self.evaluators.len(),
            planners: self.planners.len(),
            properties: self.properties.len(),
        }
    }

    /// Remove every record owned by `owner` (addon scope cleanup). Returns the
    /// number of removed records per registry.
    pub fn remove_owner(&mut self, owner: &Owner) -> GoapRegistryCounts {
        GoapRegistryCounts {
            domains: self.domains.remove_owner(owner),
            actions: self.actions.remove_owner(owner),
            goals: self.goals.remove_owner(owner),
            evaluators: self.evaluators.remove_owner(owner),
            planners: self.planners.remove_owner(owner),
            properties: self.properties.remove_owner(owner),
        }
    }

    /// Check the cross-registry references: every action, goal, evaluator and
    /// property must belong to a registered domain and every property
    /// referenced by an action or a goal must be registered.
    pub fn validate(&self) -> Result<(), Vec<GoapRegistryIssue>> {
        let mut issues = Vec::new();
        for (key, entry) in self.actions.iter() {
            if !self.domains.contains(&entry.value.domain) {
                issues.push(GoapRegistryIssue::UnknownDomain {
                    registry: REGISTRY_ACTIONS.to_string(),
                    key: key.clone(),
                    domain: entry.value.domain.clone(),
                });
            }
            for property in entry
                .value
                .preconditions
                .iter()
                .chain(entry.value.effects.iter())
            {
                if !self.properties.contains(property) {
                    issues.push(GoapRegistryIssue::UnknownProperty {
                        registry: REGISTRY_ACTIONS.to_string(),
                        key: key.clone(),
                        property: property.clone(),
                    });
                }
            }
        }
        for (key, entry) in self.goals.iter() {
            if !self.domains.contains(&entry.value.domain) {
                issues.push(GoapRegistryIssue::UnknownDomain {
                    registry: REGISTRY_GOALS.to_string(),
                    key: key.clone(),
                    domain: entry.value.domain.clone(),
                });
            }
            for property in &entry.value.properties {
                if !self.properties.contains(property) {
                    issues.push(GoapRegistryIssue::UnknownProperty {
                        registry: REGISTRY_GOALS.to_string(),
                        key: key.clone(),
                        property: property.clone(),
                    });
                }
            }
        }
        for (key, entry) in self.evaluators.iter() {
            if !self.domains.contains(&entry.value.domain) {
                issues.push(GoapRegistryIssue::UnknownDomain {
                    registry: REGISTRY_EVALUATORS.to_string(),
                    key: key.clone(),
                    domain: entry.value.domain.clone(),
                });
            }
        }
        for (key, entry) in self.properties.iter() {
            if !self.domains.contains(&entry.value.domain) {
                issues.push(GoapRegistryIssue::UnknownDomain {
                    registry: REGISTRY_PROPERTIES.to_string(),
                    key: key.clone(),
                    domain: entry.value.domain.clone(),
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
    /// `gwe-goap.registries`.
    pub fn into_hub(self, hub: &RegistryHub) -> Result<RegistryRef<Self>, HubError> {
        hub.insert("gwe-goap.registries", self)
    }
}
