//! `gwe-alife` — ALife data and offline simulation for the GlobalWar Engine
//! (variant A: simplified squad / smart-terrain level ALife, `plans/04-goap-ai.md`
//! §12, `plans/07-decisions.md` D10).
//!
//! # Layers
//!
//! * [`game_graph`] — `CGameGraph` reader (level graph embedded in
//!   `all.spawn` chunk 4): header/levels, vertices (level / node ids,
//!   positions), CSR edges with distances, deterministic Dijkstra
//!   ([`GameGraph::shortest_path`], [`GameGraph::dijkstra`] with reusable
//!   [`PathScratch`]), [`GameGraph::nearest_vertex`], level sub-graphs and a
//!   deterministic local kNN graph over `graph_point` positions for levels
//!   outside the game graph (`factory`).
//! * [`spawn`] — `.spawn` readers: global `all.spawn` (header + spawn graph
//!   chunk 1) and per-level `level.spawn`; every object yields spawn id,
//!   section, name, position, angle, parent id and flags. Uses
//!   `xrGame/alife_spawn_registry*.cpp` and `CSE_Abstract::Spawn_Write`.
//! * [`smart`] — smart terrain configs (`configs/scripts/<level>/smart/*.ltx`)
//!   parsed with `gwe-assets` `LtxDocument`, paired by name with the spawn
//!   `smart_terrain` objects (the LTX files carry no position).
//! * [`squad`] — squad templates from `configs/misc/squad_descr.ltx`
//!   (factions, member lists / size ranges).
//! * [`loader`] — [`LevelDataset::load`]: assembles the data above for one
//!   level from an [`gwe_assets::AssetRoot`].
//! * [`sim`] — [`AlifeWorld`]: offline tick over squads and smart terrains
//!   (target selection by graph distance and free capacity, route following
//!   by edge distance, occupancy, dwell/leave, online/offline bubble),
//!   deterministic, allocation-free in steady state, profiler zones
//!   `alife/tick`, `alife/select`, `alife/online`.
//!
//! # Format notes (verified against the GlobalWar content in
//! `D:\Games\GlobalWarRust\gamedata`)
//!
//! * `levels/<level>/level.game` is **not** the game graph: it holds patrol
//!   paths (`WAY_PATROLPATH_CHUNK`) and `rpoints`. It is read through
//!   `gwe-assets-xray`'s [`gwe_assets_xray::LevelGame`]. The game graph is
//!   `spawns/all.spawn` chunk 4 (GlobalWar: version 10, 5 999 vertices,
//!   14 833 edges, 840 466 death points, 35 levels).
//! * `all.spawn` (109 MB): chunk 0 header, chunk 1 spawn graph (22 081
//!   objects), chunk 2 artefact positions, chunk 3 patrol paths, chunk 4
//!   game graph (96.5 MB; 99.6 % death points and cross tables, which this
//!   crate skips — only 343 KB are read from disk).
//! * `level.spawn` is a flat `[u32 index][u32 size][spawn packet]` list
//!   (factory: 358 objects, 16 smart terrains; labx8: 367 objects,
//!   3 smart terrains; 41 `graph_point` objects match the 41 game graph
//!   vertices of level `labx8`).
//! * `configs/scripts/<level>/smart/*.ltx`: 575 files across 34 levels (all
//!   have `[smart_terrain]` with `squad_id`, `max_population`); 569 of them
//!   match the 569 `smart_terrain` objects of `all.spawn` by name.
//! * `configs/misc/squad_descr.ltx` (with includes): 1 408 templates, 49
//!   factions.
//!
//! # Limitations
//!
//! Not covered (by design of variant A): per-object X-Ray ALife simulation
//! (individual NPC state, inventory, economy, offline tasks/quests, trade),
//! scripted smart terrain schemes (`xr_logic`, `[exclusive]` job logic,
//! `[respawn@...]` logic, `[spawn_monsters]` scripts), squad relations and
//! combat, faction warfare, story ids. Mutable world state is exportable and
//! restorable via [`AlifeWorld::export_state`] / [`AlifeWorld::import_state`]
//! (terrains, squads, config, counters); the on-disk container is owned by
//! the snapshot layer.
//! Positions of non-`CSE_Abstract` class data in spawn packets (inventory,
//! shape, custom data) beyond the `CSE_ALifeObject` state head (spawn ini,
//! numeric story ids) are ignored.

/// Wave 18C (D24 item 5): simulation board — smart terrain purposes and
/// derived squad jobs (`SimBoard`, `SquadJob`, `TerrainPurpose`).
pub mod board;
pub mod error;
pub mod game_graph;
pub mod loader;
pub mod registry;
pub mod sim;
pub mod smart;
pub mod spawn;
pub mod squad;
pub mod story;

pub use error::{AlifeError, AlifeResult};
pub use game_graph::{
    GameGraph, GameGraphHeader, GameLevel, GamePath, GraphEdge, GraphLoadInfo, GraphVertex,
    PathScratch, DEATH_POINT_SIZE, EDGE_SIZE, LOCATION_TYPE_COUNT, VERTEX_SIZE,
};
pub use loader::{GraphSource, LevelDataset, LoadTimings, ALL_SPAWN_PATH, LOCAL_GRAPH_NEIGHBORS};
pub use sim::{
    AlifeConfig, AlifeStats, AlifeWorld, AlifeWorldState, MemberId, SmartTerrain, Squad, SquadId,
    SquadSpec, SquadState, TerrainId, TerrainSpec, VertexId, MAX_ALIFE_AGENTS, MAX_ALIFE_SQUADS,
    MAX_ALIFE_TERRAINS,
};
pub use smart::{
    load_all_defs, load_level_terrains, LevelTerrainsStats, SmartTerrainDef, DEFAULT_MAX_POPULATION,
};
pub use spawn::{
    story_name_from_spawn_ini, SpawnFile, SpawnHeader, SpawnObject, ALL_SPAWN_ARTEFACT_CHUNK,
    ALL_SPAWN_GAME_GRAPH_CHUNK, ALL_SPAWN_HEADER_CHUNK, ALL_SPAWN_OBJECTS_CHUNK,
    ALL_SPAWN_PATROL_CHUNK, GRAPH_POINT_SECTION, INVALID_STORY_ID, M_SPAWN, M_SPAWN_VERSION,
    SMART_TERRAIN_SECTION, STATE_SPAWN_STORY_ID_VERSION, STATE_STORY_ID_VERSION,
    STORY_OBJECT_SECTION,
};
pub use story::{StoryConflict, StoryIndex};
pub use squad::{
    load_squad_defs, parse_npc_in_squad, SquadDef, SquadDefs, SquadWarningGroup,
    MAX_NPC_IN_SQUAD, MAX_WARNING_EXAMPLES, SQUAD_DESCR_PATH, SQUAD_PARENT_DOCS,
};
pub use board::{
    job_for_terrain, SimBoard, SimBoardEntry, SimBoardStats, SquadJob, TerrainPurpose,
};
pub use registry::{
    AlifeRegistries, AlifeRegistryCounts, AlifeRegistryIssue, JobProviderDef, JobTypeDef,
    SpawnSectionDef, SpawnSectionKind, StoryObjectDef, StoryObjectKind, TerrainPurposeDef,
};
