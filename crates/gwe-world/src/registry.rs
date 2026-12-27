//! World simulation registries (plan 45 §4.7, API-2b).
//!
//! [`GameWorld`](crate::GameWorld) keeps owning the ECS world and the schedule;
//! this module describes the simulation phases, data types and systems as
//! owner-tagged [`gwe_registry::Registry`] records so addons can extend them
//! with explicit owners, order and conflict policy:
//!
//! | registry | record | built-in entries (source) |
//! |---|---|---|
//! | `world.sim_phases` | [`SimPhaseDef`] | 3 phases of [`SimSet`]: `movement` → `ai` → `regen` (the `GameWorld::with_clock` chain), budget `0` (unbounded) |
//! | `world.components` | [`ComponentDef`] | 5 components ([`crate::components`]) + 3 resources (`fixed_delta`, `ai_config`, `health_regen`) |
//! | `world.systems` | [`SystemDef`] | 3 demo systems ([`crate::systems`]) with the components they read/write |
//!
//! * Built-ins go through `register_ordered` with `Ctx::builtin("gwe-world")`
//!   (dogfooding §7.5).
//! * `*_value` projections turn records into patchable
//!   [`gwe_registry::Value`] maps.
//! * [`WorldRegistries::validate`] checks the cross-registry references
//!   (system → phase, system → component, phase → dependency) and rejects
//!   phase dependency cycles (self-references included, plan 79/I4).
//! * [`WorldRegistries::register_phase`] validates the phase graph before
//!   publishing a new phase or override: a schedule that would contain a cycle
//!   is not registered at all and the previous schedule stays active.
//!
//! Notes on the record fields that have no source data yet: `gwe-world` has no
//! per-component snapshot flags or replication masks (`GWESNAP` sections and
//! `ReplicationRegistry` entries are per object, not per component), so the
//! built-in records carry `snapshot = false` and `net_mask = 0`; addons can
//! set them. Wiring `gwe.world.register_phase/system` (Lua) onto these
//! registries is API-2b (application integration).

use std::collections::BTreeMap;
use std::fmt;

use gwe_registry::{
    Ctx, HubError, Owner, Registry, RegistryError, RegistryHub, RegistryRef, RegisterOutcome,
    Value,
};

use crate::components::{AiConfig, HealthRegen};

/// Builtin provider id of the world simulation layer.
pub const BUILTIN_PROVIDER: &str = "gwe-world";

/// Registry name of the simulation phases.
pub const REGISTRY_PHASES: &str = "world.sim_phases";
/// Registry name of the component and resource types.
pub const REGISTRY_COMPONENTS: &str = "world.components";
/// Registry name of the simulation systems.
pub const REGISTRY_SYSTEMS: &str = "world.systems";

/// Simulation phase descriptor (plan 45 §4.7 `SimPhaseRegistry`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SimPhaseDef {
    /// Phase name (lower-case, e.g. `movement`).
    pub name: String,
    /// Execution order; ascending, higher runs later.
    pub order: i32,
    /// Phases that must run before this one.
    pub after: Vec<String>,
    /// Time budget of the phase in microseconds (`0` = unbounded; no phase
    /// budgets exist in `gwe-world` yet).
    pub budget_us: u64,
}

/// Kind of a world data type.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ComponentKind {
    /// An ECS component (`#[derive(Component)]`).
    Component,
    /// A world resource (`#[derive(Resource)]`).
    Resource,
}

impl ComponentKind {
    /// Stable lower-case name (`component`, `resource`).
    pub fn name(self) -> &'static str {
        match self {
            ComponentKind::Component => "component",
            ComponentKind::Resource => "resource",
        }
    }
}

/// Component / resource descriptor (plan 45 §4.7 `ComponentRegistry`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ComponentDef {
    /// Type name (lower-case, e.g. `position`).
    pub name: String,
    /// Component or resource.
    pub kind: ComponentKind,
    /// True when the type is serialised by the world snapshot (no
    /// component-level snapshot flags exist in `gwe-world` yet).
    pub snapshot: bool,
    /// Network replication mask (`0` = not replicated).
    pub net_mask: u32,
    /// Human-readable default value; `None` when the type has no default
    /// constructor.
    pub default: Option<String>,
}

/// Simulation system descriptor (plan 45 §4.7 `SystemRegistry`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SystemDef {
    /// System name (lower-case, e.g. `integrate_movement`).
    pub name: String,
    /// Phase the system runs in ([`SimPhaseDef::name`]).
    pub phase: String,
    /// Order inside the phase.
    pub order: i32,
    /// Component / resource names the system reads.
    pub reads: Vec<String>,
    /// Component / resource names the system writes.
    pub writes: Vec<String>,
}

/// Entry counts (and removed-entry counts) per world registry.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct WorldRegistryCounts {
    /// Simulation phases.
    pub phases: usize,
    /// Components and resources.
    pub components: usize,
    /// Systems.
    pub systems: usize,
}

impl WorldRegistryCounts {
    /// Total number of records across every registry.
    pub fn total(&self) -> usize {
        self.phases + self.components + self.systems
    }
}

/// Inconsistency found by [`WorldRegistries::validate`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum WorldRegistryIssue {
    /// A system references a phase that is not registered.
    UnknownPhase {
        /// System name.
        system: String,
        /// Phase referenced by the system.
        phase: String,
    },
    /// A system references a component/resource that is not registered.
    UnknownComponent {
        /// System name.
        system: String,
        /// Component referenced by the system.
        component: String,
    },
    /// A phase depends on a phase that is not registered.
    UnknownDependency {
        /// Phase name.
        phase: String,
        /// Dependency referenced by the phase.
        after: String,
    },
    /// The phase dependencies form a cycle (plan 79/I4); `chain` lists the
    /// phase names along the cycle, with the repeated name at both ends
    /// (`["a", "b", "a"]`, or `["a", "a"]` for a self-reference).
    PhaseCycle {
        /// Phase names along the cycle, first name repeated at the end.
        chain: Vec<String>,
    },
}

/// Errors of [`WorldRegistries::register_phase`] (plan 79/I4).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum WorldRegistryError {
    /// The underlying registry rejected the record (duplicate, ownership).
    Registry(RegistryError),
    /// The new phase would create a dependency cycle; nothing was published.
    PhaseCycle {
        /// Phase names along the cycle, first name repeated at the end.
        chain: Vec<String>,
    },
}

impl fmt::Display for WorldRegistryError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            WorldRegistryError::Registry(error) => write!(f, "{error}"),
            WorldRegistryError::PhaseCycle { chain } => {
                write!(f, "phase dependency cycle: {}", chain.join(" -> "))
            }
        }
    }
}

impl std::error::Error for WorldRegistryError {}

impl From<RegistryError> for WorldRegistryError {
    fn from(error: RegistryError) -> Self {
        Self::Registry(error)
    }
}

/// First phase dependency cycle of `graph` (`phase -> phases it must run after`), in a
/// deterministic order over the lower-cased phase names (plan 79/I4). The chain starts and
/// ends with the same phase name; a self-reference yields `[name, name]`. Unknown dependency
/// names (phases not in the graph) are ignored here — [`WorldRegistries::validate`] reports
/// them separately.
fn find_phase_cycle(graph: &BTreeMap<String, Vec<String>>) -> Option<Vec<String>> {
    fn visit(
        node: &str,
        graph: &BTreeMap<String, Vec<String>>,
        state: &mut BTreeMap<String, u8>,
        stack: &mut Vec<String>,
    ) -> Option<Vec<String>> {
        match state.get(node).copied().unwrap_or(0) {
            2 => return None,
            1 => {
                let start = stack.iter().position(|entry| entry == node).unwrap_or(0);
                let mut chain = stack[start..].to_vec();
                chain.push(node.to_string());
                return Some(chain);
            }
            _ => {}
        }
        state.insert(node.to_string(), 1);
        stack.push(node.to_string());
        if let Some(deps) = graph.get(node) {
            for dep in deps {
                if !graph.contains_key(dep) {
                    continue;
                }
                if let Some(chain) = visit(dep, graph, state, stack) {
                    return Some(chain);
                }
            }
        }
        stack.pop();
        state.insert(node.to_string(), 2);
        None
    }
    let mut state: BTreeMap<String, u8> = BTreeMap::new();
    let mut stack: Vec<String> = Vec::new();
    for node in graph.keys() {
        if let Some(chain) = visit(node, graph, &mut state, &mut stack) {
            return Some(chain);
        }
    }
    None
}

/// Owner-tagged world simulation registries (plan 45 §4.7).
#[derive(Clone, Debug)]
pub struct WorldRegistries {
    phases: Registry<String, SimPhaseDef>,
    components: Registry<String, ComponentDef>,
    systems: Registry<String, SystemDef>,
}

impl Default for WorldRegistries {
    fn default() -> Self {
        Self::empty()
    }
}

impl WorldRegistries {
    /// Empty registries (no built-in records).
    pub fn empty() -> Self {
        Self {
            phases: Registry::new(REGISTRY_PHASES),
            components: Registry::new(REGISTRY_COMPONENTS),
            systems: Registry::new(REGISTRY_SYSTEMS),
        }
    }

    /// Empty registries pre-populated with the built-in world records
    /// ([`WorldRegistries::register_builtins`]).
    pub fn with_builtins() -> Self {
        let mut out = Self::empty();
        out.register_builtins();
        out
    }

    /// Register the built-in records: the `movement` → `ai` → `regen` phases,
    /// the 5 components + 3 resources of the demo slice and its 3 systems.
    /// Returns the number of registered records.
    pub fn register_builtins(&mut self) -> usize {
        let mut ctx = Ctx::builtin(BUILTIN_PROVIDER);
        let mut count = 0usize;

        let phases = [
            SimPhaseDef {
                name: "movement".to_string(),
                order: 0,
                after: Vec::new(),
                budget_us: 0,
            },
            SimPhaseDef {
                name: "ai".to_string(),
                order: 1,
                after: vec!["movement".to_string()],
                budget_us: 0,
            },
            SimPhaseDef {
                name: "regen".to_string(),
                order: 2,
                after: vec!["ai".to_string()],
                budget_us: 0,
            },
        ];
        for def in phases {
            if self
                .phases
                .register_ordered(def.name.clone(), def.clone(), def.order, &mut ctx)
                .is_ok()
            {
                count += 1;
            }
        }

        let ai_config = AiConfig::default();
        let health_regen = HealthRegen::default();
        let components = [
            ComponentDef {
                name: "position".to_string(),
                kind: ComponentKind::Component,
                snapshot: false,
                net_mask: 0,
                default: Some("Default (Vec3::ZERO)".to_string()),
            },
            ComponentDef {
                name: "velocity".to_string(),
                kind: ComponentKind::Component,
                snapshot: false,
                net_mask: 0,
                default: Some("Default (Vec3::ZERO)".to_string()),
            },
            ComponentDef {
                name: "goal".to_string(),
                kind: ComponentKind::Component,
                snapshot: false,
                net_mask: 0,
                default: Some("Default (Vec3::ZERO)".to_string()),
            },
            ComponentDef {
                name: "target".to_string(),
                kind: ComponentKind::Component,
                snapshot: false,
                net_mask: 0,
                default: Some("Default (Vec3::ZERO)".to_string()),
            },
            ComponentDef {
                name: "agent".to_string(),
                kind: ComponentKind::Component,
                snapshot: false,
                net_mask: 0,
                default: None,
            },
            ComponentDef {
                name: "fixed_delta".to_string(),
                kind: ComponentKind::Resource,
                snapshot: false,
                net_mask: 0,
                default: None,
            },
            ComponentDef {
                name: "ai_config".to_string(),
                kind: ComponentKind::Resource,
                snapshot: false,
                net_mask: 0,
                default: Some(format!(
                    "combat_range={}, flee_health_fraction={}",
                    ai_config.combat_range, ai_config.flee_health_fraction
                )),
            },
            ComponentDef {
                name: "health_regen".to_string(),
                kind: ComponentKind::Resource,
                snapshot: false,
                net_mask: 0,
                default: Some(format!("hp_per_second={}", health_regen.hp_per_second)),
            },
        ];
        for (index, def) in components.into_iter().enumerate() {
            if self
                .components
                .register_ordered(def.name.clone(), def, index as i32, &mut ctx)
                .is_ok()
            {
                count += 1;
            }
        }

        let systems = [
            SystemDef {
                name: "integrate_movement".to_string(),
                phase: "movement".to_string(),
                order: 0,
                reads: vec!["fixed_delta".to_string(), "velocity".to_string()],
                writes: vec!["position".to_string()],
            },
            SystemDef {
                name: "ai_step".to_string(),
                phase: "ai".to_string(),
                order: 0,
                reads: vec![
                    "ai_config".to_string(),
                    "position".to_string(),
                    "goal".to_string(),
                    "agent".to_string(),
                ],
                writes: vec!["agent".to_string()],
            },
            SystemDef {
                name: "regenerate_health".to_string(),
                phase: "regen".to_string(),
                order: 0,
                reads: vec![
                    "fixed_delta".to_string(),
                    "health_regen".to_string(),
                    "agent".to_string(),
                ],
                writes: vec!["agent".to_string()],
            },
        ];
        for (index, def) in systems.into_iter().enumerate() {
            if self
                .systems
                .register_ordered(def.name.clone(), def, index as i32, &mut ctx)
                .is_ok()
            {
                count += 1;
            }
        }
        count
    }

    /// Register (or override) one simulation phase; the key is the lower-cased
    /// phase name; the registry order is [`SimPhaseDef::order`].
    ///
    /// The phase dependency graph is validated before anything is published
    /// (plan 79/I4): a self-reference or a cycle is rejected with
    /// [`WorldRegistryError::PhaseCycle`] and the previous schedule stays in
    /// place unchanged.
    pub fn register_phase(
        &mut self,
        def: SimPhaseDef,
        ctx: &mut Ctx,
    ) -> Result<RegisterOutcome, WorldRegistryError> {
        let key = def.name.to_ascii_lowercase();
        let order = def.order;
        let mut graph = self.phase_graph();
        graph.insert(
            key.clone(),
            def.after
                .iter()
                .map(|after| after.to_ascii_lowercase())
                .collect(),
        );
        if let Some(chain) = find_phase_cycle(&graph) {
            return Err(WorldRegistryError::PhaseCycle { chain });
        }
        self.phases
            .register_ordered(key, def, order, ctx)
            .map_err(WorldRegistryError::Registry)
    }

    /// Lower-cased phase dependency graph of the current schedule.
    fn phase_graph(&self) -> BTreeMap<String, Vec<String>> {
        let mut graph = BTreeMap::new();
        for (key, entry) in self.phases.iter() {
            graph.insert(
                key.to_ascii_lowercase(),
                entry
                    .value
                    .after
                    .iter()
                    .map(|after| after.to_ascii_lowercase())
                    .collect(),
            );
        }
        graph
    }

    /// Register (or override) one component/resource; the key is the
    /// lower-cased type name.
    pub fn register_component(
        &mut self,
        def: ComponentDef,
        ctx: &mut Ctx,
    ) -> Result<RegisterOutcome, RegistryError> {
        let key = def.name.to_ascii_lowercase();
        self.components.register(key, def, ctx)
    }

    /// Register (or override) one system; the key is the lower-cased system
    /// name.
    pub fn register_system(
        &mut self,
        def: SystemDef,
        ctx: &mut Ctx,
    ) -> Result<RegisterOutcome, RegistryError> {
        let key = def.name.to_ascii_lowercase();
        self.systems.register(key, def, ctx)
    }

    /// Phase by name (ASCII case-insensitive).
    pub fn phase(&self, name: &str) -> Option<&SimPhaseDef> {
        self.phases.get(&name.to_ascii_lowercase())
    }

    /// Component / resource by name (ASCII case-insensitive).
    pub fn component(&self, name: &str) -> Option<&ComponentDef> {
        self.components.get(&name.to_ascii_lowercase())
    }

    /// System by name (ASCII case-insensitive).
    pub fn system(&self, name: &str) -> Option<&SystemDef> {
        self.systems.get(&name.to_ascii_lowercase())
    }

    /// Phase registry.
    pub fn phases(&self) -> &Registry<String, SimPhaseDef> {
        &self.phases
    }

    /// Mutable access to the phase registry.
    pub fn phases_mut(&mut self) -> &mut Registry<String, SimPhaseDef> {
        &mut self.phases
    }

    /// Component registry.
    pub fn components(&self) -> &Registry<String, ComponentDef> {
        &self.components
    }

    /// Mutable access to the component registry.
    pub fn components_mut(&mut self) -> &mut Registry<String, ComponentDef> {
        &mut self.components
    }

    /// System registry.
    pub fn systems(&self) -> &Registry<String, SystemDef> {
        &self.systems
    }

    /// Mutable access to the system registry.
    pub fn systems_mut(&mut self) -> &mut Registry<String, SystemDef> {
        &mut self.systems
    }

    /// Entry counts per registry.
    pub fn counts(&self) -> WorldRegistryCounts {
        WorldRegistryCounts {
            phases: self.phases.len(),
            components: self.components.len(),
            systems: self.systems.len(),
        }
    }

    /// Remove every record owned by `owner` (addon scope cleanup). Returns the
    /// number of removed records per registry.
    pub fn remove_owner(&mut self, owner: &Owner) -> WorldRegistryCounts {
        WorldRegistryCounts {
            phases: self.phases.remove_owner(owner),
            components: self.components.remove_owner(owner),
            systems: self.systems.remove_owner(owner),
        }
    }

    /// Check the cross-registry references: every system phase must be
    /// registered, every component a system reads/writes must exist and every
    /// phase dependency must be a registered phase.
    pub fn validate(&self) -> Result<(), Vec<WorldRegistryIssue>> {
        let mut issues = Vec::new();
        for (_, entry) in self.systems.iter() {
            let system = &entry.value;
            if !self.phases.contains(&system.phase) {
                issues.push(WorldRegistryIssue::UnknownPhase {
                    system: system.name.clone(),
                    phase: system.phase.clone(),
                });
            }
            for component in system.reads.iter().chain(system.writes.iter()) {
                if !self.components.contains(component) {
                    issues.push(WorldRegistryIssue::UnknownComponent {
                        system: system.name.clone(),
                        component: component.clone(),
                    });
                }
            }
        }
        for (_, entry) in self.phases.iter() {
            for after in &entry.value.after {
                if !self.phases.contains(after) {
                    issues.push(WorldRegistryIssue::UnknownDependency {
                        phase: entry.value.name.clone(),
                        after: after.clone(),
                    });
                }
            }
        }
        if let Some(chain) = find_phase_cycle(&self.phase_graph()) {
            issues.push(WorldRegistryIssue::PhaseCycle { chain });
        }
        if issues.is_empty() {
            Ok(())
        } else {
            Err(issues)
        }
    }

    /// Move the registries into a shared [`RegistryHub`] under
    /// `gwe-world.registries`.
    pub fn into_hub(self, hub: &RegistryHub) -> Result<RegistryRef<Self>, HubError> {
        hub.insert("gwe-world.registries", self)
    }
}

/// Project a simulation phase to a patchable [`Value`] map (`name`, `order`,
/// `after`, `budget_us`).
pub fn phase_value(def: &SimPhaseDef) -> Value {
    Value::map([
        ("name", Value::Str(def.name.clone())),
        ("order", Value::Int(i64::from(def.order))),
        (
            "after",
            Value::List(def.after.iter().cloned().map(Value::Str).collect()),
        ),
        ("budget_us", Value::Int(def.budget_us as i64)),
    ])
}

/// Project a component / resource to a patchable [`Value`] map (`name`,
/// `kind`, `snapshot`, `net_mask`, `default`).
pub fn component_value(def: &ComponentDef) -> Value {
    Value::map([
        ("name", Value::Str(def.name.clone())),
        ("kind", Value::Str(def.kind.name().to_string())),
        ("snapshot", Value::Bool(def.snapshot)),
        ("net_mask", Value::Int(i64::from(def.net_mask))),
        (
            "default",
            def.default.clone().map(Value::Str).unwrap_or(Value::Null),
        ),
    ])
}

/// Project a system to a patchable [`Value`] map (`name`, `phase`, `order`,
/// `reads`, `writes`).
pub fn system_value(def: &SystemDef) -> Value {
    Value::map([
        ("name", Value::Str(def.name.clone())),
        ("phase", Value::Str(def.phase.clone())),
        ("order", Value::Int(i64::from(def.order))),
        (
            "reads",
            Value::List(def.reads.iter().cloned().map(Value::Str).collect()),
        ),
        (
            "writes",
            Value::List(def.writes.iter().cloned().map(Value::Str).collect()),
        ),
    ])
}
