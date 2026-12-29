//! Offline ALife world model (variant A: squad / smart terrain level).
//!
//! The world keeps two entity lists indexed by dense integer ids:
//!
//! * [`SmartTerrain`] — a point of interest with a position, the routing
//!   graph vertex it sits on, a member capacity (`max_population`) and
//!   occupancy counters (`occupants` = agents present, `reserved` = agents of
//!   squads moving towards it);
//! * [`Squad`] — a group of agents (`members`), its faction, state machine
//!   (`Idle -> Moving -> Occupying -> Idle`), a route over the game graph
//!   ([`crate::game_graph::GameGraph`]) and an online flag.
//!
//! [`AlifeWorld::tick`] advances the world by `dt` seconds:
//!
//! 1. every squad, strictly in id order:
//!    * [`SquadState::Occupying`]: counts down `dwell_remaining`, then leaves
//!      the terrain (occupancy is released) and becomes [`SquadState::Idle`];
//!    * [`SquadState::Idle`]: picks the free terrain (enough capacity for the
//!      squad, reachable by the graph) with the smallest graph distance and
//!      reserves its capacity, builds the route and becomes
//!      [`SquadState::Moving`]; without a candidate it retries after
//!      `idle_retry_time`;
//!    * [`SquadState::Moving`]: spends `speed * dt` metres along the route
//!      edges, interpolating the position; on reaching the destination vertex
//!      the squad occupies the terrain and stays there for `dwell_time`.
//! 2. (optional) refreshes the online/offline flags when an online radius
//!    and centre are set, against the positions after movement;
//! 3. recomputes the state/online gauges of [`AlifeStats`].
//!
//! Determinism: single-threaded, squads are processed in id order, candidate
//! terrains are compared by `(distance, terrain id)` and the Dijkstra heap
//! breaks ties by the lower vertex id. There is no `rand`, no hash map
//! iteration and no wall clock in the tick.
//!
//! Allocations: the tick reuses a [`PathScratch`], a path buffer and the
//! per-squad `path` buffers, so once the paths fit their reserved capacity
//! the tick performs no heap allocations (`tests/no_alloc.rs` asserts it for
//! a steady-state run).
//!
//! Profiling zones (`gwe-profiler`): `alife/tick`, `alife/select`,
//! `alife/online`.

use gwe_profiler::zone;

use crate::board::{
    job_for_terrain, SimBoard, SimBoardEntry, SimBoardStats, SquadJob, TerrainPurpose,
};
use crate::error::{AlifeError, AlifeResult};
use crate::game_graph::{GameGraph, PathScratch};

/// Vertex id of the routing (game) graph.
pub type VertexId = u32;
/// Smart terrain id (index in [`AlifeWorld::terrains`]).
pub type TerrainId = u32;
/// Squad id (index in [`AlifeWorld::squads`]).
pub type SquadId = u32;
/// Agent id (member id, assigned sequentially at spawn).
pub type MemberId = u32;

/// Upper bound of squads in one offline world (plan 63/W4): checked before
/// synthetic terrain/scenario generation so an oversized input is refused
/// instead of reserving memory.
pub const MAX_ALIFE_SQUADS: usize = 1_000_000;
/// Upper bound of agents (sum of squad member counts) in one world.
pub const MAX_ALIFE_AGENTS: u32 = 1_000_000;
/// Upper bound of smart terrains in one world.
pub const MAX_ALIFE_TERRAINS: usize = 1_000_000;

/// State of a squad in the offline simulation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SquadState {
    /// No target; waits for the next target search.
    Idle,
    /// Following a route to the target smart terrain.
    Moving,
    /// Staying at a smart terrain until the dwell timer expires.
    Occupying,
}

/// One squad of the offline ALife.
#[derive(Debug, Clone, PartialEq)]
pub struct Squad {
    /// Squad id (`index` in [`AlifeWorld::squads`]).
    pub id: SquadId,
    /// Faction name (from squad templates / caller).
    pub faction: String,
    /// Agent ids of the members.
    pub members: Vec<MemberId>,
    /// Number of members (`members.len()`, also the capacity weight).
    pub member_count: u32,
    /// Offline movement speed in metres per second.
    pub speed: f32,
    /// Current state.
    pub state: SquadState,
    /// Smart terrain currently occupied.
    pub terrain: Option<TerrainId>,
    /// Smart terrain the squad is moving to.
    pub target: Option<TerrainId>,
    /// Planned route over the game graph (`path[path_index]` is the vertex
    /// the squad is moving away from).
    pub path: Vec<VertexId>,
    /// Index of the current edge start inside [`Squad::path`].
    pub path_index: usize,
    /// Metres travelled along the current edge.
    pub edge_progress: f32,
    /// Whether the squad is inside the online bubble.
    pub online: bool,
    /// World position (interpolated along the current edge, or the terrain
    /// position while occupying).
    pub position: [f32; 3],
    /// Last graph vertex the squad reached (route origin while idle).
    pub vertex: VertexId,
    /// Seconds left before leaving the terrain (while occupying) or before
    /// the next target search (while idle).
    pub dwell_remaining: f32,
}

/// One smart terrain in the offline ALife.
#[derive(Debug, Clone, PartialEq)]
pub struct SmartTerrain {
    /// Terrain id (`index` in [`AlifeWorld::terrains`]).
    pub id: TerrainId,
    /// Name (config / spawn name, or a synthetic bench name).
    pub name: String,
    /// World position.
    pub position: [f32; 3],
    /// Routing graph vertex used to reach and occupy the terrain.
    pub vertex: VertexId,
    /// Capacity in agents (`max_population`).
    pub capacity: u32,
    /// Agents currently present.
    pub occupants: u32,
    /// Agents of squads currently moving here (reserved capacity).
    pub reserved: u32,
    /// Squads currently present.
    pub squads: Vec<SquadId>,
    /// Whether the terrain is a synthetic bench / test entry.
    pub synthetic: bool,
}

impl SmartTerrain {
    /// Capacity still available for new squads (agents).
    pub fn free_capacity(&self) -> u32 {
        self.capacity.saturating_sub(self.occupants.saturating_add(self.reserved))
    }
}

/// Parameters for [`AlifeWorld::add_terrain`].
#[derive(Debug, Clone)]
pub struct TerrainSpec {
    /// Terrain name.
    pub name: String,
    /// World position.
    pub position: [f32; 3],
    /// Routing graph vertex.
    pub vertex: VertexId,
    /// Capacity in agents.
    pub capacity: u32,
    /// Mark as synthetic (bench / generated).
    pub synthetic: bool,
}

/// Parameters for [`AlifeWorld::add_squad`].
#[derive(Debug, Clone)]
pub struct SquadSpec {
    /// Faction name.
    pub faction: String,
    /// Number of members (>= 1).
    pub member_count: u32,
    /// Starting graph vertex (valid id in the world graph).
    pub start_vertex: VertexId,
    /// Movement speed in metres per second.
    pub speed: f32,
}

/// Tunables of the offline simulation.
#[derive(Debug, Clone, PartialEq)]
pub struct AlifeConfig {
    /// Seconds a squad stays at a terrain before it leaves
    /// (`sim_squad` holds its position until a new task arrives).
    pub dwell_time: f32,
    /// Seconds before an idle squad retries a failed target search.
    pub idle_retry_time: f32,
    /// Default squad speed in metres per second.
    pub default_speed: f32,
    /// Online bubble radius in metres (`<= 0` disables online switching).
    pub online_radius: f32,
    /// Reserved capacity of every [`Squad::path`] buffer; `0` means "the
    /// vertex count of the world graph" (a shortest path is never longer).
    pub path_capacity: usize,
}

impl Default for AlifeConfig {
    fn default() -> Self {
        Self {
            dwell_time: 20.0,
            idle_retry_time: 2.0,
            default_speed: 4.0,
            online_radius: 0.0,
            path_capacity: 0,
        }
    }
}

/// Counters of the offline simulation (cumulative plus current gauges).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AlifeStats {
    /// Number of ticks executed.
    pub ticks: u64,
    /// Squads that started moving to a terrain.
    pub movements_started: u64,
    /// Squads that arrived and occupied a terrain.
    pub occupations: u64,
    /// Squads that left a terrain after the dwell time.
    pub departures: u64,
    /// Target searches performed by idle squads.
    pub target_searches: u64,
    /// Target searches that found no free reachable terrain.
    pub target_failures: u64,
    /// Moves cancelled because a route edge disappeared from the graph.
    pub unreachable_targets: u64,
    /// Online refreshes performed.
    pub online_updates: u64,
    /// Online/offline flag changes.
    pub online_switches: u64,
    /// Squads idle at the end of the last tick.
    pub squads_idle: u32,
    /// Squads moving at the end of the last tick.
    pub squads_moving: u32,
    /// Squads occupying a terrain at the end of the last tick.
    pub squads_occupying: u32,
    /// Squads currently online.
    pub squads_online: u32,
    /// Squads currently offline.
    pub squads_offline: u32,
    /// Agents currently online.
    pub agents_online: u32,
    /// Agents currently offline.
    pub agents_offline: u32,
}

/// Complete restorable state of an [`AlifeWorld`] (everything except the
/// immutable routing graph and the reusable Dijkstra scratch buffers).
///
/// Produced by [`AlifeWorld::export_state`] and applied by
/// [`AlifeWorld::import_state`]. The routing graph comes from the level data
/// and must be the same graph the state was exported from (the importer
/// validates every vertex/terrain/squad reference against it).
#[derive(Debug, Clone, PartialEq)]
pub struct AlifeWorldState {
    /// Simulation tunables (dwell/retry times, default speed, online radius,
    /// path capacity).
    pub config: AlifeConfig,
    /// Smart terrains with occupancy, reservations and occupying squads.
    pub terrains: Vec<SmartTerrain>,
    /// Squads with their state machine, route and position.
    pub squads: Vec<Squad>,
    /// Next member id assigned by [`AlifeWorld::add_squad`].
    pub next_member: MemberId,
    /// Total number of agents in all squads.
    pub total_agents: u32,
    /// Online bubble centre used by [`AlifeWorld::tick`].
    pub online_center: Option<[f32; 3]>,
    /// Cumulative counters and current gauges.
    pub stats: AlifeStats,
}

impl AlifeWorldState {
    /// Validates every structural invariant and cross-reference of this state
    /// against `graph` (the routing graph the state was exported from) before
    /// it is imported or restored. Shared by [`AlifeWorld::import_state`] and
    /// the snapshot loader of the unified `WorldSim`, so both entry points
    /// accept exactly the same terrain/squad/route states (plan 65, V2).
    ///
    /// Rejects states that cannot be represented by the offline world:
    /// out-of-range terrain/squad/vertex references, duplicate or missing
    /// dense member ids, inconsistent occupancy/reservation sums, a squad FSM
    /// that disagrees with its route, an invalid route edge (all pairs are
    /// checked, not only the current edge), a route whose last vertex is not
    /// the target terrain vertex, and a single-vertex route that is not both
    /// the current vertex and the target terrain vertex. Nothing is mutated.
    pub fn validate(&self, graph: &GameGraph) -> AlifeResult<()> {
        let n = graph.vertex_count();
        let bad = |reason: String| AlifeError::invalid("alife world state", reason);
        let cfg = &self.config;
        if !cfg.dwell_time.is_finite() || cfg.dwell_time < 0.0 {
            return Err(bad(format!("invalid dwell_time {}", cfg.dwell_time)));
        }
        if !cfg.idle_retry_time.is_finite() || cfg.idle_retry_time < 0.0 {
            return Err(bad(format!(
                "invalid idle_retry_time {}",
                cfg.idle_retry_time
            )));
        }
        if !cfg.default_speed.is_finite() || cfg.default_speed < 0.0 {
            return Err(bad(format!("invalid default_speed {}", cfg.default_speed)));
        }
        if !cfg.online_radius.is_finite() || cfg.online_radius < 0.0 {
            return Err(bad(format!(
                "invalid online_radius {}",
                cfg.online_radius
            )));
        }
        // Plan 63/W4: a restored configuration must not request a per-squad
        // route reservation beyond the graph (a shortest path never has more
        // vertices than the graph).
        if cfg.path_capacity > n {
            return Err(bad(format!(
                "path_capacity {} exceeds the routing graph vertex count {n}",
                cfg.path_capacity
            )));
        }
        if self.terrains.len() > MAX_ALIFE_TERRAINS {
            return Err(bad(format!(
                "terrain count {} exceeds the limit of {MAX_ALIFE_TERRAINS}",
                self.terrains.len()
            )));
        }
        if self.squads.len() > MAX_ALIFE_SQUADS {
            return Err(bad(format!(
                "squad count {} exceeds the limit of {MAX_ALIFE_SQUADS}",
                self.squads.len()
            )));
        }
        if self.total_agents > MAX_ALIFE_AGENTS {
            return Err(bad(format!(
                "total_agents {} exceeds the limit of {MAX_ALIFE_AGENTS}",
                self.total_agents
            )));
        }
        if let Some(c) = self.online_center {
            if !c.iter().all(|v| v.is_finite()) {
                return Err(bad("non-finite online centre".to_owned()));
            }
        }
        let terrain_count = self.terrains.len() as u32;
        let squad_count = self.squads.len() as u32;
        // First-owner table by dense squad id for the terrain `squads` lists
        // (plan 78/M2): `0` = not listed yet, otherwise the 1-based terrain
        // index of the last list the squad was seen in.
        let mut listed_by = vec![0u32; squad_count as usize];
        for (i, t) in self.terrains.iter().enumerate() {
            if t.id != i as u32 {
                return Err(bad(format!("terrain {i} has id {}", t.id)));
            }
            if !t.position.iter().all(|v| v.is_finite()) {
                return Err(bad(format!("terrain {i} has a non-finite position")));
            }
            if t.vertex as usize >= n {
                return Err(bad(format!(
                    "Alife terrain {i} vertex {} is out of range ({n} vertices)",
                    t.vertex
                )));
            }
            // Occupancy sums are checked in u64 so a huge logical capacity
            // cannot be exceeded by wrapped u32 counters (plan 63/W4).
            if u64::from(t.occupants) + u64::from(t.reserved) > u64::from(t.capacity) {
                return Err(bad(format!(
                    "terrain {i} occupancy {} + reservations {} exceed capacity {}",
                    t.occupants, t.reserved, t.capacity
                )));
            }
            for &sid in &t.squads {
                if sid >= squad_count {
                    return Err(bad(format!(
                        "terrain {i} references squad {sid} (state has {squad_count} squads)"
                    )));
                }
            }
            // Plan 78/M2: first-owner table by dense squad id — `listed_by[sid]`
            // is `i + 1` once squad `sid` was seen in terrain `i`'s list; a
            // repeat in the same list is a duplicate, in O(1) per entry instead
            // of the quadratic prefix scan. Entries are checked in the same
            // order and with the same error as before.
            let stamp = i as u32 + 1;
            if t.squads.len() > 1 {
                for &ia in &t.squads {
                    if listed_by[ia as usize] == stamp {
                        return Err(bad(format!("terrain {i} lists squad {ia} twice")));
                    }
                    listed_by[ia as usize] = stamp;
                }
            } else if let Some(&ia) = t.squads.first() {
                listed_by[ia as usize] = stamp;
            }
        }
        let mut members_total = 0u64;
        // Dense member ids (V2): the bridge indexes its member tables by the
        // member id, so ids must be exactly 0..total_agents with no gaps and
        // no duplicates.
        let mut seen_members = vec![false; self.total_agents as usize];
        for (i, s) in self.squads.iter().enumerate() {
            if s.id != i as u32 {
                return Err(bad(format!("squad {i} has id {}", s.id)));
            }
            if s.member_count == 0 || s.members.len() != s.member_count as usize {
                return Err(bad(format!(
                    "squad {i} member list has {} ids for member_count {}",
                    s.members.len(),
                    s.member_count
                )));
            }
            if s.member_count > MAX_ALIFE_AGENTS {
                return Err(bad(format!(
                    "squad {i} member_count {} exceeds the agent limit of {MAX_ALIFE_AGENTS}",
                    s.member_count
                )));
            }
            for &m in &s.members {
                if m >= self.total_agents {
                    return Err(bad(format!(
                        "squad {i} member {m} is outside the dense member range 0..{}",
                        self.total_agents
                    )));
                }
                if seen_members[m as usize] {
                    return Err(bad(format!(
                        "Alife squad {i} member {m} is listed more than once"
                    )));
                }
                seen_members[m as usize] = true;
            }
            if !s.speed.is_finite() || s.speed < 0.0 {
                return Err(bad(format!("squad {i} has invalid speed {}", s.speed)));
            }
            if s.vertex as usize >= n {
                return Err(bad(format!(
                    "squad {i} vertex {} is out of range ({n} vertices)",
                    s.vertex
                )));
            }
            for &v in &s.path {
                if v as usize >= n {
                    return Err(bad(format!(
                        "squad {i} path vertex {v} is out of range ({n} vertices)"
                    )));
                }
            }
            if s.path_index > s.path.len() {
                return Err(bad(format!(
                    "squad {i} path_index {} exceeds path length {}",
                    s.path_index,
                    s.path.len()
                )));
            }
            if let Some(t) = s.terrain {
                if t >= terrain_count {
                    return Err(bad(format!(
                        "squad {i} terrain {t} is out of range ({terrain_count} terrains)"
                    )));
                }
            }
            if let Some(t) = s.target {
                if t >= terrain_count {
                    return Err(bad(format!(
                        "squad {i} target {t} is out of range ({terrain_count} terrains)"
                    )));
                }
            }
            if !s.edge_progress.is_finite() || s.edge_progress < 0.0 {
                return Err(bad(format!(
                    "squad {i} has invalid edge_progress {}",
                    s.edge_progress
                )));
            }
            if !s.dwell_remaining.is_finite() || s.dwell_remaining < 0.0 {
                return Err(bad(format!(
                    "squad {i} has invalid dwell_remaining {}",
                    s.dwell_remaining
                )));
            }
            if !s.position.iter().all(|v| v.is_finite()) {
                return Err(bad(format!("squad {i} has a non-finite position")));
            }
            members_total = members_total
                .checked_add(u64::from(s.member_count))
                .ok_or_else(|| bad(format!("squad {i} member sum overflows u64")))?;
        }
        // Every dense member id must be covered exactly once: unique ids in
        // 0..total_agents with the sum of member counts equal to total_agents.
        if members_total != u64::from(self.total_agents) {
            return Err(bad(format!(
                "total_agents {} does not match squad member sum {members_total}",
                self.total_agents
            )));
        }
        if seen_members.iter().any(|&seen| !seen) {
            return Err(bad(format!(
                "squad member ids do not cover the dense range 0..{}",
                self.total_agents
            )));
        }
        if self.next_member < self.total_agents {
            return Err(bad(format!(
                "next_member {} is below total_agents {}",
                self.next_member, self.total_agents
            )));
        }

        let mut occupants = vec![0u64; self.terrains.len()];
        let mut reserved = vec![0u64; self.terrains.len()];
        let mut occupying = vec![0u64; self.terrains.len()];
        for (i, s) in self.squads.iter().enumerate() {
            match s.state {
                SquadState::Idle => {
                    if s.target.is_some() {
                        return Err(bad(format!("Alife idle squad {i} keeps a target")));
                    }
                    if s.terrain.is_some() {
                        return Err(bad(format!(
                            "Alife idle squad {i} keeps an occupied terrain"
                        )));
                    }
                    if !s.path.is_empty() || s.path_index != 0 || s.edge_progress != 0.0 {
                        return Err(bad(format!("Alife idle squad {i} keeps a route")));
                    }
                }
                SquadState::Occupying => {
                    let Some(tid) = s.terrain else {
                        return Err(bad(format!("Alife occupying squad {i} has no terrain")));
                    };
                    if s.target.is_some() {
                        return Err(bad(format!(
                            "Alife occupying squad {i} keeps a target"
                        )));
                    }
                    if !s.path.is_empty() || s.path_index != 0 || s.edge_progress != 0.0 {
                        return Err(bad(format!("Alife occupying squad {i} keeps a route")));
                    }
                    occupants[tid as usize] += u64::from(s.member_count);
                    occupying[tid as usize] += 1;
                }
                SquadState::Moving => {
                    let Some(tid) = s.target else {
                        return Err(bad(format!("Alife moving squad {i} has no target")));
                    };
                    if s.terrain.is_some() {
                        return Err(bad(format!(
                            "Alife moving squad {i} keeps an occupied terrain"
                        )));
                    }
                    if s.path.is_empty() || s.path_index >= s.path.len() {
                        return Err(bad(format!(
                            "Alife moving squad {i} has an empty/finished route ({} vertices, index {})",
                            s.path.len(),
                            s.path_index
                        )));
                    }
                    if s.path[s.path_index] != s.vertex {
                        return Err(bad(format!(
                            "Alife moving squad {i} vertex {} does not match route vertex {}",
                            s.vertex, s.path[s.path_index]
                        )));
                    }
                    let target_vertex = self.terrains[tid as usize].vertex;
                    if s.path.len() == 1 {
                        // A single-vertex route is legal only as a stay at the
                        // target terrain vertex the squad already stands on.
                        if s.path[0] != target_vertex || s.vertex != s.path[0] {
                            return Err(bad(format!(
                                "Alife moving squad {i} single-vertex route [{}] must be the target terrain vertex {target_vertex} and the current vertex",
                                s.path[0]
                            )));
                        }
                    } else {
                        let Some(last) = s.path.last().copied() else {
                            return Err(bad(format!("Alife moving squad {i} has an empty route")));
                        };
                        if last != target_vertex {
                            return Err(bad(format!(
                                "Alife moving squad {i} route ends at vertex {last}, not at the target terrain vertex {target_vertex}"
                            )));
                        }
                        for pair in s.path.windows(2) {
                            let (u, v) = (pair[0], pair[1]);
                            if graph.edge_distance(u, v).is_none() {
                                return Err(bad(format!(
                                    "Alife moving squad {i} route edge {u} -> {v} does not exist"
                                )));
                            }
                        }
                        if s.path_index + 1 < s.path.len() {
                            let (u, v) = (s.path[s.path_index], s.path[s.path_index + 1]);
                            let len = graph.edge_distance(u, v).unwrap_or(0.0);
                            if s.edge_progress > len + 1.0e-3 {
                                return Err(bad(format!(
                                    "Alife moving squad {i} edge progress {} exceeds edge length {len}",
                                    s.edge_progress
                                )));
                            }
                        }
                    }
                    reserved[tid as usize] += u64::from(s.member_count);
                }
            }
        }
        for (i, t) in self.terrains.iter().enumerate() {
            if u64::from(t.occupants) != occupants[i] {
                return Err(bad(format!(
                    "Alife terrain {i} occupants {} do not match occupying squads {}",
                    t.occupants, occupants[i]
                )));
            }
            if u64::from(t.reserved) != reserved[i] {
                return Err(bad(format!(
                    "Alife terrain {i} reserved {} do not match moving squads {}",
                    t.reserved, reserved[i]
                )));
            }
            if t.squads.len() as u64 != occupying[i] {
                return Err(bad(format!(
                    "Alife terrain {i} lists {} occupying squads, {} squads occupy it",
                    t.squads.len(),
                    occupying[i]
                )));
            }
            for &sid in &t.squads {
                let sq = &self.squads[sid as usize];
                if sq.state != SquadState::Occupying || sq.terrain != Some(t.id) {
                    return Err(bad(format!(
                        "Alife terrain {i} lists squad {sid} which does not occupy it"
                    )));
                }
            }
        }
        Ok(())
    }
}

/// The offline ALife world: game graph + smart terrains + squads.
#[derive(Debug)]
pub struct AlifeWorld {
    graph: GameGraph,
    config: AlifeConfig,
    terrains: Vec<SmartTerrain>,
    squads: Vec<Squad>,
    scratch: PathScratch,
    path_scratch: Vec<VertexId>,
    next_member: MemberId,
    total_agents: u32,
    online_center: Option<[f32; 3]>,
    stats: AlifeStats,
    /// Simulation board: smart terrains registered with their purpose (wave 18C).
    board: SimBoard,
    /// Whether derived squad jobs drive the dwell time at a terrain (wave 18C;
    /// off by default, so the legacy dynamics and its tests are unchanged).
    jobs_enabled: bool,
}

impl AlifeWorld {
    /// Create a world over `graph`. The Dijkstra scratch and the path buffer
    /// are allocated once here and reused by every tick.
    pub fn new(graph: GameGraph, config: AlifeConfig) -> Self {
        let n = graph.vertex_count();
        let scratch = PathScratch::new(n, graph.edge_count());
        Self {
            graph,
            config,
            terrains: Vec::new(),
            squads: Vec::new(),
            scratch,
            path_scratch: Vec::with_capacity(n),
            next_member: 0,
            total_agents: 0,
            online_center: None,
            stats: AlifeStats::default(),
            board: SimBoard::new(),
            jobs_enabled: false,
        }
    }

    /// Routing graph.
    pub fn graph(&self) -> &GameGraph {
        &self.graph
    }

    /// Configuration.
    pub fn config(&self) -> &AlifeConfig {
        &self.config
    }

    /// Mutable configuration (applies to subsequent ticks).
    pub fn config_mut(&mut self) -> &mut AlifeConfig {
        &mut self.config
    }

    /// Statistics / gauges of the last tick.
    pub fn stats(&self) -> &AlifeStats {
        &self.stats
    }

    /// Reset the statistics counters and gauges (squad and terrain state is
    /// kept).
    pub fn reset_stats(&mut self) {
        self.stats = AlifeStats::default();
    }

    /// All terrains in id order.
    pub fn terrains(&self) -> &[SmartTerrain] {
        &self.terrains
    }

    /// All squads in id order.
    pub fn squads(&self) -> &[Squad] {
        &self.squads
    }

    /// One squad by id.
    pub fn squad(&self, id: SquadId) -> Option<&Squad> {
        self.squads.get(id as usize)
    }

    /// One terrain by id.
    pub fn terrain(&self, id: TerrainId) -> Option<&SmartTerrain> {
        self.terrains.get(id as usize)
    }

    /// Total number of agents in all squads.
    pub fn total_agents(&self) -> u32 {
        self.total_agents
    }

    /// Add a smart terrain; returns its id.
    ///
    /// # Panics
    ///
    /// Panics when the terrain limit [`MAX_ALIFE_TERRAINS`] is exceeded.
    pub fn add_terrain(&mut self, spec: TerrainSpec) -> TerrainId {
        assert!(
            self.terrains.len() < MAX_ALIFE_TERRAINS,
            "AlifeWorld::add_terrain: terrain count exceeds the limit of {MAX_ALIFE_TERRAINS}"
        );
        let id = self.terrains.len() as TerrainId;
        self.terrains.push(SmartTerrain {
            id,
            name: spec.name,
            position: spec.position,
            vertex: spec.vertex,
            capacity: spec.capacity,
            occupants: 0,
            reserved: 0,
            // Plan 63/W4: the logical `max_population` capacity must never
            // reserve physical memory — the occupying-squad list grows lazily
            // with the squads that actually arrive (an oversized config value
            // like 1e9 used to request 4 GiB up front).
            squads: Vec::new(),
            synthetic: spec.synthetic,
        });
        let terrain = &self.terrains[id as usize];
        self.board
            .register_named(id, &terrain.name, terrain.capacity, terrain.synthetic);
        id
    }

    /// Add an idle squad; returns its id.
    ///
    /// # Panics
    ///
    /// Panics when the graph has no vertices, `start_vertex` is out of range,
    /// `member_count` is zero or `speed` is not a finite non-negative number,
    /// or when the squad/agent limits ([`MAX_ALIFE_SQUADS`],
    /// [`MAX_ALIFE_AGENTS`]) or the member id space would overflow.
    pub fn add_squad(&mut self, spec: SquadSpec) -> SquadId {
        let n = self.graph.vertex_count();
        assert!(n > 0, "AlifeWorld::add_squad requires a non-empty game graph");
        assert!(
            (spec.start_vertex as usize) < n,
            "squad start vertex {} is out of range ({n} vertices)",
            spec.start_vertex
        );
        assert!(spec.member_count > 0, "squad member_count must be positive");
        assert!(
            spec.speed.is_finite() && spec.speed >= 0.0,
            "squad speed must be finite and non-negative"
        );
        assert!(
            self.squads.len() < MAX_ALIFE_SQUADS,
            "AlifeWorld::add_squad: squad count exceeds the limit of {MAX_ALIFE_SQUADS}"
        );
        assert!(
            spec.member_count <= MAX_ALIFE_AGENTS,
            "squad member_count {} exceeds the agent limit of {MAX_ALIFE_AGENTS}",
            spec.member_count
        );
        let id = self.squads.len() as SquadId;
        let first_member = self.next_member;
        let next_member = first_member
            .checked_add(spec.member_count)
            .expect("AlifeWorld::add_squad: member id space overflow");
        let total_agents = self
            .total_agents
            .checked_add(spec.member_count)
            .expect("AlifeWorld::add_squad: total agent sum overflow");
        assert!(
            total_agents <= MAX_ALIFE_AGENTS,
            "AlifeWorld::add_squad: total agents {total_agents} exceed the limit of {MAX_ALIFE_AGENTS}"
        );
        self.next_member = next_member;
        let members: Vec<MemberId> = (first_member..next_member).collect();
        // Plan 63/W4: a shortest path never has more than one entry per graph
        // vertex; clamp the configured reservation so a hand-set/huge
        // `path_capacity` cannot request an oversized buffer per squad.
        let path_capacity = if self.config.path_capacity == 0 {
            n
        } else {
            self.config.path_capacity.min(n)
        };
        let position = self
            .graph
            .vertex(spec.start_vertex)
            .map(|v| v.level_point)
            .unwrap_or([0.0; 3]);
        self.squads.push(Squad {
            id,
            faction: spec.faction,
            members,
            member_count: spec.member_count,
            speed: spec.speed,
            state: SquadState::Idle,
            terrain: None,
            target: None,
            path: Vec::with_capacity(path_capacity),
            path_index: 0,
            edge_progress: 0.0,
            online: false,
            position,
            vertex: spec.start_vertex,
            dwell_remaining: 0.0,
        });
        self.total_agents = total_agents;
        self.stats.squads_idle += 1;
        self.stats.squads_offline += 1;
        self.stats.agents_offline += spec.member_count;
        id
    }

    /// Exports the full mutable state of the world (configuration, terrains,
    /// squads, counters, RNG-less simulation memory) as a cloneable value.
    ///
    /// Derived / runtime-only settings are **not** part of the state:
    /// the terrain purpose overrides set with [`AlifeWorld::set_terrain_purpose`]
    /// (the board is rebuilt from the terrain names on import) and
    /// [`AlifeWorld::set_jobs_enabled`] (`jobs_enabled` is a host switch). They
    /// have to be re-applied by the caller after
    /// [`AlifeWorld::import_state`].
    pub fn export_state(&self) -> AlifeWorldState {
        AlifeWorldState {
            config: self.config.clone(),
            terrains: self.terrains.clone(),
            squads: self.squads.clone(),
            next_member: self.next_member,
            total_agents: self.total_agents,
            online_center: self.online_center,
            stats: self.stats.clone(),
        }
    }

    /// Replaces the mutable state of the world with `state` (see
    /// [`AlifeWorldState`]). The routing graph stays the one this world was
    /// built with; every vertex/terrain/squad reference is validated against
    /// it and against the state itself before anything is mutated.
    ///
    /// Derived host settings are not serialised (see
    /// [`AlifeWorld::export_state`]): the simulation board is rebuilt from the
    /// terrain names, so purpose overrides set via
    /// [`AlifeWorld::set_terrain_purpose`] are reset to the name-derived
    /// purpose, and `jobs_enabled` keeps its current value.
    pub fn import_state(&mut self, state: &AlifeWorldState) -> AlifeResult<()> {
        state.validate(&self.graph)?;
        let owned = AlifeWorldState {
            config: state.config.clone(),
            terrains: state.terrains.clone(),
            squads: state.squads.clone(),
            next_member: state.next_member,
            total_agents: state.total_agents,
            online_center: state.online_center,
            stats: state.stats.clone(),
        };
        self.apply_state(owned);
        Ok(())
    }

    /// Replaces the mutable state of the world with an owned `state` (see
    /// [`AlifeWorldState`]), moving its terrain and squad vectors instead of
    /// cloning them (plan 78/M2). The validation is exactly the one of
    /// [`AlifeWorld::import_state`], and a rejected state leaves the live
    /// world untouched (checked before anything is moved).
    pub fn import_state_owned(&mut self, state: AlifeWorldState) -> AlifeResult<()> {
        state.validate(&self.graph)?;
        self.apply_state(state);
        Ok(())
    }

    /// Applies an already validated state (owned) to the live world.
    fn apply_state(&mut self, state: AlifeWorldState) {
        self.config = state.config;
        self.terrains = state.terrains;
        self.squads = state.squads;
        self.next_member = state.next_member;
        self.total_agents = state.total_agents;
        self.online_center = state.online_center;
        self.stats = state.stats;
        // Wave 18C: the simulation board mirrors the restored terrains
        // (purpose is a pure function of the terrain name). The validator
        // guaranteed dense unique terrain ids `0..N`, so the checked dense
        // constructor appends every entry at the end in O(1) amortised
        // (plan 78/M2).
        self.board = SimBoard::from_dense(
            self.terrains
                .iter()
                .map(|t| SimBoardEntry {
                    terrain: t.id,
                    name: t.name.clone(),
                    purpose: TerrainPurpose::from_name(&t.name),
                    capacity: t.capacity,
                    synthetic: t.synthetic,
                })
                .collect(),
        );
        self.path_scratch.clear();
    }

    /// Set the online bubble radius in metres (`<= 0` disables switching).
    pub fn set_online_radius(&mut self, radius: f32) {
        self.config.online_radius = if radius.is_finite() && radius > 0.0 { radius } else { 0.0 };
    }

    /// Set the online bubble centre used by [`AlifeWorld::tick`].
    pub fn set_online_center(&mut self, center: [f32; 3]) {
        self.online_center = Some(center);
    }

    /// Simulation board: smart terrains of the world with their purpose (wave 18C).
    pub fn board(&self) -> &SimBoard {
        &self.board
    }

    /// Summary of the simulation board (terrains by purpose, capacity).
    pub fn board_stats(&self) -> SimBoardStats {
        self.board.stats()
    }

    /// Overrides the purpose of a registered terrain; `false` for an unknown id.
    ///
    /// Runtime override only: not serialised by [`AlifeWorld::export_state`]
    /// and reset to the name-derived purpose by [`AlifeWorld::import_state`].
    pub fn set_terrain_purpose(&mut self, id: TerrainId, purpose: TerrainPurpose) -> bool {
        self.board.set_purpose(id, purpose)
    }

    /// Whether derived squad jobs drive the dwell time at a terrain (wave 18C).
    ///
    /// Host switch, not part of [`AlifeWorldState`]: [`AlifeWorld::import_state`]
    /// leaves it unchanged.
    pub fn jobs_enabled(&self) -> bool {
        self.jobs_enabled
    }

    /// Enables / disables the derived squad jobs (off = legacy dynamics: every
    /// terrain is held for `AlifeConfig::dwell_time`).
    ///
    /// Host switch, not serialised by [`AlifeWorld::export_state`]; re-apply it
    /// after [`AlifeWorld::import_state`] when restoring a world built with the
    /// same setting.
    pub fn set_jobs_enabled(&mut self, enabled: bool) {
        self.jobs_enabled = enabled;
    }

    /// Derived job of squad `id` (wave 18C, see [`crate::board`]).
    ///
    /// `Idle` while the squad has neither a terrain nor a target; otherwise the
    /// job is a pure function of the destination terrain purpose and the
    /// `(squad, terrain)` ids, so it survives `export_state` / `import_state`
    /// without extra serialised fields.
    pub fn squad_job(&self, id: SquadId) -> SquadJob {
        let Some(squad) = self.squad(id) else {
            return SquadJob::Idle;
        };
        let Some(tid) = squad.target.or(squad.terrain) else {
            return SquadJob::Idle;
        };
        if squad.state == SquadState::Idle {
            return SquadJob::Idle;
        }
        job_for_terrain(self.board.purpose(tid), squad.id, tid)
    }

    /// Leader of squad `id`: its first member (`None` for an unknown squad).
    pub fn squad_leader(&self, id: SquadId) -> Option<MemberId> {
        self.squad(id).and_then(|s| s.members.first().copied())
    }

    /// Number of squads per derived job (index order of [`SquadJob::index`]).
    pub fn squad_job_counts(&self) -> [u32; SquadJob::COUNT] {
        let mut counts = [0u32; SquadJob::COUNT];
        for squad in &self.squads {
            let job = self.squad_job(squad.id);
            counts[job.index()] += 1;
        }
        counts
    }

    /// Update the `online` flags of all squads against `center` and the
    /// configured radius; returns the number of online squads.
    pub fn update_online(&mut self, center: [f32; 3]) -> u32 {
        let _z = zone!("alife/online");
        apply_online(
            &mut self.squads,
            center,
            self.config.online_radius,
            self.total_agents,
            &mut self.stats,
        )
    }

    /// Ids of the squads currently inside the online radius around `center`
    /// (side-effect free: uses the configured radius, not the `online` flag).
    pub fn online_entities(&self, center: [f32; 3]) -> Vec<SquadId> {
        let radius = self.config.online_radius;
        if radius <= 0.0 {
            return Vec::new();
        }
        let r2 = radius * radius;
        self.squads
            .iter()
            .filter(|s| {
                let dx = s.position[0] - center[0];
                let dy = s.position[1] - center[1];
                let dz = s.position[2] - center[2];
                dx * dx + dy * dy + dz * dz <= r2
            })
            .map(|s| s.id)
            .collect()
    }

    /// Advance the offline simulation by `dt` seconds.
    pub fn tick(&mut self, dt: f32) {
        let _z = zone!("alife/tick");
        let dt = if dt.is_finite() && dt > 0.0 { dt } else { 0.0 };

        let Self {
            graph,
            config,
            terrains,
            squads,
            scratch,
            path_scratch,
            total_agents,
            online_center,
            stats,
            board,
            jobs_enabled,
            ..
        } = self;
        stats.ticks += 1;
        let dwell_time = config.dwell_time;
        let idle_retry = config.idle_retry_time;

        for squad in squads.iter_mut() {
            match squad.state {
                SquadState::Occupying => {
                    squad.dwell_remaining -= dt;
                    if squad.dwell_remaining <= 0.0 {
                        depart(squad, terrains, stats);
                    }
                }
                SquadState::Idle => {
                    squad.dwell_remaining -= dt;
                    if squad.dwell_remaining <= 0.0 {
                        stats.target_searches += 1;
                        let selected = {
                            let _zs = zone!("alife/select");
                            select_target(
                                graph,
                                terrains,
                                squad.vertex,
                                squad.member_count,
                                scratch,
                                path_scratch,
                            )
                        };
                        match selected {
                            Some(tid) => {
                                terrains[tid as usize].reserved += squad.member_count;
                                squad.target = Some(tid);
                                squad.path.clear();
                                squad.path.extend_from_slice(path_scratch);
                                squad.path_index = 0;
                                squad.edge_progress = 0.0;
                                squad.state = SquadState::Moving;
                                squad.dwell_remaining = 0.0;
                                stats.movements_started += 1;
                            }
                            None => {
                                squad.dwell_remaining = idle_retry;
                                stats.target_failures += 1;
                            }
                        }
                    }
                }
                SquadState::Moving => {
                    advance(
                        graph,
                        terrains,
                        board,
                        *jobs_enabled,
                        squad,
                        dt,
                        dwell_time,
                        stats,
                    );
                }
            }
        }

        // Refresh the online flags at the end of the tick so they match the
        // positions of the squads after movement.
        if config.online_radius > 0.0 {
            if let Some(center) = *online_center {
                let _z = zone!("alife/online");
                apply_online(squads, center, config.online_radius, *total_agents, stats);
            }
        }

        // Gauges of the tick outcome.
        let mut idle = 0u32;
        let mut moving = 0u32;
        let mut occupying = 0u32;
        let mut online = 0u32;
        let mut agents_online = 0u32;
        for s in squads.iter() {
            match s.state {
                SquadState::Idle => idle += 1,
                SquadState::Moving => moving += 1,
                SquadState::Occupying => occupying += 1,
            }
            if s.online {
                online += 1;
                agents_online += s.member_count;
            }
        }
        stats.squads_idle = idle;
        stats.squads_moving = moving;
        stats.squads_occupying = occupying;
        stats.squads_online = online;
        stats.squads_offline = squads.len() as u32 - online;
        stats.agents_online = agents_online;
        stats.agents_offline = *total_agents - agents_online;
    }
}

/// Update the online flags of `squads` against `center` and `radius`,
/// accumulating counters into `stats`. Returns the number of online squads.
fn apply_online(
    squads: &mut [Squad],
    center: [f32; 3],
    radius: f32,
    total_agents: u32,
    stats: &mut AlifeStats,
) -> u32 {
    let r2 = radius.max(0.0) * radius.max(0.0);
    let mut online = 0u32;
    let mut agents_online = 0u32;
    let mut switches = 0u64;
    for squad in squads.iter_mut() {
        let dx = squad.position[0] - center[0];
        let dy = squad.position[1] - center[1];
        let dz = squad.position[2] - center[2];
        let within = radius > 0.0 && dx * dx + dy * dy + dz * dz <= r2;
        if within != squad.online {
            squad.online = within;
            switches += 1;
        }
        if within {
            online += 1;
            agents_online += squad.member_count;
        }
    }
    stats.online_updates += 1;
    stats.online_switches += switches;
    stats.squads_online = online;
    stats.squads_offline = squads.len() as u32 - online;
    stats.agents_online = agents_online;
    stats.agents_offline = total_agents - agents_online;
    online
}

/// Pick the best free terrain for a squad at `from` and fill `path_out`
/// with the shortest route (first vertex = `from`, last = terrain vertex).
fn select_target(
    graph: &GameGraph,
    terrains: &[SmartTerrain],
    from: VertexId,
    members: u32,
    scratch: &mut PathScratch,
    path_out: &mut Vec<VertexId>,
) -> Option<TerrainId> {
    let n = graph.vertex_count();
    if n == 0 || from as usize >= n {
        return None;
    }
    graph.dijkstra(from, scratch);
    let mut best: Option<(f32, TerrainId)> = None;
    for t in terrains {
        if t.vertex as usize >= n || t.free_capacity() < members {
            continue;
        }
        let d = scratch.dist(t.vertex);
        if !d.is_finite() {
            continue;
        }
        match best {
            None => best = Some((d, t.id)),
            Some((bd, bid)) => {
                if d < bd || (d == bd && t.id < bid) {
                    best = Some((d, t.id));
                }
            }
        }
    }
    let (_, tid) = best?;
    let target_vertex = terrains[tid as usize].vertex;
    graph.path_from_scratch(from, target_vertex, scratch, path_out)?;
    Some(tid)
}

/// Advance a moving squad by `speed * dt` metres along its route.
fn advance(
    graph: &GameGraph,
    terrains: &mut [SmartTerrain],
    board: &SimBoard,
    jobs_enabled: bool,
    squad: &mut Squad,
    dt: f32,
    dwell_time: f32,
    stats: &mut AlifeStats,
) {
    let mut budget = squad.speed * dt;
    loop {
        let len = squad.path.len();
        if len == 0 || squad.path_index + 1 >= len {
            arrive(terrains, board, jobs_enabled, squad, dwell_time, stats);
            return;
        }
        let u = squad.path[squad.path_index];
        let v = squad.path[squad.path_index + 1];
        let Some(edge_len) = graph.edge_distance(u, v) else {
            cancel_move(terrains, squad, stats);
            return;
        };
        let remaining = (edge_len - squad.edge_progress).max(0.0);
        if budget < remaining {
            squad.edge_progress += budget;
            let frac = if edge_len > 0.0 {
                (squad.edge_progress / edge_len).clamp(0.0, 1.0)
            } else {
                1.0
            };
            if let (Some(pu), Some(pv)) = (graph.vertex(u), graph.vertex(v)) {
                // Local coordinate systems are unrelated. Stay at the exit
                // until the duration of this edge has elapsed.
                if pu.level_id != pv.level_id {
                    squad.position = pu.level_point;
                    return;
                }
                squad.position = [
                    pu.level_point[0] + (pv.level_point[0] - pu.level_point[0]) * frac,
                    pu.level_point[1] + (pv.level_point[1] - pu.level_point[1]) * frac,
                    pu.level_point[2] + (pv.level_point[2] - pu.level_point[2]) * frac,
                ];
            }
            return;
        }
        budget -= remaining;
        squad.path_index += 1;
        squad.edge_progress = 0.0;
        squad.vertex = v;
        if let Some(pv) = graph.vertex(v) {
            squad.position = pv.level_point;
        }
        if squad.path_index + 1 >= len {
            arrive(terrains, board, jobs_enabled, squad, dwell_time, stats);
            return;
        }
    }
}

/// Enter the target terrain (or fall back to idle when there is none).
fn arrive(
    terrains: &mut [SmartTerrain],
    board: &SimBoard,
    jobs_enabled: bool,
    squad: &mut Squad,
    dwell_time: f32,
    stats: &mut AlifeStats,
) {
    let Some(tid) = squad.target.take() else {
        squad.state = SquadState::Idle;
        squad.dwell_remaining = 0.0;
        squad.path.clear();
        squad.path_index = 0;
        squad.edge_progress = 0.0;
        return;
    };
    // Wave 18C: the derived squad job sets how long the squad holds the terrain
    // (Guard 1x, Patrol 0.25x, Sleep 2x, Trade 1.5x of `dwell_time`). The
    // resulting timer is part of the serialised `Squad` state, so snapshots keep
    // the job-dependent dwell.
    let dwell = if jobs_enabled {
        let job = job_for_terrain(board.purpose(tid), squad.id, tid);
        dwell_time * job.dwell_factor()
    } else {
        dwell_time
    };
    let terrain = &mut terrains[tid as usize];
    terrain.reserved = terrain.reserved.saturating_sub(squad.member_count);
    terrain.occupants += squad.member_count;
    terrain.squads.push(squad.id);
    squad.terrain = Some(tid);
    squad.state = SquadState::Occupying;
    squad.dwell_remaining = dwell;
    squad.position = terrain.position;
    squad.vertex = terrain.vertex;
    squad.path.clear();
    squad.path_index = 0;
    squad.edge_progress = 0.0;
    stats.occupations += 1;
}

/// Leave the occupied terrain after the dwell timer expired.
fn depart(squad: &mut Squad, terrains: &mut [SmartTerrain], stats: &mut AlifeStats) {
    if let Some(tid) = squad.terrain.take() {
        let terrain = &mut terrains[tid as usize];
        terrain.occupants = terrain.occupants.saturating_sub(squad.member_count);
        if let Some(pos) = terrain.squads.iter().position(|&id| id == squad.id) {
            terrain.squads.remove(pos);
        }
    }
    squad.state = SquadState::Idle;
    squad.dwell_remaining = 0.0;
    stats.departures += 1;
}

/// Drop the reservation of a move that cannot continue (edge missing).
fn cancel_move(terrains: &mut [SmartTerrain], squad: &mut Squad, stats: &mut AlifeStats) {
    if let Some(tid) = squad.target.take() {
        let terrain = &mut terrains[tid as usize];
        terrain.reserved = terrain.reserved.saturating_sub(squad.member_count);
    }
    squad.state = SquadState::Idle;
    squad.dwell_remaining = 0.0;
    squad.path.clear();
    squad.path_index = 0;
    squad.edge_progress = 0.0;
    stats.unreachable_targets += 1;
}
