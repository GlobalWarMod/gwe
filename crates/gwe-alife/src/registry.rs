//! ALife registries (plan 45 §4.5–4.6, API-2b).
//!
//! The existing ALife API ([`crate::smart`], [`crate::squad`],
//! [`crate::board`], [`crate::game_graph`], [`crate::sim`]) stays untouched;
//! this module mirrors its data into owner-tagged
//! [`gwe_registry::Registry`] tables so addons can register, override and
//! patch ALife content with explicit owners, order and conflict policy:
//!
//! | registry | record | source of the built-in entries |
//! |---|---|---|
//! | `alife.smart_terrains` | [`SmartTerrainDef`] | level data ([`crate::smart`]) |
//! | `alife.squad_templates` | [`SquadDef`] | `configs/misc/squad_descr.ltx` ([`crate::squad`]) |
//! | `alife.job_types` | [`JobTypeDef`] | [`SquadJob::ALL`] (`idle`, `guard`, `patrol`, `sleep`, `trade`) |
//! | `alife.job_providers` | [`JobProviderDef`] | [`crate::board::job_for_terrain`] (`sim_board`) |
//! | `alife.story_objects` | [`StoryObjectDef`] | `story_id` of the squad templates |
//! | `alife.spawn_sections` | [`SpawnSectionDef`] | [`SMART_TERRAIN_SECTION`], [`GRAPH_POINT_SECTION`] |
//! | `alife.levels` | [`GameLevel`] | game graph header (`all.spawn` chunk 4) |
//! | `alife.terrain_purposes` | [`TerrainPurposeDef`] | [`TerrainPurpose`] variants |
//!
//! * Built-in records are registered through the same `register_ordered` path
//!   addons use (`Ctx::builtin("gwe-alife")`, dogfooding §7.5).
//! * [`AlifeRegistries::from_dataset`] fills the data-driven registries from a
//!   loaded [`LevelDataset`].
//! * `*_value` projections turn records into patchable
//!   [`gwe_registry::Value`] maps for `PatchLayer` data patches.
//! * [`AlifeRegistries::validate`] checks the cross-registry references
//!   (story object → squad section, job provider → terrain purpose).
//!
//! Wiring `gwe.alife.*` (Lua) and `patches/*.patch.toml` onto these
//! registries is API-2b (application integration).

mod values;

pub use values::{
    job_provider_value, job_value, level_value, purpose_value, squad_value, spawn_section_value,
    story_object_value, terrain_value,
};

use gwe_registry::{
    Ctx, HubError, Owner, Registry, RegistryError, RegistryHub, RegistryRef, RegisterOutcome,
};

use crate::board::{SquadJob, TerrainPurpose};
use crate::game_graph::{GameGraph, GameLevel};
use crate::loader::LevelDataset;
use crate::smart::SmartTerrainDef;
use crate::spawn::{SpawnFile, GRAPH_POINT_SECTION, SMART_TERRAIN_SECTION};
use crate::squad::{SquadDef, SquadDefs};

/// Builtin provider id of the ALife data layer.
pub const BUILTIN_PROVIDER: &str = "gwe-alife";

/// Registry name of the smart terrain definitions.
pub const REGISTRY_TERRAINS: &str = "alife.smart_terrains";
/// Registry name of the squad templates.
pub const REGISTRY_SQUADS: &str = "alife.squad_templates";
/// Registry name of the squad job types.
pub const REGISTRY_JOBS: &str = "alife.job_types";
/// Registry name of the job providers.
pub const REGISTRY_JOB_PROVIDERS: &str = "alife.job_providers";
/// Registry name of the story objects.
pub const REGISTRY_STORY_OBJECTS: &str = "alife.story_objects";
/// Registry name of the spawn sections.
pub const REGISTRY_SPAWN_SECTIONS: &str = "alife.spawn_sections";
/// Registry name of the game graph levels.
pub const REGISTRY_LEVELS: &str = "alife.levels";
/// Registry name of the smart terrain purposes.
pub const REGISTRY_PURPOSES: &str = "alife.terrain_purposes";

/// Name of the built-in deterministic job provider ([`crate::board::job_for_terrain`]).
pub const JOB_PROVIDER_SIM_BOARD: &str = "sim_board";

/// Terrain purposes in dense index order ([`TerrainPurpose::index`]).
const PURPOSES: [TerrainPurpose; TerrainPurpose::COUNT] = [
    TerrainPurpose::Generic,
    TerrainPurpose::Trade,
    TerrainPurpose::Rest,
    TerrainPurpose::Outpost,
];

/// One smart terrain purpose on the simulation board.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TerrainPurposeDef {
    /// Purpose name (`generic`, `trade`, `rest`, `outpost`).
    pub name: String,
    /// Dense index of the purpose ([`TerrainPurpose::index`]).
    pub index: usize,
}

/// One squad job type ([`SquadJob`]).
#[derive(Clone, Debug, PartialEq)]
pub struct JobTypeDef {
    /// Job name (`idle`, `guard`, `patrol`, `sleep`, `trade`).
    pub name: String,
    /// Dense index of the job ([`SquadJob::index`]).
    pub index: usize,
    /// Dwell time multiplier relative to `AlifeConfig::dwell_time`
    /// ([`SquadJob::dwell_factor`]).
    pub dwell_factor: f32,
}

/// Provider that assigns a job to a squad at a smart terrain.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct JobProviderDef {
    /// Provider name (lower-case id).
    pub name: String,
    /// Terrain purposes the provider answers for (empty = every purpose).
    pub purposes: Vec<String>,
    /// True when the provider is a pure function of its inputs (no RNG, no
    /// clock), which the offline ALife simulation requires.
    pub deterministic: bool,
    /// Source of the provider (`gwe-alife::board::job_for_terrain` for the
    /// built-in one).
    pub source: String,
}

/// Kind of a story object.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum StoryObjectKind {
    /// A squad template (`[section]:online_offline_group` with `story_id`).
    Squad,
    /// A smart terrain zone.
    SmartTerrain,
    /// Any other object carrying a story id.
    Other,
}

impl StoryObjectKind {
    /// Stable lower-case name (`squad`, `smart_terrain`, `other`).
    pub fn name(self) -> &'static str {
        match self {
            StoryObjectKind::Squad => "squad",
            StoryObjectKind::SmartTerrain => "smart_terrain",
            StoryObjectKind::Other => "other",
        }
    }
}

/// Story id ↔ object descriptor (`story_id = ...` of the ALife content).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StoryObjectDef {
    /// Story id (lower-case).
    pub story_id: String,
    /// Configuration section of the object (lower-case).
    pub section: String,
    /// Kind of the object the story id points at.
    pub kind: StoryObjectKind,
}

/// ALife role of a spawn section.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum SpawnSectionKind {
    /// Smart terrain zone ([`SMART_TERRAIN_SECTION`]).
    SmartTerrain,
    /// Game graph anchor ([`GRAPH_POINT_SECTION`]).
    GraphPoint,
    /// Any other entity section (resolved through the class/config registries).
    Entity,
}

impl SpawnSectionKind {
    /// Stable lower-case name (`smart_terrain`, `graph_point`, `entity`).
    pub fn name(self) -> &'static str {
        match self {
            SpawnSectionKind::SmartTerrain => "smart_terrain",
            SpawnSectionKind::GraphPoint => "graph_point",
            SpawnSectionKind::Entity => "entity",
        }
    }
}

/// Spawn section → ALife role descriptor (plan 45 §4.5 `SpawnRegistry`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SpawnSectionDef {
    /// Spawn section name (lower-case).
    pub section: String,
    /// ALife role of objects with this section.
    pub kind: SpawnSectionKind,
}

/// Entry counts (and removed-entry counts) per ALife registry.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct AlifeRegistryCounts {
    /// Smart terrain definitions.
    pub terrains: usize,
    /// Squad templates.
    pub squads: usize,
    /// Job types.
    pub jobs: usize,
    /// Job providers.
    pub job_providers: usize,
    /// Story objects.
    pub story_objects: usize,
    /// Spawn sections.
    pub spawn_sections: usize,
    /// Game graph levels.
    pub levels: usize,
    /// Smart terrain purposes.
    pub purposes: usize,
}

impl AlifeRegistryCounts {
    /// Total number of records across every registry.
    pub fn total(&self) -> usize {
        self.terrains
            + self.squads
            + self.jobs
            + self.job_providers
            + self.story_objects
            + self.spawn_sections
            + self.levels
            + self.purposes
    }
}

/// Cross-registry inconsistency found by [`AlifeRegistries::validate`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AlifeRegistryIssue {
    /// A story object points at a section that is not registered.
    UnknownSection {
        /// Story id of the record.
        story_id: String,
        /// Section referenced by the record.
        section: String,
    },
    /// A job provider answers for a purpose that is not registered.
    UnknownPurpose {
        /// Provider name.
        provider: String,
        /// Purpose referenced by the provider.
        purpose: String,
    },
}

/// Owner-tagged ALife registries (plan 45 §4.5–4.6).
#[derive(Clone, Debug)]
pub struct AlifeRegistries {
    terrains: Registry<String, SmartTerrainDef>,
    squads: Registry<String, SquadDef>,
    jobs: Registry<String, JobTypeDef>,
    job_providers: Registry<String, JobProviderDef>,
    story_objects: Registry<String, StoryObjectDef>,
    spawn_sections: Registry<String, SpawnSectionDef>,
    levels: Registry<String, GameLevel>,
    purposes: Registry<String, TerrainPurposeDef>,
}

impl Default for AlifeRegistries {
    fn default() -> Self {
        Self::empty()
    }
}

impl AlifeRegistries {
    /// Empty registries (no built-in and no data-driven records).
    pub fn empty() -> Self {
        Self {
            terrains: Registry::new(REGISTRY_TERRAINS),
            squads: Registry::new(REGISTRY_SQUADS),
            jobs: Registry::new(REGISTRY_JOBS),
            job_providers: Registry::new(REGISTRY_JOB_PROVIDERS),
            story_objects: Registry::new(REGISTRY_STORY_OBJECTS),
            spawn_sections: Registry::new(REGISTRY_SPAWN_SECTIONS),
            levels: Registry::new(REGISTRY_LEVELS),
            purposes: Registry::new(REGISTRY_PURPOSES),
        }
    }

    /// Empty registries pre-populated with the built-in ALife records
    /// ([`AlifeRegistries::register_builtins`]).
    pub fn with_builtins() -> Self {
        let mut out = Self::empty();
        out.register_builtins();
        out
    }

    /// Registries of a loaded level dataset: built-ins plus the smart
    /// terrains, squad templates (with their story objects) and game graph
    /// levels of `dataset`.
    pub fn from_dataset(dataset: &LevelDataset) -> Self {
        let mut out = Self::with_builtins();
        out.register_terrains(&dataset.smart_terrains);
        out.register_squads(&dataset.squad_defs);
        out.register_levels(&dataset.global_game_graph);
        out
    }

    /// Register the built-in ALife records: the [`SquadJob`] types, the
    /// [`TerrainPurpose`] kinds, the deterministic `sim_board` job provider
    /// and the `smart_terrain`/`graph_point` spawn sections. Returns the
    /// number of registered records.
    pub fn register_builtins(&mut self) -> usize {
        let mut ctx = Ctx::builtin(BUILTIN_PROVIDER);
        let mut count = 0usize;
        for (index, job) in SquadJob::ALL.iter().enumerate() {
            let def = JobTypeDef {
                name: job.name().to_string(),
                index: job.index(),
                dwell_factor: job.dwell_factor(),
            };
            if self
                .jobs
                .register_ordered(def.name.clone(), def, index as i32, &mut ctx)
                .is_ok()
            {
                count += 1;
            }
        }
        for (index, purpose) in PURPOSES.iter().enumerate() {
            let def = TerrainPurposeDef {
                name: purpose.name().to_string(),
                index: purpose.index(),
            };
            if self
                .purposes
                .register_ordered(def.name.clone(), def, index as i32, &mut ctx)
                .is_ok()
            {
                count += 1;
            }
        }
        let provider = JobProviderDef {
            name: JOB_PROVIDER_SIM_BOARD.to_string(),
            purposes: PURPOSES
                .iter()
                .map(|purpose| purpose.name().to_string())
                .collect(),
            deterministic: true,
            source: "gwe-alife::board::job_for_terrain".to_string(),
        };
        if self
            .job_providers
            .register_ordered(provider.name.clone(), provider, 0, &mut ctx)
            .is_ok()
        {
            count += 1;
        }
        for (index, (section, kind)) in [
            (SMART_TERRAIN_SECTION, SpawnSectionKind::SmartTerrain),
            (GRAPH_POINT_SECTION, SpawnSectionKind::GraphPoint),
        ]
        .into_iter()
        .enumerate()
        {
            let def = SpawnSectionDef {
                section: section.to_string(),
                kind,
            };
            if self
                .spawn_sections
                .register_ordered(def.section.clone(), def, index as i32, &mut ctx)
                .is_ok()
            {
                count += 1;
            }
        }
        count
    }

    /// Register smart terrain definitions as builtin records (order = slice
    /// order). Returns the number of registered definitions.
    pub fn register_terrains(&mut self, defs: &[SmartTerrainDef]) -> usize {
        let mut ctx = Ctx::builtin(BUILTIN_PROVIDER);
        let mut count = 0usize;
        for (index, def) in defs.iter().enumerate() {
            let key = def.name.to_ascii_lowercase();
            if self
                .terrains
                .register_ordered(key, def.clone(), index as i32, &mut ctx)
                .is_ok()
            {
                count += 1;
            }
        }
        count
    }

    /// Register squad templates as builtin records (order = document order).
    /// Templates carrying a `story_id` also register a [`StoryObjectDef`].
    /// Returns the number of registered templates.
    pub fn register_squads(&mut self, defs: &SquadDefs) -> usize {
        let mut ctx = Ctx::builtin(BUILTIN_PROVIDER);
        let mut count = 0usize;
        for (index, def) in defs.defs.iter().enumerate() {
            let key = def.section.to_ascii_lowercase();
            if self
                .squads
                .register_ordered(key.clone(), def.clone(), index as i32, &mut ctx)
                .is_ok()
            {
                count += 1;
            }
            if let Some(story_id) = &def.story_id {
                let story = StoryObjectDef {
                    story_id: story_id.to_ascii_lowercase(),
                    section: key,
                    kind: StoryObjectKind::Squad,
                };
                let _ = self.story_objects.register_ordered(
                    story.story_id.clone(),
                    story,
                    index as i32,
                    &mut ctx,
                );
            }
        }
        count
    }

    /// Register the named story objects of a spawn file — the `[story_object]`
    /// string story ids of the object spawn ini (`scripts/story_objects.script`,
    /// GlobalWar style) — as builtin records; the key is the lower-cased story
    /// id, order = file order. Numeric state story ids (`m_story_id`) are not
    /// string story ids and stay in [`SpawnObject::story_id`] /
    /// [`crate::story::StoryIndex`]. Returns the number of registered records.
    pub fn register_spawn_story_objects(&mut self, file: &SpawnFile) -> usize {
        let mut ctx = Ctx::builtin(BUILTIN_PROVIDER);
        let mut count = 0usize;
        for (index, obj) in file.objects.iter().enumerate() {
            let Some(name) = obj.story_name.as_deref() else {
                continue;
            };
            let story_id = name.to_ascii_lowercase();
            if story_id.is_empty() {
                continue;
            }
            let kind = if obj.is_smart_terrain() {
                StoryObjectKind::SmartTerrain
            } else {
                StoryObjectKind::Other
            };
            let def = StoryObjectDef {
                story_id: story_id.clone(),
                section: obj.section.to_ascii_lowercase(),
                kind,
            };
            if self
                .story_objects
                .register_ordered(story_id, def, index as i32, &mut ctx)
                .is_ok()
            {
                count += 1;
            }
        }
        count
    }

    /// Register the levels of a game graph header as builtin records (order =
    /// header order). Returns the number of registered levels.
    pub fn register_levels(&mut self, graph: &GameGraph) -> usize {
        let mut ctx = Ctx::builtin(BUILTIN_PROVIDER);
        let mut count = 0usize;
        for (index, level) in graph.levels().iter().enumerate() {
            let key = level.name.to_ascii_lowercase();
            if self
                .levels
                .register_ordered(key, level.clone(), index as i32, &mut ctx)
                .is_ok()
            {
                count += 1;
            }
        }
        count
    }

    /// Register (or override) one smart terrain definition; the key is the
    /// lower-cased terrain name.
    pub fn register_terrain(
        &mut self,
        def: SmartTerrainDef,
        ctx: &mut Ctx,
    ) -> Result<RegisterOutcome, RegistryError> {
        let key = def.name.to_ascii_lowercase();
        self.terrains.register(key, def, ctx)
    }

    /// Register (or override) one squad template; the key is the lower-cased
    /// section name.
    pub fn register_squad(
        &mut self,
        def: SquadDef,
        ctx: &mut Ctx,
    ) -> Result<RegisterOutcome, RegistryError> {
        let key = def.section.to_ascii_lowercase();
        self.squads.register(key, def, ctx)
    }

    /// Register (or override) one job type; the key is the lower-cased job
    /// name.
    pub fn register_job(
        &mut self,
        def: JobTypeDef,
        ctx: &mut Ctx,
    ) -> Result<RegisterOutcome, RegistryError> {
        let key = def.name.to_ascii_lowercase();
        self.jobs.register(key, def, ctx)
    }

    /// Register (or override) one job provider; the key is the lower-cased
    /// provider name.
    pub fn register_job_provider(
        &mut self,
        def: JobProviderDef,
        ctx: &mut Ctx,
    ) -> Result<RegisterOutcome, RegistryError> {
        let key = def.name.to_ascii_lowercase();
        self.job_providers.register(key, def, ctx)
    }

    /// Register (or override) one story object; the key is the lower-cased
    /// story id.
    pub fn register_story_object(
        &mut self,
        def: StoryObjectDef,
        ctx: &mut Ctx,
    ) -> Result<RegisterOutcome, RegistryError> {
        let key = def.story_id.to_ascii_lowercase();
        self.story_objects.register(key, def, ctx)
    }

    /// Register (or override) one spawn section; the key is the lower-cased
    /// section name.
    pub fn register_spawn_section(
        &mut self,
        def: SpawnSectionDef,
        ctx: &mut Ctx,
    ) -> Result<RegisterOutcome, RegistryError> {
        let key = def.section.to_ascii_lowercase();
        self.spawn_sections.register(key, def, ctx)
    }

    /// Register (or override) one level; the key is the lower-cased level
    /// name.
    pub fn register_level(
        &mut self,
        def: GameLevel,
        ctx: &mut Ctx,
    ) -> Result<RegisterOutcome, RegistryError> {
        let key = def.name.to_ascii_lowercase();
        self.levels.register(key, def, ctx)
    }

    /// Register (or override) one terrain purpose; the key is the lower-cased
    /// purpose name.
    pub fn register_purpose(
        &mut self,
        def: TerrainPurposeDef,
        ctx: &mut Ctx,
    ) -> Result<RegisterOutcome, RegistryError> {
        let key = def.name.to_ascii_lowercase();
        self.purposes.register(key, def, ctx)
    }

    /// Smart terrain by name (ASCII case-insensitive).
    pub fn terrain(&self, name: &str) -> Option<&SmartTerrainDef> {
        self.terrains.get(&name.to_ascii_lowercase())
    }

    /// Squad template by section (ASCII case-insensitive).
    pub fn squad(&self, section: &str) -> Option<&SquadDef> {
        self.squads.get(&section.to_ascii_lowercase())
    }

    /// Job type by name (ASCII case-insensitive).
    pub fn job(&self, name: &str) -> Option<&JobTypeDef> {
        self.jobs.get(&name.to_ascii_lowercase())
    }

    /// Job provider by name (ASCII case-insensitive).
    pub fn job_provider(&self, name: &str) -> Option<&JobProviderDef> {
        self.job_providers.get(&name.to_ascii_lowercase())
    }

    /// Story object by story id (ASCII case-insensitive).
    pub fn story_object(&self, story_id: &str) -> Option<&StoryObjectDef> {
        self.story_objects.get(&story_id.to_ascii_lowercase())
    }

    /// Spawn section by section name (ASCII case-insensitive).
    pub fn spawn_section(&self, section: &str) -> Option<&SpawnSectionDef> {
        self.spawn_sections.get(&section.to_ascii_lowercase())
    }

    /// Level by name (ASCII case-insensitive).
    pub fn level(&self, name: &str) -> Option<&GameLevel> {
        self.levels.get(&name.to_ascii_lowercase())
    }

    /// Terrain purpose by name (ASCII case-insensitive).
    pub fn purpose(&self, name: &str) -> Option<&TerrainPurposeDef> {
        self.purposes.get(&name.to_ascii_lowercase())
    }

    /// Smart terrain registry.
    pub fn terrains(&self) -> &Registry<String, SmartTerrainDef> {
        &self.terrains
    }

    /// Mutable access to the smart terrain registry.
    pub fn terrains_mut(&mut self) -> &mut Registry<String, SmartTerrainDef> {
        &mut self.terrains
    }

    /// Squad template registry.
    pub fn squads(&self) -> &Registry<String, SquadDef> {
        &self.squads
    }

    /// Mutable access to the squad template registry.
    pub fn squads_mut(&mut self) -> &mut Registry<String, SquadDef> {
        &mut self.squads
    }

    /// Job type registry.
    pub fn jobs(&self) -> &Registry<String, JobTypeDef> {
        &self.jobs
    }

    /// Mutable access to the job type registry.
    pub fn jobs_mut(&mut self) -> &mut Registry<String, JobTypeDef> {
        &mut self.jobs
    }

    /// Job provider registry.
    pub fn job_providers(&self) -> &Registry<String, JobProviderDef> {
        &self.job_providers
    }

    /// Mutable access to the job provider registry.
    pub fn job_providers_mut(&mut self) -> &mut Registry<String, JobProviderDef> {
        &mut self.job_providers
    }

    /// Story object registry.
    pub fn story_objects(&self) -> &Registry<String, StoryObjectDef> {
        &self.story_objects
    }

    /// Mutable access to the story object registry.
    pub fn story_objects_mut(&mut self) -> &mut Registry<String, StoryObjectDef> {
        &mut self.story_objects
    }

    /// Spawn section registry.
    pub fn spawn_sections(&self) -> &Registry<String, SpawnSectionDef> {
        &self.spawn_sections
    }

    /// Mutable access to the spawn section registry.
    pub fn spawn_sections_mut(&mut self) -> &mut Registry<String, SpawnSectionDef> {
        &mut self.spawn_sections
    }

    /// Level registry.
    pub fn levels(&self) -> &Registry<String, GameLevel> {
        &self.levels
    }

    /// Mutable access to the level registry.
    pub fn levels_mut(&mut self) -> &mut Registry<String, GameLevel> {
        &mut self.levels
    }

    /// Terrain purpose registry.
    pub fn purposes(&self) -> &Registry<String, TerrainPurposeDef> {
        &self.purposes
    }

    /// Mutable access to the terrain purpose registry.
    pub fn purposes_mut(&mut self) -> &mut Registry<String, TerrainPurposeDef> {
        &mut self.purposes
    }

    /// Entry counts per registry.
    pub fn counts(&self) -> AlifeRegistryCounts {
        AlifeRegistryCounts {
            terrains: self.terrains.len(),
            squads: self.squads.len(),
            jobs: self.jobs.len(),
            job_providers: self.job_providers.len(),
            story_objects: self.story_objects.len(),
            spawn_sections: self.spawn_sections.len(),
            levels: self.levels.len(),
            purposes: self.purposes.len(),
        }
    }

    /// Remove every record owned by `owner` (addon scope cleanup). Returns
    /// the number of removed records per registry.
    pub fn remove_owner(&mut self, owner: &Owner) -> AlifeRegistryCounts {
        AlifeRegistryCounts {
            terrains: self.terrains.remove_owner(owner),
            squads: self.squads.remove_owner(owner),
            jobs: self.jobs.remove_owner(owner),
            job_providers: self.job_providers.remove_owner(owner),
            story_objects: self.story_objects.remove_owner(owner),
            spawn_sections: self.spawn_sections.remove_owner(owner),
            levels: self.levels.remove_owner(owner),
            purposes: self.purposes.remove_owner(owner),
        }
    }

    /// Check the cross-registry references: every story object of kind
    /// [`StoryObjectKind::Squad`] must point at a registered squad section and
    /// every job provider purpose must be a registered terrain purpose.
    pub fn validate(&self) -> Result<(), Vec<AlifeRegistryIssue>> {
        let mut issues = Vec::new();
        for (_, entry) in self.story_objects.iter() {
            let record = &entry.value;
            if record.kind == StoryObjectKind::Squad && !self.squads.contains(&record.section) {
                issues.push(AlifeRegistryIssue::UnknownSection {
                    story_id: record.story_id.clone(),
                    section: record.section.clone(),
                });
            }
        }
        for (_, entry) in self.job_providers.iter() {
            let record = &entry.value;
            for purpose in &record.purposes {
                if !self.purposes.contains(purpose) {
                    issues.push(AlifeRegistryIssue::UnknownPurpose {
                        provider: record.name.clone(),
                        purpose: purpose.clone(),
                    });
                }
            }
        }
        if issues.is_empty() {
            Ok(())
        } else {
            Err(issues)
        }
    }

    /// Move the registries into a shared [`RegistryHub`] under
    /// `gwe-alife.registries`.
    pub fn into_hub(self, hub: &RegistryHub) -> Result<RegistryRef<Self>, HubError> {
        hub.insert("gwe-alife.registries", self)
    }
}
