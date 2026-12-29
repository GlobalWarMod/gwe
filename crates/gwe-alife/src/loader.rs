//! Loading the ALife data of one level from a GlobalWar / X-Ray asset root.
//!
//! [`LevelDataset::load`] combines the readers of the crate:
//!
//! * `levels/<level>/level.spawn` — all spawn objects of the level with
//!   positions (including `smart_terrain` zones and `graph_point` anchors);
//! * `levels/<level>/level.game` — patrol paths (`LevelGame` of
//!   `gwe-assets-xray`; `level.game` is *not* the game graph, see
//!   [`crate::game_graph`]);
//! * `configs/scripts/<level>/smart/*.ltx` matched with the spawn smart
//!   terrain objects ([`crate::smart`]);
//! * `spawns/all.spawn` chunk 4 — the global `CGameGraph`; for levels present
//!   in the game graph the routing graph is the real level sub-graph with
//!   cross-level edges dropped, otherwise (the `factory` test map) a local
//!   kNN graph over the real `graph_point` positions with synthetic edges;
//! * `configs/misc/squad_descr.ltx` — squad templates ([`crate::squad`]).

use std::time::{Duration, Instant};

use gwe_assets::{AssetError, AssetRoot};
use gwe_assets_xray::LevelGame;

use crate::error::{AlifeError, AlifeResult};
use crate::game_graph::{GameGraph, GraphLoadInfo};
use crate::smart::{self, LevelTerrainsStats, SmartTerrainDef};
use crate::spawn::SpawnFile;
use crate::squad::{self, SquadDefs};

/// Virtual path of the global spawn with the embedded game graph.
pub const ALL_SPAWN_PATH: &str = "spawns/all.spawn";
/// Number of nearest neighbours per point for the local synthetic graph.
pub const LOCAL_GRAPH_NEIGHBORS: usize = 4;

/// Where the routing graph of a level came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GraphSource {
    /// Real level sub-graph of the global game graph embedded in `all.spawn`.
    GlobalLevel {
        /// Level id of the level in the game graph header.
        level_id: u8,
        /// Vertex count of the whole game graph.
        global_vertices: usize,
        /// Edge count of the whole game graph.
        global_edges: usize,
        /// Number of levels in the game graph header.
        global_levels: usize,
    },
    /// Local graph over the real `graph_point` spawn positions with synthetic
    /// kNN edges (level is absent from the game graph, e.g. `factory`).
    LocalGraphPoints {
        /// Number of `graph_point` spawn objects used as vertices.
        points: usize,
        /// Nearest neighbours connected in both directions.
        neighbors: usize,
    },
}

impl GraphSource {
    /// Level id of the vertices of the routing graph (`nearest_vertex` key).
    pub fn routing_level_id(&self) -> u8 {
        match self {
            GraphSource::GlobalLevel { level_id, .. } => *level_id,
            GraphSource::LocalGraphPoints { .. } => 0,
        }
    }

    /// Whether the routing graph edges are synthesized (kNN) rather than
    /// taken from the game graph.
    pub fn has_synthetic_edges(&self) -> bool {
        matches!(self, GraphSource::LocalGraphPoints { .. })
    }
}

/// Wall-clock timings of the loading phases.
#[derive(Debug, Clone, Copy, Default)]
pub struct LoadTimings {
    /// Reading and parsing `level.spawn`.
    pub spawn: Duration,
    /// Reading and parsing `level.game` (patrol paths).
    pub level_game: Duration,
    /// Reading and parsing the smart terrain configs + spawn pairing.
    pub smart_terrains: Duration,
    /// Reading the `all.spawn` graph chunk and building the routing graph.
    pub game_graph: Duration,
    /// Reading and parsing the squad templates.
    pub squads: Duration,
}

impl LoadTimings {
    /// Sum of all phases.
    pub fn total(&self) -> Duration {
        self.spawn + self.level_game + self.smart_terrains + self.game_graph + self.squads
    }
}

/// ALife data of one level loaded from the asset root.
#[derive(Debug)]
pub struct LevelDataset {
    /// Level name (directory under `levels/`).
    pub level: String,
    /// Routing graph of the level (real sub-graph or local synthetic kNN).
    pub graph: GameGraph,
    // Strictly increasing global vertex ids, empty for synthetic graphs.
    global_ids: Vec<u32>,
    /// Where [`LevelDataset::graph`] came from.
    pub graph_source: GraphSource,
    /// Full global game graph (all levels) from `all.spawn` chunk 4.
    pub global_game_graph: GameGraph,
    /// Disk read bookkeeping of the graph chunk (`all.spawn` chunk 4).
    pub graph_load_info: GraphLoadInfo,
    /// Patrol path names from `level.game`.
    pub patrol_paths: Vec<String>,
    /// Parsed per-level spawn.
    pub spawn: SpawnFile,
    /// Smart terrain definitions of the level (config + spawn position).
    pub smart_terrains: Vec<SmartTerrainDef>,
    /// Smart terrain matching statistics.
    pub terrain_stats: LevelTerrainsStats,
    /// Squad templates from `configs/misc/squad_descr.ltx`.
    pub squad_defs: SquadDefs,
}

impl LevelDataset {
    /// Load the dataset of `level` from `root`.
    pub fn load(root: &AssetRoot, level: &str) -> AlifeResult<Self> {
        Ok(Self::load_timed(root, level)?.0)
    }

    /// Load the dataset and report the phase timings.
    pub fn load_timed(root: &AssetRoot, level: &str) -> AlifeResult<(Self, LoadTimings)> {
        smart::validate_level_name(level)?;
        let mut timings = LoadTimings::default();

        let t = Instant::now();
        let spawn_bytes = root.read(&format!("levels/{level}/level.spawn"))?;
        let mut spawn = SpawnFile::parse_level_spawn(&spawn_bytes)?;
        timings.spawn = t.elapsed();

        let t = Instant::now();
        let patrol_paths = match root.read(&format!("levels/{level}/level.game")) {
            Ok(bytes) => LevelGame::parse(&bytes)?.patrol_paths,
            Err(AssetError::NotFound(_)) => {
                spawn
                    .warnings
                    .push(format!("levels/{level}/level.game is missing; patrol paths are empty"));
                Vec::new()
            }
            Err(e) => return Err(e.into()),
        };
        timings.level_game = t.elapsed();

        let t = Instant::now();
        let (smart_terrains, terrain_stats) = smart::load_level_terrains(root, level, &spawn.objects)?;
        timings.smart_terrains = t.elapsed();

        let t = Instant::now();
        let spawn_path = root.find(ALL_SPAWN_PATH)?;
        let (global_game_graph, graph_load_info) = GameGraph::load_from_spawn_file(&spawn_path)?;
        let (graph, global_ids, graph_source) = if let Some(lvl) = global_game_graph.level_by_name(level) {
            let (sub, global_ids) = global_game_graph.level_subgraph(lvl.id).ok_or_else(|| {
                AlifeError::invalid(
                    "game graph",
                    format!("level '{level}' has a header entry but no vertices"),
                )
            })?;
            (
                sub,
                global_ids,
                GraphSource::GlobalLevel {
                    level_id: lvl.id,
                    global_vertices: global_game_graph.vertex_count(),
                    global_edges: global_game_graph.edge_count(),
                    global_levels: global_game_graph.levels().len(),
                },
            )
        } else {
            let points: Vec<[f32; 3]> = spawn
                .objects
                .iter()
                .filter(|o| o.is_graph_point())
                .map(|o| o.position)
                .collect();
            if points.len() < 2 {
                return Err(AlifeError::invalid(
                    "level graph",
                    format!(
                        "level '{level}' is not in the game graph ({} levels) and has {} graph_point spawn objects; no routing graph can be built",
                        global_game_graph.levels().len(),
                        points.len()
                    ),
                ));
            }
            let graph = GameGraph::from_level_points(&points, LOCAL_GRAPH_NEIGHBORS)?;
            (
                graph,
                Vec::new(),
                GraphSource::LocalGraphPoints {
                    points: points.len(),
                    neighbors: LOCAL_GRAPH_NEIGHBORS,
                },
            )
        };
        timings.game_graph = t.elapsed();

        let t = Instant::now();
        let squad_defs = squad::load_squad_defs(root)?;
        timings.squads = t.elapsed();

        let dataset = LevelDataset {
            level: level.to_string(),
            graph,
            graph_source,
            global_ids,
            global_game_graph,
            graph_load_info,
            patrol_paths,
            spawn,
            smart_terrains,
            terrain_stats,
            squad_defs,
        };
        Ok((dataset, timings))
    }

    /// Resolve a routing vertex without guessing ids for synthetic levels.
    pub fn global_vertex_id(&self, local: u32) -> Option<u32> {
        self.global_ids.get(local as usize).copied()
    }

    /// Reject foreign vertices, including ids that happen to fit the local graph.
    pub fn local_vertex_id(&self, global: u32) -> Option<u32> {
        self.global_ids.binary_search(&global).ok().map(|i| i as u32)
    }

    /// Directed exits from a routing vertex. Targets are global vertex ids.
    /// Graph connectivity alone does not grant permission to enter a level.
    pub fn exits(&self, local: u32) -> impl Iterator<Item = &crate::game_graph::GraphEdge> {
        let graph = &self.global_game_graph;
        let level = self.routing_level_id();
        self.global_vertex_id(local)
            .into_iter()
            .flat_map(move |id| graph.neighbors(id))
            .filter(move |edge| graph.vertex(edge.to).is_some_and(|v| v.level_id != level))
    }

    /// Level id used to look up vertices of the routing graph.
    pub fn routing_level_id(&self) -> u8 {
        self.graph_source.routing_level_id()
    }

    /// Real `graph_point` positions from the level spawn.
    pub fn graph_points(&self) -> Vec<[f32; 3]> {
        self.spawn
            .objects
            .iter()
            .filter(|o| o.is_graph_point())
            .map(|o| o.position)
            .collect()
    }

    /// Smart terrains with a known position (usable by the simulation).
    pub fn positioned_terrains(&self) -> impl Iterator<Item = &SmartTerrainDef> {
        self.smart_terrains.iter().filter(|t| t.position.is_some())
    }
}
