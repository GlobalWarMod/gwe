//! Bridge between the offline ALife world (`gwe-alife`) and the online
//! `WorldSim` (wave 6, task 2).
//!
//! Mirrors the build procedure of `gwe-alife`'s `alife_bench`:
//!
//! * [`LevelDataset::load`] reads `level.spawn`, `level.game`, the smart terrain
//!   configs, the game graph from `all.spawn` (chunk 4) and the squad templates;
//! * the real smart terrains of the level are mapped onto the routing graph by
//!   nearest vertex;
//! * synthetic squads (4..=8 members, factions from `squad_descr.ltx`) are
//!   generated from a fixed xorshift seed and additional synthetic terrains are
//!   added when the real terrains cannot hold the requested squads;
//! * the online bubble is enabled (`online_radius` = [`ONLINE_RADIUS_M`]) so
//!   that [`AlifeBridge::step`] tags squads as online/offline against the
//!   centre supplied by the online simulation (the centroid of the WorldSim
//!   agents).
//!
//! The bridge owns only the offline world and its bookkeeping; mapping online
//! squads onto simulation agents (squad labels + movement orders) lives in
//! `gwe_headless::sim::WorldSim` because it mutates the ECS/GOAP state.

use std::time::Instant;

use gwe_alife::{
    AlifeConfig, AlifeWorld, GraphSource, LevelDataset, SimBoardStats, SquadId, SquadJob, SquadSpec,
    SquadState, TerrainSpec, DEFAULT_MAX_POPULATION, MAX_ALIFE_AGENTS, MAX_ALIFE_SQUADS,
    MAX_ALIFE_TERRAINS,
};
use gwe_assets::AssetRoot;

use crate::lua_bridge::AlifeLuaView;

/// Fixed xorshift seed of the synthetic squads (same default as `alife_bench`).
pub const ALIFE_SEED: u64 = 0x9E37_79B9_7F4A_7C15;
/// Online bubble radius in metres (same default as `alife_bench`).
pub const ONLINE_RADIUS_M: f32 = 120.0;
/// Default squad speed in metres per second.
const SQUAD_SPEED: f32 = 4.0;
/// Synthetic terrain capacity used when the real terrains are too small.
const SYNTH_CAPACITY: u32 = 12;

/// Largest number of agents the `squads` synthetic squads (`4 + i % 5`
/// members each) can contain: checked upper bound computed before any
/// reservation (plan 63/W4).
fn synthetic_agent_upper_bound(squads: usize) -> u64 {
    let s = squads as u64;
    let full = s / 5;
    let rem = s % 5;
    // One full cycle of five squads: 4 + 5 + 6 + 7 + 8 = 30 members.
    let tail: u64 = (0..rem).map(|i| 4 + i as u64).sum();
    full.saturating_mul(30).saturating_add(tail)
}

/// Validates a requested synthetic squad count before any generation or
/// reservation (plan 63/W4): big CLI input is refused explicitly.
fn validate_squad_request(squads: usize) -> Result<(), String> {
    if squads > MAX_ALIFE_SQUADS {
        return Err(format!(
            "alife squads {squads} exceeds the limit of {MAX_ALIFE_SQUADS}"
        ));
    }
    let max_agents = synthetic_agent_upper_bound(squads);
    if max_agents > u64::from(MAX_ALIFE_AGENTS) {
        return Err(format!(
            "alife squads {squads} needs up to {max_agents} agents, above the limit of {MAX_ALIFE_AGENTS}"
        ));
    }
    Ok(())
}

/// Synthetic terrains of [`SYNTH_CAPACITY`] needed for a capacity `deficit`
/// (`None` on overflow of the needed count).
fn synthetic_terrain_count(deficit: u64) -> Option<usize> {
    let step = u64::from(SYNTH_CAPACITY);
    let count = deficit.checked_add(step - 1)? / step;
    usize::try_from(count).ok()
}

/// Upper bound of the total per-squad route reservation of one session
/// (`4 bytes × squads × graph vertices`, plan 63/W4): bounded before the
/// synthetic squads and their path buffers are generated.
const MAX_PATH_RESERVE_BYTES: u64 = 64 * 1024 * 1024;

/// Checked route reservation in bytes of `squads` squads on a
/// `vertices`-vertex routing graph (plan 63/W4).
fn path_reserve_bytes(squads: usize, vertices: usize) -> Option<u64> {
    (squads as u64)
        .checked_mul(vertices as u64)?
        .checked_mul(4)
}

/// Checked `u64` sum of the logical capacities of `specs` (plan 63/W4:
/// logical `max_population` values never size a physical reservation).
fn capacity_sum(specs: &[TerrainSpec]) -> Option<u64> {
    specs
        .iter()
        .try_fold(0u64, |acc, t| acc.checked_add(u64::from(t.capacity)))
}

/// One online squad exported from the offline world to the online simulation.
#[derive(Clone, Copy, Debug)]
pub struct OnlineSquad {
    /// Squad id in the ALife world.
    pub id: SquadId,
    /// Number of members (4..=8).
    pub members: u32,
    /// Current world position of the squad.
    pub position: [f32; 3],
    /// Whether the squad currently occupies a smart terrain.
    pub occupying: bool,
}

/// Build report of [`AlifeBridge::build`].
#[derive(Clone, Debug, Default)]
pub struct AlifeBuild {
    /// Wall time of `LevelDataset::load` (ms).
    pub load_ms: f64,
    /// Wall time of the `AlifeWorld` construction (ms).
    pub build_ms: f64,
    /// Routing graph vertices.
    pub graph_vertices: usize,
    /// Routing graph edges.
    pub graph_edges: usize,
    /// Routing graph origin: `true` for the real sub-graph of the game graph,
    /// `false` for the synthetic local kNN graph.
    pub real_graph: bool,
    /// Smart terrains configured in the ALife world.
    pub terrains: usize,
    /// Terrains taken from the level data.
    pub real_terrains: usize,
    /// Synthetic terrains added to fit the requested squads.
    pub synthetic_terrains: usize,
    /// Total terrain capacity (agents).
    pub capacity: u32,
    /// Requested synthetic squads.
    pub squads: usize,
    /// Total squad members.
    pub agents: u32,
    /// Smart terrain board summary (terrains by purpose, capacity).
    pub board: SimBoardStats,
}

/// Offline ALife world plus the counters of the unified tick.
pub struct AlifeBridge {
    /// The offline simulation (`gwe-alife`).
    pub world: AlifeWorld,
    /// One-off build measurements.
    pub build: AlifeBuild,
    /// Number of ALife steps performed by the unified tick.
    pub steps: u64,
    /// Total wall time of the ALife steps (ms).
    pub step_ms_sum: f64,
    /// Longest single ALife step (ms).
    pub step_ms_max: f64,
    /// Online squads seen at the last step.
    pub online_squads_last: u32,
    /// Online agents at the last step.
    pub online_agents_last: u32,
    /// Orders issued to online agents by the last/accumulated steps.
    pub orders_issued: u64,
    /// Agents tagged with a squad id (last step; unique live agents, plan 58 A1).
    /// Plan 65 B1 invariant: equals the number of active direct member
    /// bindings and `sum(squad_bound)` after every binding step and restore.
    pub bound_agents: u32,
    /// Online squad members that could not be bound to a live agent last step (A1).
    pub member_deficit: u32,
    /// Accumulated member deficits over the run (A1).
    pub member_deficit_total: u64,
    /// Bound live members per squad at the last step/restore (index = squad
    /// id, A1; plan 65 B1: its sum equals [`Self::bound_agents`]).
    pub squad_bound: Vec<u32>,
    /// Order attempts per squad over the run (index = squad id, A2).
    pub squad_attempts: Vec<u64>,
    /// Applied orders per squad over the run (index = squad id, A2).
    pub squad_orders: Vec<u64>,
    /// Orders handed to a substitute leader after the leader died/changed (A1).
    pub leader_substitutes: u64,
    /// Members whose previous binding was lost (death/removal/respawn, A1).
    pub bindings_lost: u64,
    /// Separate attempt / projection / application quotas used by the last
    /// ALife step (plan 58 A2).
    pub step_attempts: u32,
    pub step_projections: u32,
    pub step_applied: u32,
    /// Online squads that produced no order (no nav node in range / cap).
    pub orders_skipped: u64,
    /// Offline squad-step moves (squads that changed position while offline).
    pub offline_moves: u64,
    /// Squad arrivals at a smart terrain (transition into `Occupying`).
    pub arrivals: u64,
    /// Derived job changes seen between steps (wave 18C).
    pub jobs_changed: u64,
    /// Squads that entered the online bubble (offline -> online flips).
    pub online_entered: u64,
    /// Squads that left the online bubble (online -> offline flips).
    pub online_left: u64,
    /// Squads per derived job at the last step (`[idle, guard, patrol, sleep, trade]`).
    pub jobs_last: [u32; SquadJob::COUNT],
    /// Previous-step per-squad markers (reused buffers, index = squad id):
    /// state tag (`0` idle, `1` moving, `2` occupying), job index, online flag
    /// and position.
    prev_state: Vec<u8>,
    prev_job: Vec<u8>,
    prev_online: Vec<u8>,
    prev_pos: Vec<[f32; 3]>,
}

/// Deterministic xorshift64 (independent of the standard hasher).
struct Rng(u64);

impl Rng {
    fn next_u64(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.0 = x;
        x
    }
}

impl AlifeBridge {
    /// Loads the level dataset and builds an [`AlifeWorld`] with `squads`
    /// synthetic squads (same layout as `alife_bench`).
    pub fn build(assets: &AssetRoot, level: &str, squads: usize) -> Result<Self, String> {
        // Plan 63/W4: refuse an oversized synthetic squad count before any
        // data load, generation or reservation.
        validate_squad_request(squads)?;
        let t = Instant::now();
        let dataset = LevelDataset::load(assets, level)
            .map_err(|e| format!("alife dataset '{level}': {e}"))?;
        let load_ms = t.elapsed().as_secs_f64() * 1e3;
        let t = Instant::now();

        let level_id = dataset.routing_level_id();
        let real_graph = matches!(dataset.graph_source, GraphSource::GlobalLevel { .. });
        let n_vertices = dataset.graph.vertex_count();
        if n_vertices == 0 {
            return Err(format!("alife routing graph of '{level}' has no vertices"));
        }
        // Plan 63/W4: bound the session route reservation before creating the
        // synthetic squads (`4 × squads × vertices` bytes).
        let path_reserve = path_reserve_bytes(squads, n_vertices)
            .ok_or_else(|| "alife squad route reservation overflows u64".to_string())?;
        if path_reserve > MAX_PATH_RESERVE_BYTES {
            return Err(format!(
                "alife squads {squads} on {n_vertices} graph vertices would reserve {path_reserve} bytes of routes, the limit is {MAX_PATH_RESERVE_BYTES}"
            ));
        }

        // Real smart terrains mapped onto the routing graph by nearest vertex.
        let mut terrain_specs: Vec<TerrainSpec> = Vec::new();
        for def in &dataset.smart_terrains {
            let Some(pos) = def.position else {
                continue;
            };
            let Some(vertex) = dataset.graph.nearest_vertex(pos, level_id) else {
                continue;
            };
            terrain_specs.push(TerrainSpec {
                name: def.name.clone(),
                position: pos,
                vertex,
                capacity: def.capacity(DEFAULT_MAX_POPULATION),
                synthetic: false,
            });
        }
        let real_terrains = terrain_specs.len();
        if real_terrains > MAX_ALIFE_TERRAINS {
            return Err(format!(
                "alife smart terrains {real_terrains} exceed the limit of {MAX_ALIFE_TERRAINS}"
            ));
        }
        // Plan 63/W4: logical capacities are summed in u64 with a checked add;
        // a huge `max_population` is a logical number, never a physical size.
        let real_capacity = capacity_sum(&terrain_specs).ok_or_else(|| {
            "alife smart terrain capacity sum overflows u64".to_string()
        })?;

        // Synthetic squads: 4..=8 members, factions from the real templates.
        let mut rng = Rng(ALIFE_SEED | 1);
        let factions: Vec<String> = if dataset.squad_defs.factions.is_empty() {
            vec!["stalker".to_string()]
        } else {
            dataset.squad_defs.factions.clone()
        };
        let mut squad_specs: Vec<SquadSpec> = Vec::with_capacity(squads);
        let mut total_agents = 0u64;
        for i in 0..squads {
            let member_count = 4 + (i as u32 % 5);
            let start_vertex = ((rng.next_u64() % n_vertices as u64) as u32).min(n_vertices as u32 - 1);
            let faction = factions[(i * 13 + 3) % factions.len()].clone();
            total_agents = total_agents
                .checked_add(u64::from(member_count))
                .ok_or_else(|| "alife synthetic agent sum overflows u64".to_string())?;
            if total_agents > u64::from(MAX_ALIFE_AGENTS) {
                return Err(format!(
                    "alife squads {squads} exceed the agent limit of {MAX_ALIFE_AGENTS}"
                ));
            }
            squad_specs.push(SquadSpec {
                faction,
                member_count,
                start_vertex,
                speed: SQUAD_SPEED,
            });
        }

        // Synthetic terrains when the real terrains cannot hold the squads
        // (target total capacity ~ 1.2x the agent count).
        let needed_capacity = total_agents
            .checked_add(total_agents / 5)
            .ok_or_else(|| "alife required capacity overflows u64".to_string())?;
        let mut synthetic_terrains = 0usize;
        if needed_capacity > real_capacity {
            let deficit = needed_capacity - real_capacity;
            let count = synthetic_terrain_count(deficit)
                .ok_or_else(|| format!("alife capacity deficit {deficit} needs too many terrains"))?;
            if count > MAX_ALIFE_TERRAINS.saturating_sub(terrain_specs.len()) {
                return Err(format!(
                    "alife synthetic terrains {count} exceed the terrain limit of {MAX_ALIFE_TERRAINS}"
                ));
            }
            for i in 0..count {
                let vertex = ((i * 37 + 11) % n_vertices) as u32;
                let position = dataset
                    .graph
                    .vertex(vertex)
                    .map(|v| v.level_point)
                    .unwrap_or([0.0; 3]);
                terrain_specs.push(TerrainSpec {
                    name: format!("synth_{i:03}"),
                    position,
                    vertex,
                    capacity: SYNTH_CAPACITY,
                    synthetic: true,
                });
                synthetic_terrains += 1;
            }
        }

        let terrains = terrain_specs.len();
        let total_capacity = capacity_sum(&terrain_specs).ok_or_else(|| {
            "alife smart terrain capacity sum overflows u64".to_string()
        })?;
        // Reported only; the world stores each terrain's own u32 capacity.
        let capacity: u32 = u32::try_from(total_capacity).unwrap_or(u32::MAX);
        let graph_vertices = n_vertices;
        let graph_edges = dataset.graph.edge_count();

        let mut config = AlifeConfig::default();
        config.idle_retry_time = 2.0;
        config.default_speed = SQUAD_SPEED;
        config.online_radius = ONLINE_RADIUS_M;
        config.path_capacity = n_vertices;
        let mut world = AlifeWorld::new(dataset.graph, config);
        for spec in terrain_specs {
            world.add_terrain(spec);
        }
        for spec in squad_specs {
            world.add_squad(spec);
        }
        let agents = world.total_agents();
        // Wave 18C: derived squad jobs (Guard/Patrol/Sleep/Trade) drive the
        // offline dwell time; the simulation board mirrors the terrains.
        world.set_jobs_enabled(true);
        let board = world.board_stats();
        let jobs_last = world.squad_job_counts();
        let build_ms = t.elapsed().as_secs_f64() * 1e3;

        Ok(Self {
            world,
            build: AlifeBuild {
                load_ms,
                build_ms,
                graph_vertices,
                graph_edges,
                real_graph,
                terrains,
                real_terrains,
                synthetic_terrains,
                capacity,
                squads,
                agents,
                board,
            },
            steps: 0,
            step_ms_sum: 0.0,
            step_ms_max: 0.0,
            online_squads_last: 0,
            online_agents_last: 0,
            orders_issued: 0,
            bound_agents: 0,
            member_deficit: 0,
            member_deficit_total: 0,
            squad_bound: Vec::new(),
            squad_attempts: Vec::new(),
            squad_orders: Vec::new(),
            leader_substitutes: 0,
            bindings_lost: 0,
            step_attempts: 0,
            step_projections: 0,
            step_applied: 0,
            orders_skipped: 0,
            offline_moves: 0,
            arrivals: 0,
            jobs_changed: 0,
            online_entered: 0,
            online_left: 0,
            jobs_last,
            prev_state: Vec::new(),
            prev_job: Vec::new(),
            prev_online: Vec::new(),
            prev_pos: Vec::new(),
        })
    }

    /// Advances the offline world by `dt` seconds with the online bubble
    /// centred at `center` (the last step also refreshes the online flags).
    pub fn step(&mut self, center: [f32; 3], dt: f32) {
        let _z = gwe_profiler::zone!("alife/step");
        self.world.set_online_center(center);
        let t = Instant::now();
        self.world.tick(dt);
        let ms = t.elapsed().as_secs_f64() * 1e3;
        self.steps += 1;
        self.step_ms_sum += ms;
        self.step_ms_max = self.step_ms_max.max(ms);
        let stats = self.world.stats();
        self.online_squads_last = stats.squads_online;
        self.online_agents_last = stats.agents_online;
        self.measure_after_step();
    }

    /// Collects the squads currently inside the online bubble.
    pub fn online_squads(&self, out: &mut Vec<OnlineSquad>) {
        out.clear();
        for squad in self.world.squads() {
            if squad.online {
                out.push(OnlineSquad {
                    id: squad.id,
                    members: squad.member_count,
                    position: squad.position,
                    occupying: squad.state == gwe_alife::SquadState::Occupying,
                });
            }
        }
    }

    /// Average wall time of one ALife step (ms).
    pub fn avg_step_ms(&self) -> f64 {
        if self.steps == 0 {
            0.0
        } else {
            self.step_ms_sum / self.steps as f64
        }
    }

    /// Plan 58 A1/A2: clears the bridge-local review counters (member deficit,
    /// per-squad attempts/orders, leader substitutes). They are diagnostic and
    /// not part of the serialized simulation state.
    pub fn reset_review_counters(&mut self) {
        self.member_deficit = 0;
        self.member_deficit_total = 0;
        self.squad_bound.clear();
        self.squad_attempts.clear();
        self.squad_orders.clear();
        self.leader_substitutes = 0;
        self.bindings_lost = 0;
        self.step_attempts = 0;
        self.step_projections = 0;
        self.step_applied = 0;
    }

    /// Clears the previous-step comparison markers. Called when the world is
    /// replaced by a restored snapshot (`WorldSim::load_snapshot`) so the first
    /// [`Self::step`] of the restored world does not report deltas against the
    /// pre-restore squads (spurious `arrivals` / `offline_moves` /
    /// `jobs_changed` / `online_entered` / `online_left`).
    pub fn reset_step_markers(&mut self) {
        self.prev_state.clear();
        self.prev_job.clear();
        self.prev_online.clear();
        self.prev_pos.clear();
    }

    /// Updates the wave-18C counters and gauges from the current squad states
    /// by comparing them with the previous step's markers (buffers reused; no
    /// per-step allocations once the squad count is stable).
    fn measure_after_step(&mut self) {
        let n = self.world.squads().len();
        if self.prev_state.len() != n {
            self.prev_state.resize(n, 0xFF);
            self.prev_job.resize(n, 0xFF);
            self.prev_online.resize(n, 0xFF);
            self.prev_pos.resize(n, [f32::NAN; 3]);
        }
        let mut jobs = [0u32; SquadJob::COUNT];
        let mut moves = 0u64;
        let mut arrived = 0u64;
        let mut job_changes = 0u64;
        let mut entered = 0u64;
        let mut left = 0u64;
        for (i, squad) in self.world.squads().iter().enumerate() {
            let state_tag = match squad.state {
                SquadState::Idle => 0u8,
                SquadState::Moving => 1,
                SquadState::Occupying => 2,
            };
            let job = self.world.squad_job(squad.id);
            jobs[job.index()] += 1;
            let prev_state = self.prev_state[i];
            let prev_job = self.prev_job[i];
            let prev_online = self.prev_online[i];
            let prev_pos = self.prev_pos[i];
            if state_tag == 2 && prev_state == 1 {
                arrived += 1;
            }
            if prev_job != 0xFF && prev_job != job.index() as u8 {
                job_changes += 1;
            }
            if prev_online != 0xFF {
                let was_online = prev_online != 0;
                if !was_online && squad.online {
                    entered += 1;
                } else if was_online && !squad.online {
                    left += 1;
                }
                if !squad.online && prev_pos[0].is_finite() && prev_pos != squad.position {
                    moves += 1;
                }
            }
            self.prev_state[i] = state_tag;
            self.prev_job[i] = job.index() as u8;
            self.prev_online[i] = squad.online as u8;
            self.prev_pos[i] = squad.position;
        }
        self.jobs_last = jobs;
        self.offline_moves += moves;
        self.arrivals += arrived;
        self.jobs_changed += job_changes;
        self.online_entered += entered;
        self.online_left += left;
    }

    /// Snapshot of the offline world published to Lua (`gwe.alife.*`).
    pub fn lua_view(&self) -> AlifeLuaView {
        let s = self.world.stats();
        let b = self.world.board_stats();
        AlifeLuaView {
            squads: self.world.squads().len() as u32,
            online: s.squads_online,
            offline: s.squads_offline,
            agents_online: s.agents_online,
            agents_offline: s.agents_offline,
            terrains: b.terrains as u32,
            terrains_real: b.terrains.saturating_sub(b.synthetic) as u32,
            terrains_synthetic: b.synthetic as u32,
            purpose_trade: b.trade as u32,
            purpose_rest: b.rest as u32,
            purpose_outpost: b.outpost as u32,
            purpose_generic: b.generic as u32,
            jobs: self.world.squad_job_counts(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn terrain(capacity: u32) -> TerrainSpec {
        TerrainSpec {
            name: "t".to_owned(),
            position: [0.0; 3],
            vertex: 0,
            capacity,
            synthetic: false,
        }
    }

    #[test]
    fn w4_synthetic_squad_request_is_bounded_and_big_cli_rejected() {
        // One cycle of five squads has 4+5+6+7+8 = 30 agents.
        assert_eq!(synthetic_agent_upper_bound(0), 0);
        assert_eq!(synthetic_agent_upper_bound(1), 4);
        assert_eq!(synthetic_agent_upper_bound(5), 30);
        assert_eq!(synthetic_agent_upper_bound(6), 34);
        // Huge arithmetic saturates instead of wrapping.
        assert!(synthetic_agent_upper_bound(usize::MAX) > u64::from(MAX_ALIFE_AGENTS));
        // Big CLI input is refused before any load/generation.
        assert!(validate_squad_request(0).is_ok());
        assert!(validate_squad_request(8).is_ok());
        assert!(validate_squad_request(200).is_ok());
        let err = validate_squad_request(usize::MAX).unwrap_err();
        assert!(err.contains("exceeds") || err.contains("above"), "{err}");
        assert!(validate_squad_request(MAX_ALIFE_SQUADS + 1).is_err());
        // Within the squad limit but above the agent limit is also refused.
        assert!(validate_squad_request(MAX_ALIFE_SQUADS).is_err());
        // The largest valid request fits comfortably.
        assert!(validate_squad_request(166_666).is_ok());
    }

    #[test]
    fn w4_capacity_sums_and_synthetic_count_are_checked_u64() {
        // Logical capacity sum never wraps u32 and never allocates: two huge
        // smart terrains sum in u64.
        let huge = [terrain(u32::MAX), terrain(u32::MAX)];
        assert_eq!(
            capacity_sum(&huge),
            Some(2 * u64::from(u32::MAX)),
            "logical capacity summed in u64"
        );
        assert_eq!(capacity_sum(&[]), Some(0));
        // Synthetic terrain count is ceil(deficit / 12) with a checked add.
        assert_eq!(synthetic_terrain_count(0), Some(0));
        assert_eq!(synthetic_terrain_count(1), Some(1));
        assert_eq!(synthetic_terrain_count(12), Some(1));
        assert_eq!(synthetic_terrain_count(13), Some(2));
        assert_eq!(synthetic_terrain_count(u64::MAX), None, "overflow refused");
        // Huge logical capacity needs no synthetic terrain when it covers the
        // needed capacity (the real bridge compares u64 sums).
        let needed = 1_000_000u64 + 1_000_000 / 5;
        assert!(capacity_sum(&[terrain(u32::MAX)]).unwrap() > needed);
        // Session route reservations are checked before generation.
        assert_eq!(path_reserve_bytes(200, 5999), Some(200 * 5999 * 4));
        assert!(path_reserve_bytes(200, 5999).unwrap() <= MAX_PATH_RESERVE_BYTES);
        assert!(path_reserve_bytes(166_666, 5999).unwrap() > MAX_PATH_RESERVE_BYTES);
        assert_eq!(path_reserve_bytes(usize::MAX, 6000), None);
    }

    #[test]
    fn w4_bridge_construction_uses_lazy_terrain_squad_lists() {
        // The bridge's own world construction reserves nothing for a huge
        // logical capacity: adding a terrain with u32::MAX capacity keeps the
        // occupying-squad list empty (0 bytes reserved) and two squads still
        // tick normally.
        let graph = gwe_alife::GameGraph::from_edges(
            0,
            "test",
            &[[0.0, 0.0, 0.0], [10.0, 0.0, 0.0], [20.0, 0.0, 0.0], [30.0, 0.0, 0.0]],
            &[(0, 1, 10.0), (1, 2, 10.0), (2, 3, 10.0), (3, 0, 10.0)],
        )
        .expect("test graph");
        let mut world = AlifeWorld::new(graph, AlifeConfig::default());
        let tid = world.add_terrain(TerrainSpec {
            name: "huge".to_owned(),
            position: [0.0; 3],
            vertex: 0,
            capacity: u32::MAX,
            synthetic: false,
        });
        let t = world.terrain(tid).expect("terrain");
        assert_eq!(t.capacity, u32::MAX);
        assert_eq!(t.squads.capacity(), 0, "no reserve from logical capacity");
        world.add_squad(SquadSpec {
            faction: "stalker".to_owned(),
            member_count: 4,
            start_vertex: 0,
            speed: 4.0,
        });
        world.add_squad(SquadSpec {
            faction: "bandit".to_owned(),
            member_count: 4,
            start_vertex: 2,
            speed: 4.0,
        });
        for _ in 0..600 {
            world.tick(1.0 / 30.0);
        }
        let t = world.terrain(tid).expect("terrain");
        assert!(
            t.squads.capacity() <= 4,
            "grew lazily to the occupying squads only (capacity {})",
            t.squads.capacity()
        );
        assert!(t.occupants <= t.capacity);
    }
}
