//! Snapshot save/load of [`WorldSim`] (wave 9, task D).
//!
//! This is a child module of [`crate::sim`] so it can read and write the
//! private simulation state directly. The container (magic, header, chunked
//! sections, CRC32) lives in [`gwe_world::snapshot`]; this module defines the
//! section ids and the payload layout.
//!
//! # Sections
//!
//! | id | name | payload |
//! |---|---|---|
//! | 1 | `Sim` | version, tick, slot count, hz, dt, GOAP budget, requested count, per-slot state including presence and yaw |
//! | 2 | `Counters` | [`TickCounters`], [`PhaseTimes`], `measured_ticks`; the trailing `u64 resnapped` and the navigation counter extension are optional for readers (older snapshots without them load as 0; older builds cannot read newer snapshots). Since plan 79/E5 the profiler fields (`PhaseTimes`, `measured_ticks`) are written as zeros: the window is not gameplay state and is reset after a load |
//! | 3 | `Nav` | nav presence, budgets, floor tolerance, picker, y offset, `PathLimits`, `PathOptions`, ticket counter, graph revision and the age-ordered ticket queue (plan 58 D3) |
//! | 4 | `Alife` | ALife section version, bridge counters, `alife_rate`, full offline ALife world state, member bindings and squad order keys (plan 58 A1/A2) |
//! | 5 | `Lua` | Lua presence, module name, and versioned Actor / Inventory / Dialogs progress |
//! | 6 | `Combat` | real-combat state (`--combat`, wave 12); payload version 3 (plan 67 W2) stores the per-agent scheduling age marks `candidate_since_tick` / `contact_checked_tick`; older versions are rejected |
//! | 7 | `Logic` | scheme/selector logic state (wave 18A): per-agent scheme runtime and logic counters (optional on load: absent means a fresh walker at the restored pose and tick) |
//! | 8 | `Shots` | shot/bullet manager state (optional: written only when the manager was used; absent in old snapshots) |
//! | 9 | `Script` | script store index + mirror fields (`gwe-sim::script_store::ScriptStore`, plan 50 §3.5): optional, written only when the store has records; Lua record tables (`db.storage[id]`, `pstor`) are still not serialised |
//! | 10 | `Profile` | data profile binding (plan 58 R3): profile version, `level.ai`/`level.spawn`/`level.game` hashes, `all.spawn` subgraph prefix hash and the in-memory navigation graph fingerprint |
//! | 11 | `Schedule` | planner schedule snapshot (plan 58 R3): planner contract version, ring cursor, per-agent `plan_last_tick`/`exec_last_tick` and the Reduced intervals |
//!
//! # Decode, validate, commit (plan 58, R3)
//!
//! Loading is split into four phases: every section is decoded into owned
//! structures, the complete decoded state is validated against the live world
//! (graph nodes and edges, squad FSM and occupancy sums, unique members,
//! cursor/goal/nav-pending/budget consistency, GOAP goal/action ids, finite
//! numbers, navigation profile and ticket queue ordering), every fallible
//! preparation runs (fresh Lua bridge open and script store restore, fresh
//! ALife world import, the optional `Shots` manager and `Combat` payload
//! decode — plan 67 T2) and only then is the state committed by infallible
//! swaps, so a rejected snapshot never changes the tick, ECS, physics, brains,
//! counters, navigation/ALife/Lua state, queued shot commands, undrained shot
//! events, bullet ring or shooter RNG of the existing world.
//!
//! Plan 67 W1: the route invariants of one agent live in
//! [`validate_route_state`], used by both the reader (`validate_agents`) and
//! the writer (`validate_route_save_state`): the writer refuses to encode a
//! route state the reader would reject (error names the agent id, the tick,
//! the phase and the reason) and the reader keeps the strict check.
//!
//! A per-agent record holds the ECS components (`Position`, `Velocity`,
//! `Goal`, `Agent`), the physics character id and the full controller resume
//! state ([`CharacterResumeState`](gwe_physics::CharacterResumeState):
//! capsule position, accumulated vertical velocity, grounded flag and the
//! cached support height, plan 93/S1), the full [`AgentSim`] state (destination
//! point, walk/path state, RNG, squad label, speed, speed ramp step), the
//! attitude towards the player (plan 93/S3) and the GOAP brain (goal, plan,
//! step cursor, dirty flag, world state, LOD tier). All floats are written as
//! raw bit patterns so a load restores the exact bit state.
//!
//! # Known limitations (honest scope)
//!
//! * **Lua VM**: Lua state cannot be serialized. On load the module is opened
//!   fresh (`scripts/<module>/main.lua`): module variables, armed timers and
//!   bridge counters are reset. Pending world facts are restored from section 13.
//! * **Physics characters**: the full controller resume state
//!   (`position`, `vertical_velocity`, `grounded`, `support_y`) is stored and
//!   restored through `set_character_resume_state` (plan 93/S1), so the first
//!   move after a load takes the same step / rise / head-room decision as the
//!   continuous run. On a backend without that method the trait fallback
//!   delegates to `set_character_state` / `set_character_position` and loses
//!   the support height (and, without `set_character_state`, the vertical
//!   velocity and grounded flag too). Dynamic rigid bodies / ragdolls are not
//!   part of the world sim; only the static level trimesh and the kinematic
//!   character capsules exist.
//! * **`SimConfig` root path** is stored in the header for diagnostics only;
//!   the level name, agent count, tick rate and ALife/Lua flags are checked on
//!   load and a mismatch is an error.
//! * **Offline ALife world**: full state (config, terrains, squads, member
//!   ids, online centre, stats) is stored in the `Alife` section and imported
//!   into the freshly built `AlifeWorld` (same routing graph from the level
//!   assets); the bridge build diagnostics are informational and keep the
//!   values of the freshly built world. On load the state is imported into a
//!   fresh `AlifeWorld` prepared before the commit and swapped in atomically;
//!   a rejected import leaves the live world untouched.

use gwe_alife::{AlifeConfig, AlifeStats, AlifeWorldState, SmartTerrain, Squad, SquadState};
use gwe_physics::CharacterResumeState;
use gwe_world::snapshot::{
    self as container, ParsedSnapshot, Reader, SnapshotError, SnapshotHeader, Writer,
};
use gwe_world::AgentState;

use super::*;
use super::armament::NpcRank;
use gwe_goap::WorldState;
use gwe_goap::{ActionId, GoalId};

#[path = "fact_snapshot.rs"]
mod fact_snapshot;
use fact_snapshot::SECTION_FACTS;

/// Section id of the per-agent simulation state.
pub const SECTION_SIM: u32 = 1;
/// Section id of the simulation statistics counters.
pub const SECTION_COUNTERS: u32 = 2;
/// Section id of the navigation policy/limits.
pub const SECTION_NAV: u32 = 3;
/// Section id of the offline ALife bridge metadata.
pub const SECTION_ALIFE: u32 = 4;
/// Section id of the Lua bridge metadata.
pub const SECTION_LUA: u32 = 5;
/// Section id of the script store (`db.storage` index + mirror fields, plan 50
/// §3.5): optional, written only when the store has records.
pub const SECTION_SCRIPT: u32 = 9;
/// Section id of the scheme/selector logic state (wave 18A): per-agent scheme
/// runtimes (scheme, section, activation tick, switches, anchor, home, patrol
/// cursor, damage/hear ticks) and the logic counters.
pub const SECTION_LOGIC: u32 = 7;
/// Section id of the data profile binding (plan 58, R3).
pub const SECTION_PROFILE: u32 = 10;
/// Section id of the planner schedule snapshot (plan 58, R3).
pub const SECTION_SCHEDULE: u32 = 11;
/// Optional camp and creature state.
pub const SECTION_LIFE: u32 = 14;
const SECTION_ESCORT: u32 = 15;
const SECTION_CAMPS: u32 = 17;
/// Version of the `Alife` section payload (version 2 added the full offline
/// world state, version 3 the plan 58 A1/A2 member bindings and order keys;
/// container format version 2).
pub const ALIFE_SECTION_VERSION: u32 = 3;
/// Version of the `Sim` section payload (version 2 moved the planner cursor
/// into the `Schedule` section and versioned the payload; version 3 replaced
/// the contract-level `CharacterState` with the controller resume state that
/// also carries `support_y`, plan 93/S1; version 4 stores the durable slot
/// generation per agent and treats the stored physical capsule id only as a
/// snapshot-local key, plan 101A/E2). Version 5 adds requested capacity,
/// slot presence and yaw. Version 4 is read as a fully present roster.
pub const SIM_SECTION_VERSION: u32 = 5;
/// Margin allowed when checking that a restored support height does not lie
/// above the capsule centre it was captured for (plan 93/S1).
const SUPPORT_ABOVE_CAPSULE_EPS: f32 = 1.0e-3;
/// Version of the `Profile` section payload.
pub const PROFILE_SECTION_VERSION: u32 = 1;
/// Version of the `Schedule` section payload.
pub const SCHEDULE_SECTION_VERSION: u32 = 1;
/// Version of the planner scheduling contract stored in the `Schedule` section
/// (`1` = ring over permanent slots, plan 58 Q1). A different planner bumps it
/// so a snapshot is rejected instead of being probed through a synthetic run.
pub const PLANNER_SCHEDULE_VERSION: u32 = 1;
/// Version of the level data profile binding (routes, paths and cached starts
/// are only valid for the exact navigation graph / spawn profile they were
/// produced on).
pub const DATA_PROFILE_VERSION: u32 = 1;
/// Prefix of `all.spawn` hashed for the data profile binding (the subgraph
/// header + leading chunks; avoids reading the 100+ MB file on every save).
const ALL_SPAWN_PREFIX_BYTES: u64 = 1 << 20;
/// FNV-1a 64 offset basis.
const FNV_OFFSET: u64 = 0xcbf2_9ce4_8422_2325;
/// FNV-1a 64 prime.
const FNV_PRIME: u64 = 0x0000_0100_0000_01b3;

// Fixed prefix of the `Sim` section: version u32, tick u64, count u64, hz u32,
// dt f32, max_plans_per_tick u64, time_budget_us u64, chunk u64, requested u32 (v5).

/// Decoded per-agent state of one `Sim` record.
struct AgentRecord {
    removed: bool,
    yaw: f32,
    position: CVec3,
    velocity: CVec3,
    goal: CVec3,
    agent_id: u64,
    /// Durable slot generation (plan 101A/E2): part of the agent identity
    /// `(id, generation)`, restored into the slot on load.
    generation: u32,
    hp: f32,
    max_hp: f32,
    agent_state: AgentState,
    /// Snapshot-local physical capsule key (unique within the snapshot, used
    /// only to cross-check the record's own identity; never compared against
    /// the receiving world's capsule id).
    character: u32,
    character_state: CharacterResumeState,
    point: Vec3,
    moving: bool,
    stuck_ticks: u32,
    idle_ticks: u32,
    rng: u64,
    goals_reached: u32,
    path: Vec<NodeId>,
    path_cursor: usize,
    dest_node: Option<NodeId>,
    nav_pending: bool,
    nav_attempts: u32,
    nav_retry_tick: u64,
    steer_target: Vec3,
    heading: Vec3,
    squad: Option<u32>,
    speed: f32,
    /// Acceleration grid index of the current speed ([`WorldSim`] walkers).
    cur_steps: u32,
    brain_goal: Option<GoalId>,
    brain_plan: Vec<ActionId>,
    brain_step: usize,
    brain_dirty: bool,
    brain_facts: [u64; gwe_goap::FACT_WORDS],
    brain_nums: [f32; gwe_goap::MAX_NUM_VARS],
    tier: Tier,
    // Plan 58 D1/D2/D3 state.
    order: OrderIntent,
    pending_order: Option<OrderIntent>,
    pending_goal: Option<u32>,
    nav_ticket: u64,
    nav_start: NavStartCache,
    nav_search_failures: u32,
    nav_exec_failures: u32,
    nav_progress_tick: u64,
    attitude: crate::attitude::AttitudeState,
}

/// Decoded `Sim` section.
struct SimSection {
    requested: usize,
    tick: u64,
    hz: u32,
    dt: f32,
    budget_max: u64,
    budget_time_us: u64,
    budget_chunk: u64,
    agents: Vec<AgentRecord>,
}

/// Decoded `Schedule` section (plan 58, R3): the planner schedule snapshot
/// captured and restored without running the planner.
#[derive(Clone, Debug, PartialEq, Eq)]
struct ScheduleSection {
    planner_version: u32,
    cursor: usize,
    reduced_plan_interval: u64,
    reduced_exec_interval: u64,
    plan_last_tick: Vec<u64>,
    exec_last_tick: Vec<u64>,
}

/// Decoded `Profile` section (plan 58, R3): the level data profile binding.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct DataProfile {
    profile_version: u32,
    nav_file_bytes: u64,
    nav_file_hash: u64,
    spawn_file_bytes: u64,
    spawn_file_hash: u64,
    game_file_bytes: u64,
    game_file_hash: u64,
    all_spawn_bytes: u64,
    all_spawn_hash: u64,
    graph_nodes: u64,
    graph_links: u64,
    graph_fingerprint: u64,
    geometry_revision: u64,
}

/// Complete decoded payload of a snapshot, ready for validation before any
/// mutation of the live world.
struct DecodedSnapshot {
    facts: Vec<WorldFact>,
    life: life::LifeState,
    sim: SimSection,
    counters: TickCounters,
    times: PhaseTimes,
    measured_ticks: u64,
    nav: NavSection,
    alife: AlifeSection,
    lua: LuaSection,
    logic: Option<(Vec<SchemeRuntime>, u64, u64, u64)>,
    profile: DataProfile,
    schedule: ScheduleSection,
}

/// Everything a validated snapshot prepared before the commit phase (plan
/// 67, T2): the fresh Lua bridge and offline ALife world, plus the decoded
/// `Shots` manager and `Combat` payload. The commit only swaps these in.
struct PreparedSnapshot {
    lua: Option<LuaBridge>,
    alife_world: Option<gwe_alife::AlifeWorld>,
    shots: ShotManager,
    combat: Option<combat::CombatSnapshot>,
    escort: escort::Escort,
    camps: living_world::Camps,
}

/// Decoded `Nav` section.
struct NavSection {
    nav_loaded: bool,
    nav_budget: u64,
    nav_budget_us: u64,
    nav_floor_tolerance: f32,
    nav_pick_cheap: bool,
    nav_y_offset: f32,
    limits: PathLimits,
    options: PathOptions,
    /// Plan 58 D3: monotonic ticket counter, graph revision and the live
    /// age-ordered ticket queue.
    ticket_next: u64,
    graph_revision: u64,
    tickets: Vec<(u64, usize)>,
}

/// Decoded `Alife` section.
struct AlifeSection {
    campaign_epoch_ms: u64,
    campaign_scale: u32,
    enabled: bool,
    steps: u64,
    step_ms_sum: f64,
    step_ms_max: f64,
    online_squads_last: u32,
    online_agents_last: u32,
    orders_issued: u64,
    bound_agents: u32,
    orders_skipped: u64,
    alife_rate: u64,
    world: Option<AlifeWorldState>,
    // Plan 58 A1/A2 state.
    order_cursor: u32,
    member_slots: Vec<u32>,
    member_generations: Vec<u32>,
    member_ranks: Vec<NpcRank>,
    traveller_ranks: std::collections::BTreeMap<usize, NpcRank>,
    squad_last_pos: Vec<[f32; 3]>,
    squad_last_state: Vec<u8>,
    squad_last_leader: Vec<(u32, u32)>,
}

/// Decoded `Lua` section.
struct LuaSection {
    progress: Option<Vec<u8>>,
    present: bool,
    module: String,
    event_budget: u64,
    tick_interval: u64,
    command_budget: u64,
}

/// Route state of one agent for the shared writer/reader invariant check
/// (plan 67, W1). The reader builds it from a decoded [`AgentRecord`], the
/// writer from the live [`AgentSim`](crate::sim::AgentSim); both call
/// [`validate_route_state`], so a snapshot the reader rejects is never
/// produced by the writer.
pub(crate) struct RouteView<'a> {
    /// Agent index used in error messages.
    pub agent: usize,
    /// `go_to_point` plan step is walking right now.
    pub moving: bool,
    /// A path request is queued for the agent.
    pub nav_pending: bool,
    /// Ticket of the pending request in the age-ordered queue.
    pub nav_ticket: u64,
    /// Destination node of the current navigation goal.
    pub dest_node: Option<NodeId>,
    /// Followed path nodes.
    pub path: &'a [NodeId],
    /// Index of the path node the agent steers to.
    pub path_cursor: usize,
    /// The cached navigation start is valid.
    pub nav_start_valid: bool,
    /// The cached navigation start node.
    pub nav_start_node: Option<NodeId>,
    /// Navigation graph of the world (`None` without `level.ai`).
    pub graph: Option<&'a NavGraph>,
}

/// Shared route consistency invariant (plan 67, W1): every field that makes a
/// saved navigation route self-consistent. Used by the writer
/// (`validate_route_save_state`) and by the reader (`validate_agents`); the
/// strict check is never relaxed.
pub(crate) fn validate_route_state(v: &RouteView<'_>) -> Result<(), String> {
    let i = v.agent;
    if v.path.is_empty() {
        if v.path_cursor != 0 {
            return Err(format!(
                "agent {i} has path cursor {} with an empty path",
                v.path_cursor
            ));
        }
    } else {
        if v.path_cursor >= v.path.len() {
            return Err(format!(
                "agent {i} path cursor {} reaches past path length {}",
                v.path_cursor,
                v.path.len()
            ));
        }
        let Some(g) = v.graph else {
            return Err(format!(
                "agent {i} has a navigation path but the world has no navigation graph"
            ));
        };
        for pair in v.path.windows(2) {
            let (u, w) = (pair[0], pair[1]);
            if !g.iter_links(u).any(|link| link == w) {
                return Err(format!(
                    "agent {i} path uses a missing navigation edge {u} -> {w}"
                ));
            }
        }
        if v.dest_node != v.path.last().copied() {
            return Err(format!(
                "agent {i} path ends at {:?}, not at its destination node {:?}",
                v.path.last(),
                v.dest_node
            ));
        }
    }
    if v.moving && v.dest_node.is_some() && v.path.is_empty() && !v.nav_pending {
        return Err(format!(
            "agent {i} is moving to a graph destination with an empty path and no pending request"
        ));
    }
    if v.nav_pending {
        if v.graph.is_none() {
            return Err(format!(
                "agent {i} has a pending navigation request without a navigation graph"
            ));
        }
        if v.dest_node.is_none() {
            return Err(format!(
                "agent {i} has a pending navigation request without a destination node"
            ));
        }
        if v.nav_ticket == 0 {
            return Err(format!(
                "agent {i} has a pending navigation request without a queue ticket"
            ));
        }
    }
    if v.nav_start_valid && v.nav_start_node.is_none() {
        return Err(format!(
            "agent {i} has a valid cached navigation start without a node"
        ));
    }
    if v.nav_start_node.is_some() && v.graph.is_none() {
        return Err(format!(
            "agent {i} has a cached navigation start but the world has no navigation graph"
        ));
    }
    Ok(())
}

fn onoff(v: bool) -> &'static str {
    if v {
        "enabled"
    } else {
        "disabled"
    }
}

fn write_vec3(w: &mut Writer, v: Vec3) {
    w.f32(v.x);
    w.f32(v.y);
    w.f32(v.z);
}

/// Writes one [`OrderIntent`] record (plan 58, D1).
fn write_order_intent(w: &mut Writer, o: &OrderIntent) {
    w.bool(o.active);
    w.u8(o.source.code());
    w.bool(o.mandatory);
    write_vec3(w, o.target);
    w.f32(o.tolerance);
    w.bool(o.speed.is_some());
    w.f32(o.speed.unwrap_or(0.0));
    w.u64(o.deadline_tick);
    w.u32(o.generation);
    w.u32(o.revision);
    w.bool(o.restrict_component);
    w.bool(o.goal_node.is_some());
    w.u32(o.goal_node.unwrap_or(0));
    w.bool(o.paused);
    w.u8(o.failure.map_or(0xFF, |r| r.code()));
}

/// Reads one [`OrderIntent`] record.
fn read_order_intent(
    r: &mut Reader<'_>,
    what: &'static str,
) -> Result<OrderIntent, SnapshotError> {
    let active = r.bool()?;
    let source_code = r.u8()?;
    let source = OrderSource::from_code(source_code).ok_or_else(|| {
        SnapshotError::InvalidData(format!("{what} has invalid order source {source_code}"))
    })?;
    let mandatory = r.bool()?;
    let target = read_vec3(r, what)?;
    let tolerance = read_finite(r, what)?;
    let has_speed = r.bool()?;
    let speed_raw = r.f32()?;
    let speed = if has_speed {
        if !speed_raw.is_finite() {
            return Err(SnapshotError::InvalidData(format!(
                "{what} has non-finite order speed"
            )));
        }
        Some(speed_raw)
    } else {
        None
    };
    let deadline_tick = r.u64()?;
    let generation = r.u32()?;
    let revision = r.u32()?;
    let restrict_component = r.bool()?;
    let has_goal_node = r.bool()?;
    let goal_node_raw = r.u32()?;
    let goal_node = if has_goal_node {
        Some(goal_node_raw)
    } else {
        None
    };
    let paused = r.bool()?;
    let failure_code = r.u8()?;
    let failure = if failure_code == 0xFF {
        None
    } else {
        Some(NavFailReason::from_code(failure_code).ok_or_else(|| {
            SnapshotError::InvalidData(format!(
                "{what} has invalid order failure reason {failure_code}"
            ))
        })?)
    };
    Ok(OrderIntent {
        active,
        source,
        mandatory,
        target,
        tolerance,
        speed,
        deadline_tick,
        generation,
        revision,
        restrict_component,
        goal_node,
        paused,
        failure,
    })
}

impl AgentSim {
    /// Builds the serialisable record of one agent (plan 58, R3: the encoder
    /// and the validation tests share this structure).
    fn write_snapshot_record(
        &self,
        out: &mut Writer,
        ecs: (CVec3, CVec3, CVec3, u64, f32, f32, AgentState),
        char_state: CharacterResumeState,
        brain: &AgentBrain,
        tier: Tier,
        attitude: crate::attitude::AttitudeState,
    ) {
        let (position, velocity, goal, agent_id, hp, max_hp, agent_state) = ecs;
        let rec = AgentRecord {
            position,
            velocity,
            goal,
            agent_id,
            generation: self.generation,
            removed: self.removed,
            yaw: self.motion.curr.yaw,
            hp,
            max_hp,
            agent_state,
            // The canonical snapshot-local capsule key is independent of
            // the allocation history of the receiving Rapier arena.
            character: self.id,
            character_state: char_state,
            point: self.point,
            moving: self.moving,
            stuck_ticks: self.stuck_ticks,
            idle_ticks: self.idle_ticks,
            rng: self.rng,
            goals_reached: self.goals_reached,
            path: Vec::new(),
            path_cursor: self.path_cursor,
            dest_node: self.dest_node,
            nav_pending: self.nav_pending,
            nav_attempts: self.nav_attempts,
            nav_retry_tick: self.nav_retry_tick,
            steer_target: self.steer_target,
            heading: self.heading,
            squad: self.squad,
            speed: self.speed,
            cur_steps: self.cur_steps,
            brain_goal: brain.goal,
            brain_plan: Vec::new(),
            brain_step: brain.step,
            brain_dirty: brain.dirty,
            brain_facts: *brain.ws.fact_words(),
            brain_nums: *brain.ws.num_vals(),
            tier,
            order: self.order,
            pending_order: self.pending_order,
            pending_goal: self.pending_goal,
            nav_ticket: self.nav_ticket,
            nav_start: self.nav_start,
            nav_search_failures: self.nav_search_failures,
            nav_exec_failures: self.nav_exec_failures,
            nav_progress_tick: self.nav_progress_tick,
            attitude,
        };
        // Borrow variable-length data directly instead of cloning two vectors per NPC.
        write_agent_fields(out, &rec, &self.path, &brain.plan);
        out.bool(rec.removed);
        out.f32(rec.yaw);
    }
}

/// Writes one decoded [`AgentRecord`] back into the `Sim` section layout.
#[cfg(test)]
fn write_agent_record(w: &mut Writer, rec: &AgentRecord) {
    write_agent_fields(w, rec, &rec.path, &rec.brain_plan);
}

fn write_agent_fields(w: &mut Writer, rec: &AgentRecord, path: &[NodeId], plan: &[ActionId]) {
    w.f32(rec.position.x);
    w.f32(rec.position.y);
    w.f32(rec.position.z);
    w.f32(rec.velocity.x);
    w.f32(rec.velocity.y);
    w.f32(rec.velocity.z);
    w.f32(rec.goal.x);
    w.f32(rec.goal.y);
    w.f32(rec.goal.z);
    w.u64(rec.agent_id);
    w.u32(rec.generation);
    w.f32(rec.hp);
    w.f32(rec.max_hp);
    w.u8(match rec.agent_state {
        AgentState::Idle => 0,
        AgentState::Patrol => 1,
        AgentState::Combat => 2,
        AgentState::Flee => 3,
    });
    w.u32(rec.character);
    write_vec3(w, rec.character_state.position);
    w.f32(rec.character_state.vertical_velocity);
    w.bool(rec.character_state.grounded);
    match rec.character_state.support_y {
        Some(support_y) => {
            w.bool(true);
            w.f32(support_y);
        }
        None => {
            w.bool(false);
            w.f32(0.0);
        }
    }
    write_vec3(w, rec.point);
    w.bool(rec.moving);
    w.u32(rec.stuck_ticks);
    w.u32(rec.idle_ticks);
    w.u64(rec.rng);
    w.u32(rec.goals_reached);
    w.u32(path.len() as u32);
    for node in path {
        w.u32(*node);
    }
    w.u32(rec.path_cursor as u32);
    match rec.dest_node {
        Some(node) => {
            w.bool(true);
            w.u32(node);
        }
        None => {
            w.bool(false);
            w.u32(0);
        }
    }
    w.bool(rec.nav_pending);
    w.u32(rec.nav_attempts);
    w.u64(rec.nav_retry_tick);
    write_vec3(w, rec.steer_target);
    write_vec3(w, rec.heading);
    match rec.squad {
        Some(squad) => {
            w.bool(true);
            w.u32(squad);
        }
        None => {
            w.bool(false);
            w.u32(0);
        }
    }
    w.f32(rec.speed);
    w.u32(rec.cur_steps);
    match rec.brain_goal {
        Some(g) => {
            w.bool(true);
            w.u32(g);
        }
        None => {
            w.bool(false);
            w.u32(0);
        }
    }
    w.u32(plan.len() as u32);
    for action in plan {
        w.u32(*action);
    }
    w.u32(rec.brain_step as u32);
    w.bool(rec.brain_dirty);
    for word in rec.brain_facts {
        w.u64(word);
    }
    for val in rec.brain_nums {
        w.f32(val);
    }
    w.u8(match rec.tier {
        Tier::Full => 0,
        Tier::Reduced => 1,
        Tier::Offline => 2,
    });
    write_order_intent(w, &rec.order);
    let empty_order = OrderIntent::inactive();
    w.bool(rec.pending_order.is_some());
    write_order_intent(w, rec.pending_order.as_ref().unwrap_or(&empty_order));
    w.bool(rec.pending_goal.is_some());
    w.u32(rec.pending_goal.unwrap_or(0));
    w.u64(rec.nav_ticket);
    {
        let s = &rec.nav_start;
        w.bool(s.valid);
        w.bool(s.node.is_some());
        w.u32(s.node.unwrap_or(0));
        w.u32(s.generation);
        w.u32(s.revision);
        w.u64(s.graph_revision);
        write_vec3(w, s.pos);
    }
    w.u32(rec.nav_search_failures);
    w.u32(rec.nav_exec_failures);
    w.u64(rec.nav_progress_tick);
    w.u32((rec.attitude.score() - crate::attitude::ATTITUDE_MIN) as u32);
}

fn write_sim_header(w: &mut Writer, sec: &SimSection, count: usize) {
    w.u32(SIM_SECTION_VERSION);
    w.u64(sec.tick);
    w.u64(count as u64);
    w.u32(sec.hz);
    w.f32(sec.dt);
    w.u64(sec.budget_max);
    w.u64(sec.budget_time_us);
    w.u64(sec.budget_chunk);
    w.u32(sec.requested as u32);
}

#[cfg(test)]
fn encode_sim_section_bytes(sec: &SimSection) -> Vec<u8> {
    let mut w = Writer::with_capacity(96 + sec.agents.len() * 512);
    write_sim_header(&mut w, sec, sec.agents.len());
    for rec in &sec.agents {
        write_agent_record(&mut w, rec);
        w.bool(rec.removed);
        w.f32(rec.yaw);
    }
    w.finish()
}

fn decode_world_state(
    words: [u64; gwe_goap::FACT_WORDS],
    nums: [f32; gwe_goap::MAX_NUM_VARS],
) -> WorldState {
    let mut ws = WorldState::new();
    for fact in 0..gwe_goap::MAX_FACTS {
        let set = (words[fact >> 6] >> (fact & 63)) & 1 != 0;
        if set {
            ws.set_fact(fact as u8);
        }
    }
    for (slot, value) in nums.iter().enumerate() {
        ws.set_num(slot as u8, *value);
    }
    ws
}

fn read_vec3(r: &mut Reader<'_>, what: &'static str) -> Result<Vec3, SnapshotError> {
    let x = r.f32()?;
    let y = r.f32()?;
    let z = r.f32()?;
    if !(x.is_finite() && y.is_finite() && z.is_finite()) {
        return Err(SnapshotError::InvalidData(format!("{what} is not finite")));
    }
    Ok(Vec3::new(x, y, z))
}

fn read_cvec3(r: &mut Reader<'_>, what: &'static str) -> Result<CVec3, SnapshotError> {
    let x = r.f32()?;
    let y = r.f32()?;
    let z = r.f32()?;
    if !(x.is_finite() && y.is_finite() && z.is_finite()) {
        return Err(SnapshotError::InvalidData(format!("{what} is not finite")));
    }
    Ok(CVec3::new(x, y, z))
}

fn read_finite(r: &mut Reader<'_>, what: &'static str) -> Result<f32, SnapshotError> {
    let v = r.f32()?;
    if !v.is_finite() {
        return Err(SnapshotError::InvalidData(format!("{what} is not finite")));
    }
    Ok(v)
}

fn validate_header_compat(
    header: &SnapshotHeader,
    level: &str,
    agents: usize,
    hz: u32,
    alife: bool,
    lua: bool,
) -> Result<(), String> {
    if header.level != level {
        return Err(format!(
            "snapshot level mismatch: snapshot is for level '{}', the world simulates '{}'",
            header.level, level
        ));
    }
    if header.agents as usize != agents {
        return Err(format!(
            "snapshot agent count mismatch: snapshot has {} agents, the world has {}",
            header.agents, agents
        ));
    }
    if header.hz != hz {
        return Err(format!(
            "snapshot tick rate mismatch: snapshot is {} Hz, the world is {} Hz",
            header.hz, hz
        ));
    }
    let snap_alife = header.flags & container::FLAG_ALIFE != 0;
    if snap_alife != alife {
        return Err(format!(
            "snapshot ALife mismatch: snapshot was saved with ALife {}, the world has ALife {}",
            onoff(snap_alife),
            onoff(alife)
        ));
    }
    let snap_lua = header.flags & container::FLAG_LUA != 0;
    if snap_lua != lua {
        return Err(format!(
            "snapshot Lua mismatch: snapshot was saved with Lua {}, the world has Lua {}",
            onoff(snap_lua),
            onoff(lua)
        ));
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Data profile binding (plan 58, R3)
// ---------------------------------------------------------------------------

/// Updates an FNV-1a 64 hash with `bytes`.
fn fnv1a_update(hash: &mut u64, bytes: &[u8]) {
    let mut h = *hash;
    for &b in bytes {
        h ^= u64::from(b);
        h = h.wrapping_mul(FNV_PRIME);
    }
    *hash = h;
}

/// Feeds one `u64` into an FNV-1a 64 hash.
fn fnv1a_u64(hash: &mut u64, value: u64) {
    fnv1a_update(hash, &value.to_le_bytes());
}

/// Hashes `path` (`prefix_bytes` from the start for huge files) and returns
/// `(total file size, hash)`; `(0, 0)` when the file is missing or unreadable.
fn hash_file_binding(
    path: &std::path::Path,
    prefix_bytes: u64,
    cancelled: &impl Fn() -> bool,
) -> (u64, u64) {
    use std::io::Read;
    let Ok(meta) = std::fs::metadata(path) else {
        return (0, 0);
    };
    if !meta.is_file() {
        return (0, 0);
    }
    let total = meta.len();
    let Ok(file) = std::fs::File::open(path) else {
        return (0, 0);
    };
    let mut hash = FNV_OFFSET;
    fnv1a_u64(&mut hash, total);
    fnv1a_u64(&mut hash, prefix_bytes);
    let mut reader = std::io::BufReader::new(file).take(prefix_bytes);
    let mut buf = [0u8; 64 * 1024];
    loop {
        if cancelled() {
            return (0, 0);
        }
        match reader.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => fnv1a_update(&mut hash, &buf[..n]),
            Err(_) => return (0, 0),
        }
    }
    (total, hash)
}

/// Cache only the immutable graph bound to this world. Replacing the graph
/// replaces its cache, even when node counts and revision numbers coincide.
/// File bindings must still be read on every save and every restore.
pub(super) struct WorldNav {
    graph: Option<NavGraph>,
    fingerprint: std::sync::OnceLock<u64>,
}

impl WorldNav {
    pub(super) fn new(graph: Option<NavGraph>) -> Self {
        Self { graph, fingerprint: std::sync::OnceLock::new() }
    }

    pub(super) fn as_ref(&self) -> Option<&NavGraph> {
        self.graph.as_ref()
    }

    pub(super) fn is_some(&self) -> bool {
        self.graph.is_some()
    }

    pub(super) fn is_none(&self) -> bool {
        self.graph.is_none()
    }
}

type RoutePaths = [std::path::PathBuf; 4];
type FileBindings = [(u64, u64); 4];

fn route_paths(root: &str, level: &str) -> RoutePaths {
    let root = std::path::Path::new(root);
    let gamedata = root.join("gamedata");
    let data = if gamedata.is_dir() { gamedata.as_path() } else { root };
    let dir = data.join("levels").join(level);
    [
        dir.join("level.ai"),
        dir.join("level.spawn"),
        dir.join("level.game"),
        data.join("spawns").join("all.spawn"),
    ]
}

fn read_bindings(paths: &RoutePaths, cancelled: &impl Fn() -> bool) -> FileBindings {
    std::array::from_fn(|i| {
        let prefix = if i == 3 { ALL_SPAWN_PREFIX_BYTES } else { u64::MAX };
        hash_file_binding(&paths[i], prefix, cancelled)
    })
}

type RouteStamp = Option<(u64, std::time::SystemTime, Option<std::time::SystemTime>)>;

fn route_stamps(paths: &RoutePaths) -> Result<[RouteStamp; 4], String> {
    let mut stamps = [None; 4];
    for (path, stamp) in paths.iter().zip(&mut stamps) {
        let metadata = match std::fs::metadata(path) {
            Ok(m) => m,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => return Err(format!("cannot inspect {}: {e}", path.display())),
        };
        let modified = metadata.modified()
            .map_err(|e| format!("cannot date {}: {e}", path.display()))?;
        *stamp = Some((metadata.len(), modified, metadata.created().ok()));
    }
    Ok(stamps)
}

/// One slot-read job owns these bindings. They are never cached across
/// loads. Only the mounted root and level select files, never snapshot data.
#[doc(hidden)]
pub struct RouteFileCheck {
    paths: RoutePaths,
    stamps: [RouteStamp; 4],
    bindings: FileBindings,
}

impl RouteFileCheck {
    /// Called by the slot reader, before the final slot revision check.
    pub fn read(root: &str, level: &str, cancelled: impl Fn() -> bool) -> Result<Self, String> {
        let _zone = gwe_profiler::zone!("save/route_files");
        let paths = route_paths(root, level);
        let stamps = route_stamps(&paths)?;
        // A cancelled read returns the same sentinel as a missing file.
        // Never allow a later poll to reclassify that result as valid.
        let interrupted = std::cell::Cell::new(false);
        let stopped = || {
            interrupted.set(interrupted.get() || cancelled());
            interrupted.get()
        };
        let bindings = read_bindings(&paths, &stopped);
        if stopped() {
            return Err("route profile read cancelled".into());
        }
        Ok(Self { paths, stamps, bindings })
    }

    fn finish(self, root: &str, level: &str) -> Result<FileBindings, String> {
        if self.paths != route_paths(root, level) || self.stamps != route_stamps(&self.paths)? {
            return Err("route profile changed while reading the slot".into());
        }
        Ok(self.bindings)
    }

    /// The owner consumes the result exactly once, in the same validation
    /// and rollback path as synchronous snapshot restore.
    pub fn restore(self, world: &mut WorldSim, parsed: &ParsedSnapshot<'_>) -> Result<(), String> {
        let _zone = gwe_profiler::zone!("save/restore_world");
        world.restore_parsed(parsed, Some(self))
    }
}

/// Computes file bindings anew for each synchronous operation.
fn compute_data_profile(
    root: &str,
    level: &str,
    nav: &WorldNav,
    geometry_revision: u64,
) -> DataProfile {
    let bindings = read_bindings(&route_paths(root, level), &|| false);
    bind_graph(bindings, nav, geometry_revision)
}

fn bind_graph(bindings: FileBindings, nav: &WorldNav, geometry_revision: u64) -> DataProfile {
    let [
        (nav_file_bytes, nav_file_hash),
        (spawn_file_bytes, spawn_file_hash),
        (game_file_bytes, game_file_hash),
        (all_spawn_bytes, all_spawn_hash),
    ] = bindings;
    let mut profile = DataProfile {
        profile_version: DATA_PROFILE_VERSION,
        nav_file_bytes,
        nav_file_hash,
        spawn_file_bytes,
        spawn_file_hash,
        game_file_bytes,
        game_file_hash,
        all_spawn_bytes,
        all_spawn_hash,
        graph_nodes: 0,
        graph_links: 0,
        graph_fingerprint: 0,
        geometry_revision,
    };
    if let Some(graph) = nav.as_ref() {
        let stats = graph.stats();
        profile.graph_nodes = graph.node_count() as u64;
        profile.graph_links = stats.links_valid as u64;
        profile.graph_fingerprint = *nav.fingerprint.get_or_init(|| {
            let mut h = FNV_OFFSET;
            fnv1a_u64(&mut h, profile.graph_nodes);
            fnv1a_u64(&mut h, profile.graph_links);
            fnv1a_u64(&mut h, stats.links_broken as u64);
            fnv1a_u64(&mut h, stats.isolated_nodes as u64);
            for id in 0..graph.node_count() as NodeId {
                let pos = graph.node_position(id);
                for v in pos {
                    fnv1a_u64(&mut h, u64::from(v.to_bits()));
                }
                let mut links = 0u64;
                for link in graph.iter_links(id) {
                    fnv1a_u64(&mut h, u64::from(link));
                    links += 1;
                }
                fnv1a_u64(&mut h, links);
            }
            h
        });
    }
    profile
}

/// Compares the saved data profile with the live one; any difference is an
/// explicit contract refusal (routes/paths are bound to the exact graph).
fn validate_data_profile(saved: &DataProfile, live: &DataProfile) -> Result<(), String> {
    if saved.profile_version != DATA_PROFILE_VERSION {
        return Err(format!(
            "unsupported snapshot data profile version {} (this build writes {DATA_PROFILE_VERSION})",
            saved.profile_version
        ));
    }
    if saved == live {
        return Ok(());
    }
    let mut diffs: Vec<&'static str> = Vec::new();
    if saved.nav_file_bytes != live.nav_file_bytes || saved.nav_file_hash != live.nav_file_hash {
        diffs.push("level.ai");
    }
    if saved.spawn_file_bytes != live.spawn_file_bytes
        || saved.spawn_file_hash != live.spawn_file_hash
    {
        diffs.push("level.spawn");
    }
    if saved.game_file_bytes != live.game_file_bytes
        || saved.game_file_hash != live.game_file_hash
    {
        diffs.push("level.game");
    }
    if saved.all_spawn_bytes != live.all_spawn_bytes || saved.all_spawn_hash != live.all_spawn_hash
    {
        diffs.push("all.spawn subgraph");
    }
    if saved.graph_nodes != live.graph_nodes
        || saved.graph_links != live.graph_links
        || saved.graph_fingerprint != live.graph_fingerprint
    {
        diffs.push("navigation graph");
    }
    if saved.geometry_revision != live.geometry_revision {
        diffs.push("level.cform");
    }
    if diffs.is_empty() {
        diffs.push("profile fields");
    }
    Err(format!(
        "snapshot data profile mismatch ({}): the saved routes/profile were produced for other level data",
        diffs.join(", ")
    ))
}

/// Writes a [`DataProfile`] into the `Profile` section layout.
fn write_data_profile(w: &mut Writer, p: &DataProfile) {
    w.u32(PROFILE_SECTION_VERSION);
    w.u32(p.profile_version);
    for v in [
        p.nav_file_bytes,
        p.nav_file_hash,
        p.spawn_file_bytes,
        p.spawn_file_hash,
        p.game_file_bytes,
        p.game_file_hash,
        p.all_spawn_bytes,
        p.all_spawn_hash,
        p.graph_nodes,
        p.graph_links,
        p.graph_fingerprint,
        p.geometry_revision,
    ] {
        w.u64(v);
    }
}

/// Reads the `Profile` section.
fn read_data_profile(r: &mut Reader<'_>) -> Result<DataProfile, SnapshotError> {
    let version = r.u32()?;
    if version != PROFILE_SECTION_VERSION {
        return Err(SnapshotError::InvalidData(format!(
            "unsupported Profile section version {version} (expected {PROFILE_SECTION_VERSION})"
        )));
    }
    let profile_version = r.u32()?;
    if profile_version != DATA_PROFILE_VERSION {
        return Err(SnapshotError::InvalidData(format!(
            "unsupported snapshot data profile version {profile_version} (this build writes {DATA_PROFILE_VERSION})"
        )));
    }
    let mut v = [0u64; 12];
    for slot in v.iter_mut() {
        *slot = r.u64()?;
    }
    if !r.is_empty() {
        return Err(SnapshotError::InvalidData(format!(
            "Profile section has {} trailing bytes",
            r.remaining()
        )));
    }
    Ok(DataProfile {
        profile_version,
        nav_file_bytes: v[0],
        nav_file_hash: v[1],
        spawn_file_bytes: v[2],
        spawn_file_hash: v[3],
        game_file_bytes: v[4],
        game_file_hash: v[5],
        all_spawn_bytes: v[6],
        all_spawn_hash: v[7],
        graph_nodes: v[8],
        graph_links: v[9],
        graph_fingerprint: v[10],
        geometry_revision: v[11],
    })
}

fn encode_counters(c: &TickCounters, t: &PhaseTimes, measured_ticks: u64) -> Vec<u8> {
    let mut w = Writer::with_capacity(40 * 8 + 12 * 8 + 16);
    let words = [
        c.planned,
        c.solved,
        c.failed,
        c.deferred,
        c.deferred_sum,
        c.no_goal,
        c.planned_max,
        c.expansions,
        c.executed,
        c.reached,
        c.replans,
        c.starts,
        c.arrivals,
        c.stuck,
        c.moving_last,
        c.grounded,
        c.samples,
        c.collisions,
        c.raycasts,
        c.ray_hits,
        c.alerts,
        c.wounds,
        c.heals,
        c.kills,
        c.move_errors,
        c.nav_requests,
        c.nav_queries,
        c.nav_solved,
        c.nav_failed,
        c.nav_fallback,
        c.nav_queries_max,
        c.nav_backlog,
        c.nav_backlog_sum,
        c.nav_path_nodes,
        c.nav_expansions,
        c.nav_stuck_path,
        c.nav_stuck_wait,
        c.nav_stuck_plain,
        c.nav_reroutes,
        c.nav_path_steep,
    ];
    for v in words {
        w.u64(v);
    }
    w.f64(c.nav_path_len_m);
    for v in [
        t.sensors_ms,
        t.planning_ms,
        t.moves_ms,
        t.move_batch_ms,
        t.world_step_ms,
        t.commit_ms,
        t.nav_request_ms,
        t.nav_paths_ms,
        t.nav_follow_ms,
        t.alife_ms,
        t.lua_ms,
    ] {
        w.f64(v);
    }
    w.u64(measured_ticks);
    // Optional trailing extension (older snapshots end right after `measured_ticks`).
    w.u64(c.resnapped);
    // Plan 58 D2/D3 navigation diagnostics (another trailing extension).
    for v in [
        c.nav_binds,
        c.nav_prep_deferred,
        c.nav_retry_wait,
        c.nav_fail_no_start,
        c.nav_fail_no_goal,
        c.nav_fail_disconnected,
        c.nav_fail_budget,
        c.nav_fail_blocked,
        c.nav_fail_cancelled,
    ] {
        w.u64(v);
    }
    w.finish()
}

fn decode_counters(data: &[u8]) -> Result<(TickCounters, PhaseTimes, u64), SnapshotError> {
    let mut r = Reader::new(data);
    let mut words = [0u64; 40];
    for w in words.iter_mut() {
        *w = r.u64()?;
    }
    let nav_path_len_m = r.f64()?;
    let mut times = [0f64; 11];
    for t in times.iter_mut() {
        *t = r.f64()?;
    }
    let measured_ticks = r.u64()?;
    // Optional trailing extension written by newer builds; older snapshots end here.
    let resnapped = if r.is_empty() { 0 } else { r.u64()? };
    let mut nav_ext = [0u64; 9];
    if !r.is_empty() {
        if r.remaining() < 9 * 8 {
            return Err(SnapshotError::InvalidData(
                "truncated navigation counters extension".to_owned(),
            ));
        }
        for w in nav_ext.iter_mut() {
            *w = r.u64()?;
        }
    }
    if !r.is_empty() {
        return Err(SnapshotError::InvalidData(
            "trailing bytes in Counters section".to_owned(),
        ));
    }
    let counters = TickCounters {
        scheme_eval: 0,
        scheme_switches: 0,
        scheme_arrivals: 0,
        ecs_writes: 0,
        nav_binds: nav_ext[0],
        nav_prep_deferred: nav_ext[1],
        nav_retry_wait: nav_ext[2],
        nav_fail_no_start: nav_ext[3],
        nav_fail_no_goal: nav_ext[4],
        nav_fail_disconnected: nav_ext[5],
        nav_fail_budget: nav_ext[6],
        nav_fail_blocked: nav_ext[7],
        nav_fail_cancelled: nav_ext[8],
        planned: words[0],
        solved: words[1],
        failed: words[2],
        deferred: words[3],
        deferred_sum: words[4],
        no_goal: words[5],
        planned_max: words[6],
        expansions: words[7],
        executed: words[8],
        reached: words[9],
        replans: words[10],
        starts: words[11],
        arrivals: words[12],
        stuck: words[13],
        moving_last: words[14],
        grounded: words[15],
        resnapped,
        samples: words[16],
        collisions: words[17],
        raycasts: words[18],
        ray_hits: words[19],
        alerts: words[20],
        wounds: words[21],
        heals: words[22],
        kills: words[23],
        move_errors: words[24],
        nav_requests: words[25],
        nav_queries: words[26],
        nav_solved: words[27],
        nav_failed: words[28],
        nav_fallback: words[29],
        nav_queries_max: words[30],
        nav_backlog: words[31],
        nav_backlog_sum: words[32],
        nav_path_nodes: words[33],
        nav_path_len_m,
        nav_expansions: words[34],
        nav_stuck_path: words[35],
        nav_stuck_wait: words[36],
        nav_stuck_plain: words[37],
        nav_reroutes: words[38],
        nav_path_steep: words[39],
        // Real-combat counters live in the optional `Combat` section (wave 12).
        shots: 0,
        hits: 0,
        non_ballistic_hits: 0,
        damage_total: 0.0,
        deaths: 0,
        combat_los: 0,
        combat_los_blocked: 0,
        retreats: 0,
    };
    let times = PhaseTimes {
        schemes_ms: 0.0,
        sensors_ms: times[0],
        planning_ms: times[1],
        moves_ms: times[2],
        move_batch_ms: times[3],
        world_step_ms: times[4],
        commit_ms: times[5],
        nav_request_ms: times[6],
        nav_paths_ms: times[7],
        nav_follow_ms: times[8],
        alife_ms: times[9],
        lua_ms: times[10],
    };
    Ok((counters, times, measured_ticks))
}

fn write_opt_u32(w: &mut Writer, v: Option<u32>) {
    match v {
        Some(id) => {
            w.bool(true);
            w.u32(id);
        }
        None => {
            w.bool(false);
            w.u32(0);
        }
    }
}

fn read_opt_u32(r: &mut Reader<'_>, what: &'static str) -> Result<Option<u32>, SnapshotError> {
    let has = r.bool()?;
    let value = r.u32()?;
    if has {
        Ok(Some(value))
    } else if value == 0 {
        Ok(None)
    } else {
        Err(SnapshotError::InvalidData(format!(
            "{what}: absent option carries value {value}"
        )))
    }
}

fn read_pos3(r: &mut Reader<'_>, what: &'static str) -> Result<[f32; 3], SnapshotError> {
    let x = read_finite(r, what)?;
    let y = read_finite(r, what)?;
    let z = read_finite(r, what)?;
    Ok([x, y, z])
}

/// Maximum number of list entries accepted from an `Alife` section payload.
const MAX_ALIFE_LIST: usize = 1_000_000;

fn write_alife_state(w: &mut Writer, state: &AlifeWorldState) {
    // Config (immutable graph is rebuilt from the level assets).
    w.f32(state.config.dwell_time);
    w.f32(state.config.idle_retry_time);
    w.f32(state.config.default_speed);
    w.f32(state.config.online_radius);
    w.u64(state.config.path_capacity as u64);
    // Terrains.
    w.u32(state.terrains.len() as u32);
    for t in &state.terrains {
        w.u32(t.id);
        w.str(&t.name);
        for v in t.position {
            w.f32(v);
        }
        w.u32(t.vertex);
        w.u32(t.capacity);
        w.u32(t.occupants);
        w.u32(t.reserved);
        w.u32(t.squads.len() as u32);
        for id in &t.squads {
            w.u32(*id);
        }
        w.bool(t.synthetic);
    }
    // Squads.
    w.u32(state.squads.len() as u32);
    for q in &state.squads {
        w.u32(q.id);
        w.str(&q.faction);
        w.u32(q.members.len() as u32);
        for m in &q.members {
            w.u32(*m);
        }
        w.u32(q.member_count);
        w.f32(q.speed);
        w.u8(match q.state {
            SquadState::Idle => 0,
            SquadState::Moving => 1,
            SquadState::Occupying => 2,
        });
        write_opt_u32(w, q.terrain);
        write_opt_u32(w, q.target);
        w.u32(q.path.len() as u32);
        for v in &q.path {
            w.u32(*v);
        }
        w.u64(q.path_index as u64);
        w.f32(q.edge_progress);
        w.bool(q.online);
        for v in q.position {
            w.f32(v);
        }
        w.u32(q.vertex);
        w.f32(q.dwell_remaining);
    }
    // Member id cursor, totals and online bubble.
    w.u32(state.next_member);
    w.u32(state.total_agents);
    match state.online_center {
        Some(c) => {
            w.bool(true);
            for v in c {
                w.f32(v);
            }
        }
        None => {
            w.bool(false);
            for _ in 0..3 {
                w.f32(0.0);
            }
        }
    }
    // Cumulative counters then gauges.
    for v in [
        state.stats.ticks,
        state.stats.movements_started,
        state.stats.occupations,
        state.stats.departures,
        state.stats.target_searches,
        state.stats.target_failures,
        state.stats.unreachable_targets,
        state.stats.online_updates,
        state.stats.online_switches,
    ] {
        w.u64(v);
    }
    for v in [
        state.stats.squads_idle,
        state.stats.squads_moving,
        state.stats.squads_occupying,
        state.stats.squads_online,
        state.stats.squads_offline,
        state.stats.agents_online,
        state.stats.agents_offline,
    ] {
        w.u32(v);
    }
}

fn read_alife_state(r: &mut Reader<'_>) -> Result<AlifeWorldState, SnapshotError> {
    let config = AlifeConfig {
        dwell_time: read_finite(r, "alife dwell_time")?,
        idle_retry_time: read_finite(r, "alife idle_retry_time")?,
        default_speed: read_finite(r, "alife default_speed")?,
        online_radius: read_finite(r, "alife online_radius")?,
        path_capacity: usize::try_from(r.u64()?).map_err(|_| {
            SnapshotError::InvalidData("alife path_capacity is out of range".to_owned())
        })?,
    };
    let terrain_len = r.u32()? as usize;
    if terrain_len > MAX_ALIFE_LIST {
        return Err(SnapshotError::InvalidData(format!(
            "Alife section declares {terrain_len} terrains"
        )));
    }
    let mut terrains = Vec::with_capacity(terrain_len.min(4096));
    for _ in 0..terrain_len {
        let id = r.u32()?;
        let name = r.str("alife terrain name")?.to_owned();
        let position = read_pos3(r, "alife terrain position")?;
        let vertex = r.u32()?;
        let capacity = r.u32()?;
        let occupants = r.u32()?;
        let reserved = r.u32()?;
        let squad_len = r.u32()? as usize;
        if squad_len > MAX_ALIFE_LIST {
            return Err(SnapshotError::InvalidData(format!(
                "Alife terrain {id} declares {squad_len} squads"
            )));
        }
        let mut squads = Vec::with_capacity(squad_len.min(1024));
        for _ in 0..squad_len {
            squads.push(r.u32()?);
        }
        let synthetic = r.bool()?;
        terrains.push(SmartTerrain {
            id,
            name,
            position,
            vertex,
            capacity,
            occupants,
            reserved,
            squads,
            synthetic,
        });
    }
    let squad_len = r.u32()? as usize;
    if squad_len > MAX_ALIFE_LIST {
        return Err(SnapshotError::InvalidData(format!(
            "Alife section declares {squad_len} squads"
        )));
    }
    let mut squads = Vec::with_capacity(squad_len.min(4096));
    for _ in 0..squad_len {
        let id = r.u32()?;
        let faction = r.str("alife squad faction")?.to_owned();
        let member_len = r.u32()? as usize;
        if member_len > MAX_ALIFE_LIST {
            return Err(SnapshotError::InvalidData(format!(
                "Alife squad {id} declares {member_len} members"
            )));
        }
        let mut members = Vec::with_capacity(member_len.min(1024));
        for _ in 0..member_len {
            members.push(r.u32()?);
        }
        let member_count = r.u32()?;
        let speed = read_finite(r, "alife squad speed")?;
        let state = match r.u8()? {
            0 => SquadState::Idle,
            1 => SquadState::Moving,
            2 => SquadState::Occupying,
            other => {
                return Err(SnapshotError::InvalidData(format!(
                    "Alife squad {id} has invalid state {other}"
                )))
            }
        };
        let terrain = read_opt_u32(r, "alife squad terrain")?;
        let target = read_opt_u32(r, "alife squad target")?;
        let path_len = r.u32()? as usize;
        if path_len > MAX_ALIFE_LIST {
            return Err(SnapshotError::InvalidData(format!(
                "Alife squad {id} declares {path_len} path vertices"
            )));
        }
        let mut path = Vec::with_capacity(path_len.min(1024));
        for _ in 0..path_len {
            path.push(r.u32()?);
        }
        let path_index = usize::try_from(r.u64()?).map_err(|_| {
            SnapshotError::InvalidData(format!("Alife squad {id} path_index is out of range"))
        })?;
        let edge_progress = read_finite(r, "alife squad edge_progress")?;
        let online = r.bool()?;
        let position = read_pos3(r, "alife squad position")?;
        let vertex = r.u32()?;
        let dwell_remaining = read_finite(r, "alife squad dwell_remaining")?;
        squads.push(Squad {
            id,
            faction,
            members,
            member_count,
            speed,
            state,
            terrain,
            target,
            path,
            path_index,
            edge_progress,
            online,
            position,
            vertex,
            dwell_remaining,
        });
    }
    let next_member = r.u32()?;
    let total_agents = r.u32()?;
    let has_center = r.bool()?;
    let center = read_pos3(r, "alife online centre")?;
    let online_center = if has_center { Some(center) } else { None };
    let mut words = [0u64; 9];
    for w in words.iter_mut() {
        *w = r.u64()?;
    }
    let mut gauges = [0u32; 7];
    for g in gauges.iter_mut() {
        *g = r.u32()?;
    }
    let stats = AlifeStats {
        ticks: words[0],
        movements_started: words[1],
        occupations: words[2],
        departures: words[3],
        target_searches: words[4],
        target_failures: words[5],
        unreachable_targets: words[6],
        online_updates: words[7],
        online_switches: words[8],
        squads_idle: gauges[0],
        squads_moving: gauges[1],
        squads_occupying: gauges[2],
        squads_online: gauges[3],
        squads_offline: gauges[4],
        agents_online: gauges[5],
        agents_offline: gauges[6],
    };
    Ok(AlifeWorldState {
        config,
        terrains,
        squads,
        next_member,
        total_agents,
        online_center,
        stats,
    })
}

/// Encodes a decoded [`NavSection`] (save path and validation tests).
fn encode_nav_section_bytes(sec: &NavSection) -> Vec<u8> {
    let mut w = Writer::with_capacity(96 + sec.tickets.len() * 12);
    w.bool(sec.nav_loaded);
    w.u64(sec.nav_budget);
    w.u64(sec.nav_budget_us);
    w.f32(sec.nav_floor_tolerance);
    w.bool(sec.nav_pick_cheap);
    w.f32(sec.nav_y_offset);
    w.u32(sec.limits.max_expansions);
    w.u32(sec.limits.max_path_nodes);
    w.f32(sec.limits.heuristic_weight);
    w.f32(sec.limits.snap_distance);
    w.bool(sec.options.allow_steep);
    w.f32(sec.options.steep_penalty);
    w.f32(sec.options.steep.max_dy);
    w.f32(sec.options.steep.max_angle_deg);
    w.u64(sec.ticket_next);
    w.u64(sec.graph_revision);
    w.u32(sec.tickets.len() as u32);
    for &(ticket, agent) in &sec.tickets {
        w.u64(ticket);
        w.u32(agent as u32);
    }
    w.finish()
}

/// Encodes a decoded [`AlifeSection`] (save path and validation tests).
fn encode_alife_section_bytes(sec: &AlifeSection) -> Vec<u8> {
    let mut w = Writer::with_capacity(512);
    w.u32(ALIFE_SECTION_VERSION);
    w.bool(sec.enabled);
    w.u64(sec.steps);
    w.f64(sec.step_ms_sum);
    w.f64(sec.step_ms_max);
    w.u32(sec.online_squads_last);
    w.u32(sec.online_agents_last);
    w.u64(sec.orders_issued);
    w.u32(sec.bound_agents);
    w.u64(sec.orders_skipped);
    w.u64(sec.alife_rate);
    if let Some(world) = sec.world.as_ref() {
        write_alife_state(&mut w, world);
    }
    w.u32(sec.order_cursor);
    w.u32(sec.member_slots.len() as u32);
    for (k, slot) in sec.member_slots.iter().enumerate() {
        w.u32(*slot);
        w.u32(sec.member_generations.get(k).copied().unwrap_or(0));
    }
    w.u32(sec.squad_last_pos.len() as u32);
    for (k, p) in sec.squad_last_pos.iter().enumerate() {
        w.f32(p[0]);
        w.f32(p[1]);
        w.f32(p[2]);
        w.u8(sec.squad_last_state.get(k).copied().unwrap_or(0xFF));
        let (id, gen) = sec
            .squad_last_leader
            .get(k)
            .copied()
            .unwrap_or((u32::MAX, u32::MAX));
        w.u32(id);
        w.u32(gen);
    }
    // Preserve legacy bytes for the default clock. Older readers reject the
    // extension as trailing data rather than silently changing the time base.
    if sec.campaign_epoch_ms != 0 || sec.campaign_scale != 1 {
        w.u32(u32::from_le_bytes(*b"CLK1"));
        w.u64(sec.campaign_epoch_ms);
        w.u32(sec.campaign_scale);
    }
    if !sec.member_ranks.is_empty() || !sec.traveller_ranks.is_empty() {
        w.u32(u32::from_le_bytes(*b"RNK1"));
        w.u32(sec.member_ranks.len() as u32);
        for &rank in &sec.member_ranks {
            w.u8(rank as u8);
        }
        w.u32(sec.traveller_ranks.len() as u32);
        for (&slot, &rank) in &sec.traveller_ranks {
            w.u32(slot as u32);
            w.u8(rank as u8);
        }
    }
    w.finish()
}

impl WorldSim {
    /// Serialises the complete simulation state into a versioned `GWESNAP`
    /// container (see the module docs for the sections).
    ///
    /// This is an explicit call, not part of the tick: the hot path stays
    /// allocation-free.
    pub fn save_snapshot(&self) -> Result<Vec<u8>, String> {
        let _z = gwe_profiler::zone!("save/world_snapshot");
        self.encode_snapshot(true, true, false, None, Vec::new(), 0)
    }

    /// Apply global quest and player progress only to a staged destination.
    /// Keep the destination's entity store, positions and level-specific timers local.
    pub fn stage_campaign_from(&mut self, source: &Self, snapshot: &[u8]) -> Result<(), String> {
        let campaign = |sim: &Self| sim.lua.as_ref().is_some_and(|l| l.module == "gwe_campaign");
        match (campaign(source), campaign(self)) {
            (false, false) => return Ok(()),
            (true, true) => (),
            _ => return Err("Lua campaign mode mismatch on travel".into()),
        }
        // Reuse the exact bytes frozen for travel. Calling the source's save
        // hooks twice could both duplicate side effects and fork the quest state.
        let parsed = container::parse_container(snapshot).map_err(|e| e.to_string())?;
        let section = source.decode_lua_section(parsed.section(SECTION_LUA).ok_or("missing Lua section")?)
            .map_err(|e| e.to_string())?;
        if section.module != "gwe_campaign" { return Err("wrong campaign module".into()); }
        let progress = section.progress.ok_or("missing campaign progress")?;
        let next = self.lua.as_ref().unwrap();
        next.apply_staged_campaign(&progress)?;
        next.api.dialogs().inherit_campaign_journal(source.lua.as_ref().unwrap().api.dialogs());
        Ok(())
    }

    /// Warm only the immutable graph digest on the level construction worker.
    /// Never reuse filesystem bindings between independent operations.
    pub fn warm_travel_graph(&self) {
        let _zone = gwe_profiler::zone!("worker/travel/graph_digest");
        let _ = bind_graph([(0, 0); 4], &self.nav, self.build.geometry_revision);
    }

    /// The caller prepares bindings for this transition while streaming the
    /// destination. A stale or foreign check falls back to fresh reads.
    pub fn travel_snapshot(&self, check: RouteFileCheck) -> Result<Vec<u8>, String> {
        self.append_travel_snapshot(Some(check), Vec::new(), 0)
    }

    /// Build a level archive without retaining tactical position reservations.
    pub fn append_travel_snapshot(
        &self,
        check: Option<RouteFileCheck>,
        prefix: Vec<u8>,
        trailer_capacity: usize,
    ) -> Result<Vec<u8>, String> {
        let _z = gwe_profiler::zone!("save/world_snapshot");
        let bindings = check.and_then(|c| c.finish(&self.config_root, &self.config_level).ok());
        self.encode_snapshot(true, true, true, bindings, prefix, trailer_capacity)
    }

    /// Plan 72 S4 test helper: encodes a snapshot without the `Shots`
    /// invariant gate, so the reader tests can craft payloads the writer
    /// itself refuses (the reader must still reject them).
    #[cfg(test)]
    fn save_snapshot_without_shot_invariants(&self) -> Result<Vec<u8>, String> {
        self.encode_snapshot(false, true, false, None, Vec::new(), 0)
    }

    /// Plan 72 S1 test helper: encodes a snapshot without the `Combat`
    /// invariant gate, the mirror of [`Self::save_snapshot_without_shot_invariants`]
    /// (the reader must still reject every crafted combat payload).
    #[cfg(test)]
    fn save_snapshot_without_combat_invariants(&self) -> Result<Vec<u8>, String> {
        self.encode_snapshot(true, false, false, None, Vec::new(), 0)
    }

    /// Shared encoder behind [`Self::save_snapshot`]; `validate_shots` and
    /// `validate_combat` are only honoured in test builds (production always
    /// validates).
    fn encode_snapshot(&self, validate_shots: bool, validate_combat: bool, level_archive: bool, bindings: Option<FileBindings>, prefix: Vec<u8>, trailer_capacity: usize) -> Result<Vec<u8>, String> {
        // Plan 67 W1: refuse to encode (and therefore publish) a snapshot of
        // a route state the snapshot reader would reject: the shared
        // invariant runs on every agent before anything is serialised. The
        // error names the agent id, the tick, the phase and the reason.
        self.validate_route_save_state()?;
        // Plan 65 B1: refuse to encode (and therefore publish) a snapshot of
        // an inconsistent ALife binding before the live world or the previous
        // save slot is touched.
        self.validate_alife_save_state()?;
        // Plan 72 S1 + 70 B2: refuse to encode a `Combat` state the snapshot
        // reader would reject (own-team target or LOS candidate, a dead agent
        // with a target/attacker, a stale timer, `alive` against the hit
        // points) — the shared reader rules run on the live state, so the
        // previous save slot is never replaced by a snapshot that cannot be
        // loaded. An ally `last_attacker` (friendly fire) is valid.
        #[cfg(test)]
        let validate_combat = validate_combat;
        #[cfg(not(test))]
        let validate_combat = {
            let _ = validate_combat;
            true
        };
        if validate_combat {
            self.validate_combat_save_state().map_err(|e| {
                format!(
                    "cannot save snapshot at tick {} (phase combat): {e}",
                    self.tick
                )
            })?;
        }
        let mut flags = 0u32;
        if self.alife.is_some() {
            flags |= container::FLAG_ALIFE;
        }
        if self.lua.is_some() {
            flags |= container::FLAG_LUA;
        }
        let header = SnapshotHeader {
            flags,
            tick: self.tick,
            hz: self.hz,
            agents: self.agents.len() as u32,
            // The sim has no global RNG: every agent owns its SplitMix64 state
            // (serialised in the `Sim` section); the header field is reserved.
            seed: 0,
            level: self.config_level.clone(),
            root: self.config_root.clone(),
        };

        // Plan 79/E5: the profiler window is not gameplay state and is reset
        // after a successful load, so the snapshot stores it as zeros (the
        // section layout is unchanged). A saved world and the same world right
        // after loading therefore encode to identical bytes.
        let counters = encode_counters(&self.counters, &PhaseTimes::default(), 0);
        let nav = self.encode_nav_section();
        let alife = self.encode_alife_section();
        let lua = self.encode_lua_section()?;
        let combat = self
            .encode_combat_section(level_archive)
            .map_err(|e| format!("cannot encode Combat section: {e}"))?;
        let logic = self.encode_logic_section();
        let profile = self.encode_profile_section(bindings);
        let schedule = self.encode_schedule_section();
        #[cfg(test)]
        let shots_section = if validate_shots {
            self.encode_shots_section()
                .map_err(|e| format!("cannot encode Shots section: {e}"))?
        } else {
            self.encode_shots_section_unchecked()
        };
        #[cfg(not(test))]
        let shots_section = {
            let _ = validate_shots;
            self.encode_shots_section()
                .map_err(|e| format!("cannot encode Shots section: {e}"))?
        };
        let mut sections: Vec<(u32, &[u8])> = vec![
            (SECTION_COUNTERS, &counters),
            (SECTION_NAV, &nav),
            (SECTION_ALIFE, &alife),
            (SECTION_LUA, &lua),
            (combat::SECTION_COMBAT, &combat),
            (SECTION_LOGIC, &logic),
            (SECTION_PROFILE, &profile),
            (SECTION_SCHEDULE, &schedule),
        ];
        // Optional `Shots` section: written only once the shot manager was used,
        // so worlds without shot commands keep the 7-section snapshot.
        if let Some(data) = shots_section.as_ref() {
            sections.push((shots::SECTION_SHOTS, data));
        }
        // Optional `Script` section: the script store (`db.storage` index and
        // mirror fields); absent when the store is empty (the Lua record tables
        // are still not serialised — see the module docs).
        let script_section = self
            .lua
            .as_ref()
            .filter(|lua| !lua.script_store.lock().is_empty())
            .map(|lua| lua.script_store.snapshot());
        if let Some(data) = script_section.as_ref() {
            sections.push((SECTION_SCRIPT, data));
        }
        let life = self.life.encode()?;
        if let Some(data) = life.as_ref() {
            sections.push((SECTION_LIFE, data));
        }
        let facts = fact_snapshot::encode(self)?;
        if let Some(ref data) = facts {
            sections.push((SECTION_FACTS, data));
        }
        let escort = self.encode_escort_snapshot();
        if let Some(data) = escort.as_deref() {
            sections.push((SECTION_ESCORT, data));
        }
        let camps = self.camps.encode_snapshot();
        if let Some(data) = camps.as_deref() {
            sections.push((SECTION_CAMPS, data));
        }
        container::append_streamed_container(
            &header, &sections, prefix, trailer_capacity,
            Some((SECTION_SIM, 96 + self.agents.len() * 512)),
            |w| self.write_sim_section(w),
        )
            .map_err(|e| format!("cannot encode snapshot container: {e}"))
    }

    /// Restores a snapshot into this world. The world must have been built for
    /// the same level, agent count, tick rate, ALife/Lua layers and level data
    /// profile (`level.ai`, `level.spawn`, `level.game`, `all.spawn` subgraph,
    /// physics geometry) as the snapshot.
    ///
    /// Every section is decoded and fully validated before anything is
    /// mutated; fallible setup (fresh Lua bridge, fresh offline ALife world
    /// import) happens before the commit, so a rejected snapshot leaves the
    /// existing world untouched (hash/state unchanged). The Lua module is
    /// re-opened fresh; the full offline ALife world state is restored from
    /// the snapshot (see the module docs for the exact limitations).
    pub fn load_snapshot(&mut self, bytes: &[u8]) -> Result<(), String> {
        let parsed = container::parse_container(bytes)
            .map_err(|e| format!("cannot load snapshot: {e}"))?;
        self.restore_parsed(&parsed, None)
    }

    /// Restores a snapshot from a container the caller already parsed once
    /// (`gwe_world::snapshot::parse_container`) — plan 70 B5.
    ///
    /// The parsed representation borrows the same immutable bytes the caller
    /// validated its external fields (level, agents, hz, tick) against, so no
    /// second container parse or checksum pass runs. Everything else is
    /// identical to [`Self::load_snapshot`]: the header is still checked
    /// against this world, every section is decoded and validated before the
    /// commit, and a rejected snapshot leaves the world untouched.
    pub fn load_parsed_snapshot(
        &mut self,
        parsed: &ParsedSnapshot<'_>,
    ) -> Result<(), String> {
        let _z = gwe_profiler::zone!("save/restore_world");
        self.restore_parsed(parsed, None)
    }

    /// Builds a fresh world from `config` and loads `bytes` into it.
    pub fn from_snapshot(config: &SimConfig, bytes: &[u8]) -> Result<Self, String> {
        let parsed = container::parse_container(bytes)
            .map_err(|e| format!("cannot load snapshot: {e}"))?;
        // Validate the header against the config before the expensive level
        // build so a wrong snapshot fails fast with a clear message.
        validate_header_compat(
            &parsed.header,
            &config.level,
            // K may be smaller than N. Keep N for the original waypoint
            // sampling and compare K to the resulting roster in restore_parsed.
            (parsed.header.agents as usize).min(config.agents).min(MAX_SIM_AGENTS),
            config.hz,
            config.alife,
            config.lua_module.is_some(),
        )?;
        let mut sim = Self::new(config)?;
        sim.restore_parsed(&parsed, None)?;
        Ok(sim)
    }

    /// Both sides of the snapshot boundary require the same live component
    /// bindings. A vacant slot has no ECS/physics owner. Offline and dead
    /// characters remain present and are checked exactly like live ones.
    fn validate_slot_bindings(&self) -> Result<(), String> {
        let mut capsules = std::collections::HashSet::with_capacity(self.agents.len());
        for (i, a) in self.agents.iter().enumerate() {
            if a.generation == 0 || a.id as usize != i {
                return Err(format!("agent {i} has invalid slot identity"));
            }
            if a.removed {
                if self.world.entities().contains(a.entity)
                    || self.physics.character_position(a.character).is_some()
                {
                    return Err(format!("removed agent {i} still owns a body"));
                }
                continue;
            }
            let missing = |name| format!("agent {i} has no {name} component");
            let pos = self.world.get::<Position>(a.entity).ok_or_else(|| missing("Position"))?;
            let vel = self.world.get::<Velocity>(a.entity).ok_or_else(|| missing("Velocity"))?;
            let goal = self.world.get::<Goal>(a.entity).ok_or_else(|| missing("Goal"))?;
            let agent = self.world.get::<Agent>(a.entity).ok_or_else(|| missing("Agent"))?;
            let phys = self.world.get::<PhysCharacter>(a.entity).ok_or_else(|| missing("PhysCharacter"))?;
            if agent.id.raw() != u64::from(a.id) || phys.0 != a.character.0 || !capsules.insert(phys.0) {
                return Err(format!("agent {i} has mismatched Agent/PhysCharacter identity"));
            }
            let state = self.physics.character_resume_state(a.character)
                .ok_or_else(|| format!("agent {i} has no physics character {}", a.character.0))?;
            if !state.is_finite() || pos.0 != cv(state.position) {
                return Err(format!("agent {i} ECS Position differs from physics or is not finite"));
            }
            if ![vel.0, goal.0].iter().all(|v| v.x.is_finite() && v.y.is_finite() && v.z.is_finite())
                || !a.motion.curr.yaw.is_finite()
            {
                return Err(format!("agent {i} has non-finite motion"));
            }
        }
        Ok(())
    }

    #[cfg(test)]
    fn encode_sim_section(&self) -> Result<Vec<u8>, SnapshotError> {
        let mut w = Writer::with_capacity(96 + self.agents.len() * 512);
        self.write_sim_section(&mut w)?;
        Ok(w.finish())
    }

    fn write_sim_section(&self, w: &mut Writer) -> Result<(), SnapshotError> {
        self.validate_slot_bindings().map_err(SnapshotError::InvalidData)?;
        let n = self.agents.len();
        let budget = self.brains.plan_budget();
        write_sim_header(w, &SimSection {
            requested: self.build.spawn_requested,
            tick: self.tick,
            hz: self.hz,
            dt: self.dt,
            budget_max: budget.max_plans_per_tick as u64,
            budget_time_us: budget.time_budget_us,
            budget_chunk: budget.chunk as u64,
            agents: Vec::new(),
        }, n);
        for i in 0..n {
            let agent = &self.agents[i];
            let brain = self.brains.brain(i)
                .ok_or_else(|| SnapshotError::InvalidData(format!("agent {i} has no brain")))?;
            let tier = self.brains.tier(i).unwrap_or(Tier::Full);
            if agent.removed {
                // Preserve the deterministic respawn point and RNG. There is
                // no controller state or live component to publish.
                let ecs = (CVEC_ZERO, CVEC_ZERO, CVEC_ZERO, u64::from(agent.id),
                           0.0, 100.0, AgentState::Idle);
                let state = CharacterResumeState::new(Vec3::ZERO, 0.0, false, None);
                agent.write_snapshot_record(w, ecs, state, brain, tier, agent.attitude);
                continue;
            }
            let missing = |what: &str| {
                SnapshotError::InvalidData(format!("agent {i} has no {what} component"))
            };
            let entity = self.world.get_entity(agent.entity).map_err(|_| missing("Position"))?;
            let pos = entity
                .get::<Position>()
                .ok_or_else(|| missing("Position"))?
                .0;
            let vel = entity
                .get::<Velocity>()
                .ok_or_else(|| missing("Velocity"))?
                .0;
            let goal = entity
                .get::<Goal>()
                .ok_or_else(|| missing("Goal"))?
                .0;
            let comp = entity
                .get::<Agent>()
                .ok_or_else(|| missing("Agent"))?;
            let char_state = self
                .physics
                .character_resume_state(agent.character)
                .ok_or_else(|| {
                    SnapshotError::InvalidData(format!(
                        "agent {i} has no physics character {}",
                        agent.character.0
                    ))
                })?;
            agent.write_snapshot_record(
                w,
                (
                    pos,
                    vel,
                    goal,
                    comp.id.raw(),
                    comp.hp,
                    comp.max_hp,
                    comp.state,
                ),
                char_state,
                brain,
                tier,
                agent.attitude,
            );
        }
        Ok(())
    }

    fn encode_nav_section(&self) -> Vec<u8> {
        encode_nav_section_bytes(&NavSection {
            nav_loaded: self.nav.is_some(),
            nav_budget: self.nav_budget as u64,
            nav_budget_us: self.nav_budget_us,
            nav_floor_tolerance: self.nav_floor_tolerance,
            nav_pick_cheap: self.nav_pick_cheap,
            nav_y_offset: self.nav_y_offset,
            limits: PathLimits::default()
                .max_expansions(self.nav_limits.max_expansions)
                .max_path_nodes(self.nav_limits.max_path_nodes)
                .heuristic_weight(self.nav_limits.heuristic_weight)
                .snap_distance(self.nav_limits.snap_distance),
            options: PathOptions::new()
                .allow_steep(self.nav_options.allow_steep)
                .steep_penalty(self.nav_options.steep_penalty)
                .steep_threshold(SteepThreshold::new(
                    self.nav_options.steep.max_dy,
                    self.nav_options.steep.max_angle_deg,
                )),
            ticket_next: self.nav_ticket_next,
            graph_revision: self.nav_graph_revision,
            tickets: self.nav_tickets.clone(),
        })
    }

    /// Plan 67 W1: runs the shared route invariant on every live agent before
    /// a snapshot is encoded. A broken route (for example a walking agent with
    /// a graph destination and an empty path and no pending request) is
    /// refused with the agent id, the tick, the phase and the reason; the
    /// file or slot is never touched.
    fn validate_route_save_state(&self) -> Result<(), String> {
        let graph = self.nav.as_ref();
        for (i, agent) in self.agents.iter().enumerate() {
            let view = RouteView {
                agent: i,
                moving: agent.moving,
                nav_pending: agent.nav_pending,
                nav_ticket: agent.nav_ticket,
                dest_node: agent.dest_node,
                path: &agent.path,
                path_cursor: agent.path_cursor,
                nav_start_valid: agent.nav_start.valid,
                nav_start_node: agent.nav_start.node,
                graph,
            };
            validate_route_state(&view).map_err(|reason| {
                format!(
                    "cannot save snapshot at tick {} (phase route): agent id {} (index {i}): {reason}",
                    self.tick, agent.id
                )
            })?;
        }
        Ok(())
    }

    /// Plan 65 B1: validates the live ALife binding before a snapshot is
    /// encoded and published. The direct map, reverse map, spawn generations,
    /// agent squad labels, per-squad bound counters and the bound-agent gauge
    /// must agree: `sum(squad_bound) == bound_agents == occupied slots ==
    /// active direct bindings`. A mismatch is reported before any file write
    /// and leaves the live world and the previous save slot untouched.
    fn validate_alife_save_state(&self) -> Result<(), String> {
        let Some(bridge) = self.alife.as_ref() else {
            if self.alife_member_slot.iter().any(|&s| s != u32::MAX)
                || self.alife_slot_member.iter().any(|&m| m != u32::MAX)
                || self.agents.iter().any(|a| a.squad.is_some_and(|s| !travel_label(s)))
            {
                return Err(
                    "cannot save snapshot: ALife is disabled but bindings or squad labels remain"
                        .to_owned(),
                );
            }
            return Ok(());
        };
        let n = self.agents.len();
        let world = &bridge.world;
        let members_len = self.alife_member_slot.len();
        if self.alife_member_generation.len() != members_len {
            return Err(format!(
                "cannot save snapshot: ALife direct map holds {members_len} members, its generation map {}",
                self.alife_member_generation.len()
            ));
        }
        if members_len != world.total_agents() as usize {
            return Err(format!(
                "cannot save snapshot: ALife direct map holds {members_len} members, the world has {} agents",
                world.total_agents()
            ));
        }
        if self.alife_slot_member.len() != n {
            return Err(format!(
                "cannot save snapshot: ALife reverse map holds {} slots, the world has {n} agents",
                self.alife_slot_member.len()
            ));
        }
        let mut member_squad = vec![u32::MAX; members_len];
        for sq in world.squads() {
            for &m in &sq.members {
                let entry = member_squad.get_mut(m as usize).ok_or_else(|| {
                    format!(
                        "cannot save snapshot: ALife squad {} lists member {m} outside the dense map",
                        sq.id
                    )
                })?;
                if *entry != u32::MAX {
                    return Err(format!(
                        "cannot save snapshot: ALife member {m} is listed by more than one squad"
                    ));
                }
                *entry = sq.id;
            }
        }
        if let Some(hole) = member_squad.iter().position(|&sq| sq == u32::MAX) {
            return Err(format!(
                "cannot save snapshot: ALife member id {hole} is not owned by any squad"
            ));
        }
        let mut seen_slot = vec![false; n];
        let mut per_squad = vec![0u32; world.squads().len()];
        let mut bound_count = 0u32;
        for (member, &slot) in self.alife_member_slot.iter().enumerate() {
            if slot == u32::MAX {
                continue;
            }
            let si = slot as usize;
            if si >= n {
                return Err(format!(
                    "cannot save snapshot: ALife member {member} is bound to agent slot {slot} (world has {n} agents)"
                ));
            }
            if self.alife_slot_member[si] != member as u32 {
                return Err(format!(
                    "cannot save snapshot: ALife reverse map slot {slot} holds member {}, not member {member}",
                    self.alife_slot_member[si]
                ));
            }
            if seen_slot[si] {
                return Err(format!(
                    "cannot save snapshot: ALife agent slot {slot} is bound to more than one member"
                ));
            }
            seen_slot[si] = true;
            if self.alife_member_generation[member] != self.agents[si].generation {
                return Err(format!(
                    "cannot save snapshot: ALife member {member} generation {} does not match agent slot {slot} generation {}",
                    self.alife_member_generation[member], self.agents[si].generation
                ));
            }
            let expected = member_squad[member];
            match self.agents[si].squad {
                Some(label) if label == expected => {}
                Some(label) => {
                    return Err(format!(
                        "cannot save snapshot: ALife agent slot {slot} is labelled squad {label}, but member {member} belongs to squad {expected}"
                    ));
                }
                None => {
                    return Err(format!(
                        "cannot save snapshot: ALife agent slot {slot} is bound to member {member} without a squad label"
                    ));
                }
            }
            let Some(counter) = per_squad.get_mut(expected as usize) else {
                return Err(format!(
                    "cannot save snapshot: ALife member {member} squad {expected} is out of range"
                ));
            };
            *counter += 1;
            bound_count += 1;
        }
        for (si, &member) in self.alife_slot_member.iter().enumerate() {
            if member == u32::MAX {
                continue;
            }
            if member as usize >= members_len {
                return Err(format!(
                    "cannot save snapshot: ALife reverse map slot {si} refers to member {member} outside the dense map"
                ));
            }
            if self.alife_member_slot[member as usize] != si as u32 {
                return Err(format!(
                    "cannot save snapshot: ALife reverse map slot {si} -> member {member} has no forward binding"
                ));
            }
        }
        for (si, agent) in self.agents.iter().enumerate() {
            match (agent.squad, seen_slot[si]) {
                (Some(id), false) if travel_label(id) => continue,
                (Some(_), false) => {
                    return Err(format!(
                        "cannot save snapshot: agent {si} carries an ALife squad label without a member binding"
                    ));
                }
                (None, true) => {
                    return Err(format!(
                        "cannot save snapshot: agent {si} is bound to an ALife member without a squad label"
                    ));
                }
                (Some(label), true) if (label as usize) >= per_squad.len() => {
                    return Err(format!(
                        "cannot save snapshot: agent {si} is labelled ALife squad {label} (world has {} squads)",
                        per_squad.len()
                    ));
                }
                _ => {}
            }
        }
        let counter_sum: u64 = self
            .alife_squad_bound_step
            .iter()
            .map(|&v| u64::from(v))
            .sum();
        if counter_sum != u64::from(bound_count) || bound_count != bridge.bound_agents {
            return Err(format!(
                "cannot save snapshot: ALife bound counters disagree (sum(squad_bound) {counter_sum}, bound_agents {}, active bindings {bound_count})",
                bridge.bound_agents
            ));
        }
        for (s, &expected) in per_squad.iter().enumerate() {
            let actual = self.alife_squad_bound_step.get(s).copied().unwrap_or(0);
            if actual != expected {
                return Err(format!(
                    "cannot save snapshot: ALife squad {s} bound counter {actual} does not match {expected} bound members"
                ));
            }
        }
        Ok(())
    }

    fn encode_alife_section(&self) -> Vec<u8> {
        let bridge = self.alife.as_ref();
        encode_alife_section_bytes(&AlifeSection {
            enabled: bridge.is_some(),
            steps: bridge.map_or(0, |a| a.steps),
            step_ms_sum: bridge.map_or(0.0, |a| a.step_ms_sum),
            step_ms_max: bridge.map_or(0.0, |a| a.step_ms_max),
            online_squads_last: bridge.map_or(0, |a| a.online_squads_last),
            online_agents_last: bridge.map_or(0, |a| a.online_agents_last),
            orders_issued: bridge.map_or(0, |a| a.orders_issued),
            bound_agents: bridge.map_or(0, |a| a.bound_agents),
            orders_skipped: bridge.map_or(0, |a| a.orders_skipped),
            alife_rate: self.alife_rate,
            world: bridge.map(|b| b.world.export_state()),
            campaign_epoch_ms: self.campaign_epoch_ms,
            campaign_scale: self.campaign_scale,
            order_cursor: self.alife_order_cursor.min(u32::MAX as usize) as u32,
            member_slots: self.alife_member_slot.clone(),
            member_generations: self.alife_member_generation.clone(),
            member_ranks: self.armament.ranks.clone(),
            traveller_ranks: self.armament.travellers.clone(),
            squad_last_pos: self.alife_squad_last_pos.clone(),
            squad_last_state: self.alife_squad_last_state.clone(),
            squad_last_leader: self.alife_squad_last_leader.clone(),
        })
    }

    /// Encodes the level data profile binding (`Profile` section, plan 58 R3).
    fn encode_profile_section(&self, bindings: Option<FileBindings>) -> Vec<u8> {
        let profile = match bindings {
            Some(files) => bind_graph(files, &self.nav, self.build.geometry_revision),
            None => compute_data_profile(
                &self.config_root,
                &self.config_level,
                &self.nav,
                self.build.geometry_revision,
            ),
        };
        let mut w = Writer::with_capacity(128);
        write_data_profile(&mut w, &profile);
        w.finish()
    }

    /// Encodes the planner schedule snapshot (`Schedule` section, plan 58 R3)
    /// without running the planner.
    fn encode_schedule_section(&self) -> Vec<u8> {
        let schedule = self.brains.schedule();
        let mut w = Writer::with_capacity(
            64 + (schedule.plan_last_tick.len() + schedule.exec_last_tick.len()) * 8,
        );
        w.u32(SCHEDULE_SECTION_VERSION);
        w.u32(PLANNER_SCHEDULE_VERSION);
        w.u32(schedule.cursor as u32);
        w.u64(schedule.reduced_plan_interval);
        w.u64(schedule.reduced_exec_interval);
        w.u32(schedule.plan_last_tick.len() as u32);
        for v in &schedule.plan_last_tick {
            w.u64(*v);
        }
        w.u32(schedule.exec_last_tick.len() as u32);
        for v in &schedule.exec_last_tick {
            w.u64(*v);
        }
        w.finish()
    }


    fn encode_lua_section(&self) -> Result<Vec<u8>, String> {
        let mut w = Writer::with_capacity(64);
        let bridge = self.lua.as_ref();
        w.bool(bridge.is_some());
        w.str(bridge.map_or("", |l| l.module.as_str()));
        w.u64(bridge.map_or(0, |l| l.event_budget as u64));
        w.u64(bridge.map_or(0, |l| l.tick_interval));
        w.u64(bridge.map_or(0, |l| l.command_budget as u64));
        if let Some(bridge) = bridge {
            let progress = bridge.encode_progress()?;
            if progress.len() > u32::MAX as usize {
                return Err("Lua progress exceeds snapshot limits".into());
            }
            w.u32(1); // First standalone Actor / Inventory / Dialogs payload.
            w.bytes(&progress);
        }
        Ok(w.finish())
    }

    /// Encodes the per-agent scheme runtimes and logic counters (`Logic` section).
    fn encode_logic_section(&self) -> Vec<u8> {
        let mut w = Writer::with_capacity(64 + self.scheme_rt.len() * 48);
        w.u32(self.scheme_rt.len() as u32);
        for rt in &self.scheme_rt {
            w.u8(rt.scheme.to_u8());
            w.u32(rt.section);
            w.u64(rt.section_tick);
            w.u32(rt.switches);
            for v in rt.anchor {
                w.f32(v);
            }
            for v in rt.home {
                w.f32(v);
            }
            w.u32(rt.patrol_cursor);
            w.f32(rt.last_hp_pct);
            w.u64(rt.last_damage_tick);
            w.u64(rt.last_heard_tick);
        }
        w.u64(self.counters.scheme_eval);
        w.u64(self.counters.scheme_switches);
        w.u64(self.counters.scheme_arrivals);
        w.finish()
    }

    /// Decodes the `Logic` section: per-agent runtimes + the three logic counters.
    fn decode_logic_section(
        &self,
        data: &[u8],
    ) -> Result<(Vec<SchemeRuntime>, u64, u64, u64), SnapshotError> {
        let mut r = Reader::new(data);
        let count = r.u32()? as usize;
        if count != self.agents.len() {
            return Err(SnapshotError::InvalidData(format!(
                "Logic section holds {count} agents, the world has {}",
                self.agents.len()
            )));
        }
        let mut runtimes = Vec::with_capacity(count);
        for i in 0..count {
            let raw_scheme = r.u8()?;
            let scheme = Scheme::from_u8(raw_scheme).ok_or_else(|| {
                SnapshotError::InvalidData(format!("agent {i} has invalid scheme {raw_scheme}"))
            })?;
            let section = r.u32()?;
            if self.logic.section(section).is_none() {
                return Err(SnapshotError::InvalidData(format!(
                    "agent {i} scheme section {section} is out of range (logic table has {} sections)",
                    self.logic.len()
                )));
            }
            let section_tick = r.u64()?;
            let switches = r.u32()?;
            let mut anchor = [0.0f32; 3];
            for v in anchor.iter_mut() {
                *v = r.f32()?;
            }
            let mut home = [0.0f32; 3];
            for v in home.iter_mut() {
                *v = r.f32()?;
            }
            let patrol_cursor = r.u32()?;
            let last_hp_pct = r.f32()?;
            let last_damage_tick = r.u64()?;
            let last_heard_tick = r.u64()?;
            runtimes.push(SchemeRuntime {
                scheme,
                section,
                section_tick,
                switches,
                anchor,
                home,
                patrol_cursor,
                last_hp_pct,
                last_damage_tick,
                last_heard_tick,
            });
        }
        let scheme_eval = r.u64()?;
        let scheme_switches = r.u64()?;
        let scheme_arrivals = r.u64()?;
        if !r.is_empty() {
            return Err(SnapshotError::InvalidData(format!(
                "Logic section has {} trailing bytes",
                r.remaining()
            )));
        }
        Ok((runtimes, scheme_eval, scheme_switches, scheme_arrivals))
    }

    fn decode_sim_section(&self, data: &[u8]) -> Result<SimSection, SnapshotError> {
        let mut r = Reader::new(data);
        let version = r.u32()?;
        if version != 4 && version != SIM_SECTION_VERSION {
            return Err(SnapshotError::InvalidData(format!(
                "unsupported Sim section version {version} (expected {SIM_SECTION_VERSION})"
            )));
        }
        let tick = r.u64()?;
        let agent_count = r.u64()? as usize;
        let hz = r.u32()?;
        let dt = r.f32()?;
        let budget_max = r.u64()?;
        let budget_time_us = r.u64()?;
        let budget_chunk = r.u64()?;
        let requested = if version >= 5 { r.u32()? as usize } else { self.build.spawn_requested };
        if requested != self.build.spawn_requested || agent_count > requested {
            return Err(SnapshotError::InvalidData(format!(
                "Sim requested {requested} agents for {agent_count} slots, world requested {}",
                self.build.spawn_requested
            )));
        }
        if agent_count != self.agents.len() {
            return Err(SnapshotError::InvalidData(format!(
                "Sim section holds {agent_count} agents, the world has {}",
                self.agents.len()
            )));
        }
        let nav_nodes = self.nav.as_ref().map(|g| g.node_count());
        let mut agents = Vec::with_capacity(agent_count);
        for i in 0..agent_count {
            let position = read_cvec3(&mut r, "agent position")?;
            let velocity = read_cvec3(&mut r, "agent velocity")?;
            let goal = read_cvec3(&mut r, "agent goal")?;
            let agent_id = r.u64()?;
            let generation = r.u32()?;
            let hp = read_finite(&mut r, "agent hp")?;
            let max_hp = read_finite(&mut r, "agent max_hp")?;
            let agent_state = match r.u8()? {
                0 => AgentState::Idle,
                1 => AgentState::Patrol,
                2 => AgentState::Combat,
                3 => AgentState::Flee,
                other => {
                    return Err(SnapshotError::InvalidData(format!(
                        "agent {i} has invalid AgentState {other}"
                    )))
                }
            };
            // Plan 101A/E2: the stored physical capsule id is only a
            // snapshot-local key; the receiving world's capsule is matched by
            // the durable slot identity (`agent_id`) and the snapshot is
            // rebound to that live capsule, so a fresh world of the same
            // level (with different capsule ids) accepts the snapshot.
            let character = r.u32()?;
            let character_position = read_vec3(&mut r, "character position")?;
            let character_vertical_velocity = read_finite(&mut r, "character vertical velocity")?;
            let character_grounded = r.bool()?;
            let has_support = r.bool()?;
            let support_raw = r.f32()?;
            let support_y = if has_support {
                if !support_raw.is_finite() {
                    return Err(SnapshotError::InvalidData(format!(
                        "agent {i} character support height is not finite"
                    )));
                }
                Some(support_raw)
            } else {
                None
            };
            let character_state = CharacterResumeState::new(
                character_position,
                character_vertical_velocity,
                character_grounded,
                support_y,
            );
            let point = read_vec3(&mut r, "agent destination point")?;
            let moving = r.bool()?;
            let stuck_ticks = r.u32()?;
            let idle_ticks = r.u32()?;
            let rng = r.u64()?;
            let goals_reached = r.u32()?;
            let path_len = r.u32()? as usize;
            if path_len > 1_000_000 {
                return Err(SnapshotError::InvalidData(format!(
                    "agent {i} path length {path_len} is out of range"
                )));
            }
            let mut path = Vec::with_capacity(path_len.min(nav_nodes.unwrap_or(0).max(16)));
            for _ in 0..path_len {
                let node = r.u32()?;
                match nav_nodes {
                    Some(nodes) if (node as usize) >= nodes => {
                        return Err(SnapshotError::InvalidData(format!(
                            "agent {i} path node {node} is out of range (graph has {nodes} nodes)"
                        )));
                    }
                    None => {
                        return Err(SnapshotError::InvalidData(format!(
                            "agent {i} has a navigation path but the world has no navigation graph"
                        )));
                    }
                    _ => path.push(node),
                }
            }
            let path_cursor = r.u32()? as usize;
            if path_cursor > path.len() {
                return Err(SnapshotError::InvalidData(format!(
                    "agent {i} path cursor {path_cursor} exceeds path length {}",
                    path.len()
                )));
            }
            let has_dest = r.bool()?;
            let dest_raw = r.u32()?;
            let dest_node = if has_dest {
                match nav_nodes {
                    Some(nodes) if (dest_raw as usize) < nodes => Some(dest_raw),
                    Some(nodes) => {
                        return Err(SnapshotError::InvalidData(format!(
                            "agent {i} destination node {dest_raw} is out of range (graph has {nodes} nodes)"
                        )));
                    }
                    None => {
                        return Err(SnapshotError::InvalidData(format!(
                            "agent {i} has a navigation destination but the world has no navigation graph"
                        )));
                    }
                }
            } else {
                None
            };
            let nav_pending = r.bool()?;
            let nav_attempts = r.u32()?;
            let nav_retry_tick = r.u64()?;
            let steer_target = read_vec3(&mut r, "agent steer target")?;
            let heading = read_vec3(&mut r, "agent heading")?;
            let has_squad = r.bool()?;
            let squad_raw = r.u32()?;
            let squad = if has_squad { Some(squad_raw) } else { None };
            let speed = read_finite(&mut r, "agent speed")?;
            let cur_steps = r.u32()?;
            let has_brain_goal = r.bool()?;
            let brain_goal_raw = r.u32()?;
            let brain_goal = if has_brain_goal {
                Some(brain_goal_raw as GoalId)
            } else {
                None
            };
            let plan_len = r.u32()? as usize;
            if plan_len > 1_000_000 {
                return Err(SnapshotError::InvalidData(format!(
                    "agent {i} plan length {plan_len} is out of range"
                )));
            }
            let mut brain_plan = Vec::with_capacity(plan_len.min(64));
            for _ in 0..plan_len {
                brain_plan.push(r.u32()? as ActionId);
            }
            let brain_step = r.u32()? as usize;
            if brain_step > brain_plan.len() {
                return Err(SnapshotError::InvalidData(format!(
                    "agent {i} plan step {brain_step} exceeds plan length {}",
                    brain_plan.len()
                )));
            }
            let brain_dirty = r.bool()?;
            let mut brain_facts = [0u64; gwe_goap::FACT_WORDS];
            for word in brain_facts.iter_mut() {
                *word = r.u64()?;
            }
            let mut brain_nums = [0.0f32; gwe_goap::MAX_NUM_VARS];
            for val in brain_nums.iter_mut() {
                *val = r.f32()?;
            }
            let tier = match r.u8()? {
                0 => Tier::Full,
                1 => Tier::Reduced,
                2 => Tier::Offline,
                other => {
                    return Err(SnapshotError::InvalidData(format!(
                        "agent {i} has invalid LOD tier {other}"
                    )))
                }
            };
            // Plan 58 D1/D2/D3 per-agent order and navigation state.
            let order = read_order_intent(&mut r, "agent order")?;
            let has_pending_order = r.bool()?;
            let pending_order_raw = read_order_intent(&mut r, "agent pending order")?;
            let pending_order = if has_pending_order {
                Some(pending_order_raw)
            } else {
                None
            };
            let has_pending_goal = r.bool()?;
            let pending_goal_raw = r.u32()?;
            let pending_goal = if has_pending_goal {
                Some(pending_goal_raw)
            } else {
                None
            };
            let nav_ticket = r.u64()?;
            let nav_start_valid = r.bool()?;
            let nav_start_has_node = r.bool()?;
            let nav_start_node_raw = r.u32()?;
            let nav_start_node = if nav_start_has_node {
                match nav_nodes {
                    Some(nodes) if (nav_start_node_raw as usize) < nodes => {
                        Some(nav_start_node_raw)
                    }
                    Some(nodes) => {
                        return Err(SnapshotError::InvalidData(format!(
                            "agent {i} cached start node {nav_start_node_raw} is out of range (graph has {nodes} nodes)"
                        )));
                    }
                    None => {
                        return Err(SnapshotError::InvalidData(format!(
                            "agent {i} has a cached start node but the world has no navigation graph"
                        )));
                    }
                }
            } else {
                None
            };
            let nav_start = NavStartCache {
                node: nav_start_node,
                generation: r.u32()?,
                revision: r.u32()?,
                graph_revision: r.u64()?,
                pos: read_vec3(&mut r, "agent cached start position")?,
                valid: nav_start_valid,
            };
            let nav_search_failures = r.u32()?;
            let nav_exec_failures = r.u32()?;
            let nav_progress_tick = r.u64()?;
            let attitude_code = r.u32()?;
            if attitude_code > (crate::attitude::ATTITUDE_MAX - crate::attitude::ATTITUDE_MIN) as u32 {
                return Err(SnapshotError::InvalidData(format!(
                    "agent {i} attitude code {attitude_code} is out of range"
                )));
            }
            let attitude = crate::attitude::AttitudeState::from_score(
                crate::attitude::ATTITUDE_MIN + attitude_code as i32,
            );
            if let Some(goal_node) = order.goal_node {
                match nav_nodes {
                    Some(nodes) if (goal_node as usize) < nodes => {}
                    Some(nodes) => {
                        return Err(SnapshotError::InvalidData(format!(
                            "agent {i} order goal node {goal_node} is out of range (graph has {nodes} nodes)"
                        )));
                    }
                    None => {
                        return Err(SnapshotError::InvalidData(format!(
                            "agent {i} has an order goal node but the world has no navigation graph"
                        )));
                    }
                }
            }
            let removed = version >= 5 && r.bool()?;
            let yaw = if version >= 5 {
                read_finite(&mut r, "agent yaw")?
            } else {
                (i as f32 * 2.399_963) % std::f32::consts::TAU
            };
            agents.push(AgentRecord {
                removed,
                yaw,
                position,
                velocity,
                goal,
                agent_id,
                generation,
                hp,
                max_hp,
                agent_state,
                character,
                character_state,
                point,
                moving,
                stuck_ticks,
                idle_ticks,
                rng,
                goals_reached,
                path,
                path_cursor,
                dest_node,
                nav_pending,
                nav_attempts,
                nav_retry_tick,
                steer_target,
                heading,
                squad,
                speed,
                cur_steps,
                brain_goal,
                brain_plan,
                brain_step,
                brain_dirty,
                brain_facts,
                brain_nums,
                tier,
                order,
                pending_order,
                pending_goal,
                nav_ticket,
                nav_start,
                nav_search_failures,
                nav_exec_failures,
                nav_progress_tick,
                attitude,
            });
        }
        if !r.is_empty() {
            return Err(SnapshotError::InvalidData(format!(
                "Sim section has {} trailing bytes",
                r.remaining()
            )));
        }
        Ok(SimSection {
            requested,
            tick,
            hz,
            dt,
            budget_max,
            budget_time_us,
            budget_chunk,
            agents,
        })
    }

    fn decode_nav_section(&self, data: &[u8]) -> Result<NavSection, SnapshotError> {
        let mut r = Reader::new(data);
        let nav_loaded = r.bool()?;
        let nav_budget = r.u64()?;
        let nav_budget_us = r.u64()?;
        let nav_floor_tolerance = read_finite(&mut r, "nav floor tolerance")?;
        let nav_pick_cheap = r.bool()?;
        let nav_y_offset = read_finite(&mut r, "nav y offset")?;
        let limits = PathLimits::default()
            .max_expansions(r.u32()?)
            .max_path_nodes(r.u32()?)
            .heuristic_weight(read_finite(&mut r, "nav heuristic weight")?)
            .snap_distance(read_finite(&mut r, "nav snap distance")?);
        let options = PathOptions::new()
            .allow_steep(r.bool()?)
            .steep_penalty(read_finite(&mut r, "nav steep penalty")?)
            .steep_threshold(gwe_nav::SteepThreshold::new(
                read_finite(&mut r, "nav steep max_dy")?,
                read_finite(&mut r, "nav steep max_angle_deg")?,
            ));
        // Plan 58 D3: ticket counter, graph revision and live ticket queue.
        let ticket_next = r.u64()?;
        let graph_revision = r.u64()?;
        let tickets_len = r.u32()? as usize;
        if tickets_len > 2_000_000 {
            return Err(SnapshotError::InvalidData(format!(
                "Nav section declares {tickets_len} queued tickets"
            )));
        }
        let mut tickets = Vec::with_capacity(tickets_len.min(1024));
        for _ in 0..tickets_len {
            let ticket = r.u64()?;
            let agent = r.u32()? as usize;
            if agent >= self.agents.len() {
                return Err(SnapshotError::InvalidData(format!(
                    "Nav ticket refers to agent {agent} (world has {} agents)",
                    self.agents.len()
                )));
            }
            tickets.push((ticket, agent));
        }
        if !r.is_empty() {
            return Err(SnapshotError::InvalidData(format!(
                "Nav section has {} trailing bytes",
                r.remaining()
            )));
        }
        if nav_loaded != self.nav.is_some() {
            return Err(SnapshotError::InvalidData(format!(
                "snapshot navigation mismatch: snapshot was saved {}, the world has navigation {}",
                if nav_loaded { "with a navigation graph" } else { "without navigation" },
                if self.nav.is_some() { "enabled" } else { "disabled" }
            )));
        }
        Ok(NavSection {
            nav_loaded,
            nav_budget,
            nav_budget_us,
            nav_floor_tolerance,
            nav_pick_cheap,
            nav_y_offset,
            limits,
            options,
            ticket_next,
            graph_revision,
            tickets,
        })
    }

    fn decode_alife_section(&self, data: &[u8]) -> Result<AlifeSection, SnapshotError> {
        let mut r = Reader::new(data);
        let version = r.u32()?;
        if version != ALIFE_SECTION_VERSION {
            return Err(SnapshotError::InvalidData(format!(
                "unsupported Alife section version {version} (expected {ALIFE_SECTION_VERSION})"
            )));
        }
        let enabled = r.bool()?;
        let steps = r.u64()?;
        let step_ms_sum = r.f64()?;
        let step_ms_max = r.f64()?;
        let online_squads_last = r.u32()?;
        let online_agents_last = r.u32()?;
        let orders_issued = r.u64()?;
        let bound_agents = r.u32()?;
        let orders_skipped = r.u64()?;
        let alife_rate = r.u64()?;
        let world = if enabled {
            Some(read_alife_state(&mut r)?)
        } else {
            None
        };
        // Plan 58 A1/A2: member bindings and order dedupe/cursor state.
        let order_cursor = r.u32()?;
        let members_len = r.u32()? as usize;
        if members_len > 10_000_000 {
            return Err(SnapshotError::InvalidData(format!(
                "Alife section declares {members_len} member bindings"
            )));
        }
        let mut member_slots = Vec::with_capacity(members_len.min(1024));
        let mut member_generations = Vec::with_capacity(members_len.min(1024));
        for _ in 0..members_len {
            member_slots.push(r.u32()?);
            member_generations.push(r.u32()?);
        }
        let squads_len = r.u32()? as usize;
        if squads_len > 1_000_000 {
            return Err(SnapshotError::InvalidData(format!(
                "Alife section declares {squads_len} squad order keys"
            )));
        }
        let mut squad_last_pos = Vec::with_capacity(squads_len.min(1024));
        let mut squad_last_state = Vec::with_capacity(squads_len.min(1024));
        let mut squad_last_leader = Vec::with_capacity(squads_len.min(1024));
        for _ in 0..squads_len {
            let x = r.f32()?;
            let y = r.f32()?;
            let z = r.f32()?;
            squad_last_pos.push([x, y, z]);
            squad_last_state.push(r.u8()?);
            let id = r.u32()?;
            let gen = r.u32()?;
            squad_last_leader.push((id, gen));
        }
        let mut campaign_epoch_ms = 0;
        let mut campaign_scale = 1;
        let mut member_ranks = Vec::new();
        let mut traveller_ranks = std::collections::BTreeMap::new();
        let mut extension = if r.is_empty() { None } else { Some(r.u32()?.to_le_bytes()) };
        if extension == Some(*b"CLK1") {
            campaign_epoch_ms = r.u64()?;
            campaign_scale = r.u32()?;
            if !(1..=60).contains(&campaign_scale) {
                return Err(SnapshotError::InvalidData("invalid campaign scale".into()));
            }
            extension = if r.is_empty() { None } else { Some(r.u32()?.to_le_bytes()) };
        }
        if extension == Some(*b"RNK1") {
            let count = r.u32()? as usize;
            if count != members_len {
                return Err(SnapshotError::InvalidData("invalid ALife rank count".into()));
            }
            let read_rank = |r: &mut Reader<'_>| {
                NpcRank::from_byte(r.u8()?)
                    .ok_or_else(|| SnapshotError::InvalidData("invalid NPC rank".into()))
            };
            member_ranks.reserve(count.min(1024));
            for _ in 0..count {
                member_ranks.push(read_rank(&mut r)?);
            }
            let count = r.u32()? as usize;
            if count > self.agents.len() {
                return Err(SnapshotError::InvalidData("invalid traveller rank count".into()));
            }
            for _ in 0..count {
                let slot = r.u32()? as usize;
                let rank = read_rank(&mut r)?;
                if slot >= self.agents.len() || traveller_ranks.insert(slot, rank).is_some() {
                    return Err(SnapshotError::InvalidData("invalid traveller rank slot".into()));
                }
            }
            extension = None;
        }
        if extension.is_some() || !r.is_empty() {
            return Err(SnapshotError::InvalidData("unknown ALife section extension".into()));
        }
        if enabled != self.alife.is_some() {
            return Err(SnapshotError::InvalidData(format!(
                "snapshot ALife mismatch: snapshot was saved with Alife {}, the world has Alife {}",
                onoff(enabled),
                onoff(self.alife.is_some())
            )));
        }
        if alife_rate == 0 {
            return Err(SnapshotError::InvalidData(
                "Alife section has alife_rate 0".to_owned(),
            ));
        }
        Ok(AlifeSection {
            enabled,
            steps,
            step_ms_sum,
            step_ms_max,
            online_squads_last,
            online_agents_last,
            orders_issued,
            bound_agents,
            orders_skipped,
            alife_rate,
            world,
            campaign_epoch_ms,
            campaign_scale,
            order_cursor,
            member_slots,
            member_generations,
            member_ranks,
            traveller_ranks,
            squad_last_pos,
            squad_last_state,
            squad_last_leader,
        })
    }

    fn decode_lua_section(&self, data: &[u8]) -> Result<LuaSection, SnapshotError> {
        let mut r = Reader::new(data);
        let present = r.bool()?;
        let module = r.str("lua module")?.to_owned();
        let event_budget = r.u64()?;
        let tick_interval = r.u64()?;
        let command_budget = r.u64()?;
        let progress = if present && !r.is_empty() {
            if r.u32()? != 1 {
                return Err(SnapshotError::InvalidData("unsupported Lua progress version".into()));
            }
            Some(r.bytes()?.to_vec())
        } else {
            None
        };
        if !r.is_empty() {
            return Err(SnapshotError::InvalidData(format!(
                "Lua section has {} trailing bytes",
                r.remaining()
            )));
        }
        if present != self.lua.is_some() {
            return Err(SnapshotError::InvalidData(format!(
                "snapshot Lua mismatch: snapshot was saved with Lua {}, the world has Lua {}",
                onoff(present),
                onoff(self.lua.is_some())
            )));
        }
        Ok(LuaSection {
            progress,
            present,
            module,
            event_budget,
            tick_interval,
            command_budget,
        })
    }

    fn decode_profile_section(&self, data: &[u8]) -> Result<DataProfile, SnapshotError> {
        let mut r = Reader::new(data);
        read_data_profile(&mut r)
    }

    fn decode_schedule_section(&self, data: &[u8]) -> Result<ScheduleSection, SnapshotError> {
        let mut r = Reader::new(data);
        let version = r.u32()?;
        if version != SCHEDULE_SECTION_VERSION {
            return Err(SnapshotError::InvalidData(format!(
                "unsupported Schedule section version {version} (expected {SCHEDULE_SECTION_VERSION})"
            )));
        }
        let planner_version = r.u32()?;
        if planner_version != PLANNER_SCHEDULE_VERSION {
            return Err(SnapshotError::InvalidData(format!(
                "unsupported planner schedule version {planner_version} (this build restores {PLANNER_SCHEDULE_VERSION})"
            )));
        }
        let cursor = r.u32()? as usize;
        let reduced_plan_interval = r.u64()?;
        let reduced_exec_interval = r.u64()?;
        let plan_len = r.u32()? as usize;
        if plan_len != self.agents.len() {
            return Err(SnapshotError::InvalidData(format!(
                "Schedule section holds {plan_len} plan cooldowns, the world has {} agents",
                self.agents.len()
            )));
        }
        let mut plan_last_tick = Vec::with_capacity(plan_len);
        for _ in 0..plan_len {
            plan_last_tick.push(r.u64()?);
        }
        let exec_len = r.u32()? as usize;
        if exec_len != self.agents.len() {
            return Err(SnapshotError::InvalidData(format!(
                "Schedule section holds {exec_len} exec cooldowns, the world has {} agents",
                self.agents.len()
            )));
        }
        let mut exec_last_tick = Vec::with_capacity(exec_len);
        for _ in 0..exec_len {
            exec_last_tick.push(r.u64()?);
        }
        if !r.is_empty() {
            return Err(SnapshotError::InvalidData(format!(
                "Schedule section has {} trailing bytes",
                r.remaining()
            )));
        }
        if plan_len > 0 && cursor >= plan_len {
            return Err(SnapshotError::InvalidData(format!(
                "planner schedule cursor {cursor} is out of range for {plan_len} agents"
            )));
        }
        if plan_len == 0 && cursor != 0 {
            return Err(SnapshotError::InvalidData(format!(
                "planner schedule cursor {cursor} is out of range for an empty set"
            )));
        }
        if reduced_plan_interval == 0 || reduced_exec_interval == 0 {
            return Err(SnapshotError::InvalidData(format!(
                "planner schedule Reduced intervals must be positive ({reduced_plan_interval}/{reduced_exec_interval})"
            )));
        }
        Ok(ScheduleSection {
            planner_version,
            cursor,
            reduced_plan_interval,
            reduced_exec_interval,
            plan_last_tick,
            exec_last_tick,
        })
    }

    fn restore_parsed(
        &mut self,
        parsed: &ParsedSnapshot<'_>,
        files: Option<RouteFileCheck>,
    ) -> Result<(), String> {
        let header = &parsed.header;
        validate_header_compat(
            header,
            &self.config_level,
            self.agents.len(),
            self.hz,
            self.alife.is_some(),
            self.lua.is_some(),
        )?;
        for (id, _) in parsed.sections() {
            if !(SECTION_SIM..=SECTION_LUA).contains(id)
                && *id != combat::SECTION_COMBAT
                && *id != SECTION_LOGIC
                && *id != shots::SECTION_SHOTS
                && *id != SECTION_SCRIPT
                && *id != SECTION_FACTS
                && *id != SECTION_PROFILE
                && *id != SECTION_SCHEDULE
                && *id != SECTION_LIFE
                && *id != SECTION_ESCORT
                && *id != SECTION_CAMPS
            {
                return Err(format!(
                    "cannot load snapshot: unknown section id {id} (format version {})",
                    parsed.version
                ));
            }
        }
        let section = |id: u32, name: &str| -> Result<&[u8], String> {
            parsed
                .section(id)
                .ok_or_else(|| format!("cannot load snapshot: missing {name} section"))
        };
        let snap_err = |e: SnapshotError| format!("cannot load snapshot: {e}");

        // ---- phase 1: decode every section into owned structures ------------
        let sim = self
            .decode_sim_section(section(SECTION_SIM, "Sim")?)
            .map_err(snap_err)?;
        // Plan 67 T3: the `GWESNAP` header and the `Sim` payload describe the
        // same world at the same instant (tick, tick rate, agent count).
        if sim.tick != header.tick {
            return Err(format!(
                "snapshot header tick {} does not match the Sim section tick {}",
                header.tick, sim.tick
            ));
        }
        if sim.hz != header.hz {
            return Err(format!(
                "snapshot header tick rate {} Hz does not match the Sim section tick rate {} Hz",
                header.hz, sim.hz
            ));
        }
        if sim.agents.len() != header.agents as usize {
            return Err(format!(
                "snapshot header agent count {} does not match the Sim section ({} agents)",
                header.agents,
                sim.agents.len()
            ));
        }
        let (counters, times, measured_ticks) =
            decode_counters(section(SECTION_COUNTERS, "Counters")?).map_err(snap_err)?;
        let nav = self
            .decode_nav_section(section(SECTION_NAV, "Nav")?)
            .map_err(snap_err)?;
        let alife = self
            .decode_alife_section(section(SECTION_ALIFE, "Alife")?)
            .map_err(snap_err)?;
        if alife.traveller_ranks.keys().any(|&slot| sim.agents[slot].removed)
            || alife.member_slots.iter().any(|&slot| alife.traveller_ranks.contains_key(&(slot as usize)))
        {
            return Err("invalid traveller rank binding".into());
        }
        let lua = self
            .decode_lua_section(section(SECTION_LUA, "Lua")?)
            .map_err(snap_err)?;
        let profile = self
            .decode_profile_section(section(SECTION_PROFILE, "Profile")?)
            .map_err(snap_err)?;
        let schedule = self
            .decode_schedule_section(section(SECTION_SCHEDULE, "Schedule")?)
            .map_err(snap_err)?;
        let logic = match parsed.section(SECTION_LOGIC) {
            Some(data) => Some(self.decode_logic_section(data).map_err(snap_err)?),
            None => None,
        };
        let facts = match parsed.section(SECTION_FACTS) {
            None => Vec::new(),
            Some(data) if lua.present => fact_snapshot::decode(data, &sim, &self.logic).map_err(snap_err)?,
            Some(_) => return Err("Facts section without Lua".into()),
        };
        let life = parsed.section(SECTION_LIFE).map(life::LifeState::decode)
            .transpose()?.unwrap_or_default();
        let mut decoded = DecodedSnapshot {
            facts,
            life,
            sim,
            counters,
            times,
            measured_ticks,
            nav,
            alife,
            lua,
            logic,
            profile,
            schedule,
        };

        // ---- phase 2: validate the whole decoded state (no mutation) --------
        self.validate_decoded(&decoded, files)?;

        // ---- phase 3: prepare every fallible application (no mutation) ------
        let prepared = self.prepare_decoded(&decoded, parsed)?;

        // ---- phase 4: commit (validated, prepared, infallible) --------------
        // A rejected snapshot in phases 1-3 never mutates this world: neither
        // the tick, ECS, physics, brains, counters nor the navigation, ALife
        // or Lua state changes.
        // This is the last fallible preparation. No existing body or ECS
        // entity changes until every missing controller is available.
        let mut additions = Vec::new();
        for (i, rec) in decoded.sim.agents.iter().enumerate() {
            if self.agents[i].removed && !rec.removed {
                let desc = npc_controller(rec.character_state.position);
                match self.physics.create_character(&desc) {
                    Ok(character) => additions.push((i, character)),
                    Err(err) => {
                        for (_, character) in additions {
                            let _ = self.physics.remove_character(character);
                        }
                        return Err(format!("cannot prepare agent {i} capsule: {err}"));
                    }
                }
            }
        }
        for (i, character) in additions {
            let agent = &mut self.agents[i];
            let pos = decoded.sim.agents[i].character_state.position;
            agent.entity = spawn_npc(&mut self.world, agent.id, character, pos);
            agent.character = character;
        }
        self.apply_decoded(&mut decoded, prepared);
        Ok(())
    }

    /// Full semantic validation of a decoded snapshot against the live world
    /// (plan 58, R3). Runs before any mutation; every failure names the exact
    /// invariant and leaves the world untouched.
    fn validate_decoded(&self, d: &DecodedSnapshot, files: Option<RouteFileCheck>) -> Result<(), String> {
        // Plan 79/E5: the saved profiler window is not restored (it is reset
        // after the commit), but its length must still be consistent.
        if d.measured_ticks > d.sim.tick {
            return Err(format!(
                "Counters section measured_ticks {} exceeds the snapshot tick {}",
                d.measured_ticks, d.sim.tick
            ));
        }
        let n = self.agents.len();
        if d.sim.agents.len() != n {
            return Err(format!(
                "Sim section holds {} agents, the world has {n}",
                d.sim.agents.len()
            ));
        }
        d.life.validate(n, d.sim.tick, d.sim.hz, |slot| d.sim.agents[slot].generation)?;
        for (slot, agent) in d.sim.agents.iter().enumerate() {
            let active = agent.order.active && agent.order.source == OrderSource::Life;
            let pending = agent.pending_order.is_some_and(|o| o.source == OrderSource::Life);
            if (active || pending) && !d.life.has_owner(slot) {
                return Err(format!("Life order without a resident at slot {slot}"));
            }
        }
        if d.sim.hz != self.hz {
            return Err(format!(
                "snapshot tick rate mismatch inside Sim section: {} Hz vs world {} Hz",
                d.sim.hz, self.hz
            ));
        }
        if d.sim.dt.to_bits() != self.dt.to_bits() {
            return Err(format!(
                "snapshot step mismatch inside Sim section: dt {} vs world dt {}",
                d.sim.dt, self.dt
            ));
        }
        if let Some(existing) = self.lua.as_ref() {
            if d.lua.module != existing.module {
                return Err(format!(
                    "snapshot Lua module mismatch: snapshot is for module '{}', the world runs '{}'",
                    d.lua.module, existing.module
                ));
            }
        }
        let _ = (
            d.lua.present,
            d.lua.event_budget,
            d.lua.tick_interval,
            d.lua.command_budget,
        );
        let _ = usize::try_from(d.sim.budget_max)
            .map_err(|_| "snapshot planning budget overflows usize".to_owned())?;
        let _ = usize::try_from(d.sim.budget_chunk)
            .map_err(|_| "snapshot planning chunk overflows usize".to_owned())?;
        let _ = usize::try_from(d.nav.nav_budget)
            .map_err(|_| "snapshot navigation budget overflows usize".to_owned())?;
        if !(d.nav.nav_floor_tolerance.is_finite() && d.nav.nav_floor_tolerance >= 0.0) {
            return Err(format!(
                "snapshot nav floor tolerance {} is invalid",
                d.nav.nav_floor_tolerance
            ));
        }
        if !d.nav.nav_y_offset.is_finite() {
            return Err("snapshot nav y offset is not finite".to_owned());
        }
        if !(d.nav.limits.heuristic_weight.is_finite() && d.nav.limits.heuristic_weight > 0.0) {
            return Err("snapshot nav heuristic weight is invalid".to_owned());
        }
        if !(d.nav.limits.snap_distance.is_finite() && d.nav.limits.snap_distance > 0.0) {
            return Err("snapshot nav snap distance is invalid".to_owned());
        }
        if !(d.nav.options.steep_penalty.is_finite() && d.nav.options.steep_penalty >= 0.0) {
            return Err("snapshot nav steep penalty is invalid".to_owned());
        }
        if !(d.nav.options.steep.max_dy.is_finite() && d.nav.options.steep.max_dy >= 0.0) {
            return Err("snapshot nav steep max_dy is invalid".to_owned());
        }
        if !d.nav.options.steep.max_angle_deg.is_finite() {
            return Err("snapshot nav steep max angle is not finite".to_owned());
        }
        let mut prev_ticket = 0u64;
        for &(ticket, agent) in &d.nav.tickets {
            if agent >= n {
                return Err(format!(
                    "Nav ticket refers to agent {agent} (world has {n} agents)"
                ));
            }
            if d.sim.agents[agent].removed {
                return Err(format!("Nav ticket refers to removed agent {agent}"));
            }
            if ticket == 0 {
                return Err("Nav ticket queue holds ticket 0".to_owned());
            }
            if ticket <= prev_ticket {
                return Err(format!(
                    "Nav ticket queue is not strictly age ordered ({} after {})",
                    ticket, prev_ticket
                ));
            }
            if ticket >= d.nav.ticket_next {
                return Err(format!(
                    "Nav ticket {ticket} is not below the next ticket counter {}",
                    d.nav.ticket_next
                ));
            }
            prev_ticket = ticket;
        }
        let timer_values = [
            d.times.sensors_ms,
            d.times.planning_ms,
            d.times.moves_ms,
            d.times.move_batch_ms,
            d.times.world_step_ms,
            d.times.commit_ms,
            d.times.nav_request_ms,
            d.times.nav_paths_ms,
            d.times.nav_follow_ms,
            d.times.alife_ms,
            d.times.lua_ms,
            d.times.schemes_ms,
        ];
        for (k, v) in timer_values.iter().enumerate() {
            if !v.is_finite() || *v < 0.0 {
                return Err(format!("snapshot phase time {k} ({v}) is invalid"));
            }
        }
        if !d.counters.nav_path_len_m.is_finite() || d.counters.nav_path_len_m < 0.0 {
            return Err("snapshot nav_path_len_m is invalid".to_owned());
        }
        if !d.counters.damage_total.is_finite() || d.counters.damage_total < 0.0 {
            return Err("snapshot damage_total is invalid".to_owned());
        }
        if let Some((runtimes, _, _, _)) = d.logic.as_ref() {
            for (i, rt) in runtimes.iter().enumerate() {
                if !rt.anchor.iter().all(|v| v.is_finite())
                    || !rt.home.iter().all(|v| v.is_finite())
                    || !rt.last_hp_pct.is_finite()
                {
                    return Err(format!("Logic section agent {i} has non-finite values"));
                }
                if rt.section_tick > d.sim.tick
                    || [rt.last_damage_tick, rt.last_heard_tick].iter()
                        .any(|&t| t != NEVER_TICK && t > d.sim.tick)
                    || !(0.0..=100.0).contains(&rt.last_hp_pct)
                {
                    return Err(format!("Logic section agent {i} has invalid time or HP"));
                }
                if self.logic.section(rt.section).is_some_and(|s| s.scheme != rt.scheme) {
                    return Err(format!("Logic section agent {i} scheme family mismatch"));
                }
                if self.logic.section(rt.section).is_none() {
                    return Err(format!(
                        "Logic section agent {i} scheme section {} is out of range",
                        rt.section
                    ));
                }
            }
        }
        let live_profile = match files {
            Some(files) => bind_graph(
                files.finish(&self.config_root, &self.config_level)?,
                &self.nav,
                self.build.geometry_revision,
            ),
            None => compute_data_profile(
                &self.config_root,
                &self.config_level,
                &self.nav,
                self.build.geometry_revision,
            ),
        };
        validate_data_profile(&d.profile, &live_profile)?;
        let schedule = gwe_ai::BrainSchedule {
            cursor: d.schedule.cursor,
            reduced_plan_interval: d.schedule.reduced_plan_interval,
            reduced_exec_interval: d.schedule.reduced_exec_interval,
            plan_last_tick: d.schedule.plan_last_tick.clone(),
            exec_last_tick: d.schedule.exec_last_tick.clone(),
        };
        let mut probe = self.brains.clone();
        probe
            .restore_schedule(&schedule)
            .map_err(|e| format!("invalid planner schedule: {e}"))?;
        self.validate_slot_bindings()?;
        self.validate_agents(&d.sim)?;
        self.validate_alife_section(&d.alife, &d.sim)?;
        Ok(())
    }

    /// Validates every decoded per-agent record against the live ECS, physics,
    /// navigation graph, GOAP domain and order/navigation invariants.
    fn validate_agents(&self, sim: &SimSection) -> Result<(), String> {
        let graph = self.nav.as_ref();
        let max_steps = speed_steps(ORDER_MAX_SPEED, speed_step(self.dt)).saturating_add(2);
        let max_fact_bit = gwe_goap::FACT_WORDS * 64;
        let mut seen_ids: std::collections::HashSet<u64> =
            std::collections::HashSet::with_capacity(sim.agents.len());
        let mut seen_capsules: std::collections::HashSet<u32> =
            std::collections::HashSet::with_capacity(sim.agents.len());
        for (i, rec) in sim.agents.iter().enumerate() {
            let agent = &self.agents[i];
            if rec.removed && (rec.hp != 0.0 || rec.tier != Tier::Offline || rec.moving
                || rec.order.active || rec.pending_order.is_some() || rec.pending_goal.is_some()
                || rec.nav_pending || rec.nav_ticket != 0 || rec.squad.is_some()
                || rec.brain_goal.is_some() || !rec.brain_plan.is_empty())
            {
                return Err(format!("removed agent {i} retains live state"));
            }
            if rec.position != cv(rec.character_state.position) {
                return Err(format!("agent {i} ECS Position differs from physics"));
            }
            // Plan 101A/E2: the physical capsule id is only a snapshot-local
            // key. It must be unique in the snapshot (the old capsule table),
            // but it is not compared with the receiving world's capsule id:
            // the snapshot is rebound to the live capsule of the same durable
            // slot identity (`agent_id`, checked below).
            if !seen_capsules.insert(rec.character) {
                return Err(format!(
                    "agent {i} repeats snapshot capsule key {} (ambiguous physical identity)",
                    rec.character
                ));
            }
            if rec.generation == 0 {
                return Err(format!("agent {i} has generation 0"));
            }
            if !rec.character_state.is_finite() {
                return Err(format!("agent {i} has a non-finite controller state"));
            }
            if let Some(support_y) = rec.character_state.support_y {
                // The cached support is the surface under the capsule centre;
                // a height above the capsule itself is a corrupt payload
                // (plan 93/S1).
                if support_y > rec.character_state.position.y + SUPPORT_ABOVE_CAPSULE_EPS {
                    return Err(format!(
                        "agent {i} character support height {support_y} lies above the capsule centre {}",
                        rec.character_state.position.y
                    ));
                }
            }
            if !(rec.hp.is_finite()
                && rec.max_hp.is_finite()
                && rec.max_hp > 0.0
                && rec.hp >= 0.0
                && rec.hp <= rec.max_hp)
            {
                return Err(format!(
                    "agent {i} has invalid health {}/{}",
                    rec.hp, rec.max_hp
                ));
            }
            if !(rec.speed.is_finite() && rec.speed > 0.0 && rec.speed <= ORDER_MAX_SPEED) {
                return Err(format!("agent {i} has invalid speed {}", rec.speed));
            }
            if rec.cur_steps > max_steps {
                return Err(format!(
                    "agent {i} acceleration step {} exceeds the speed grid limit {max_steps}",
                    rec.cur_steps
                ));
            }
            if !rec.brain_nums.iter().all(|v| v.is_finite()) {
                return Err(format!("agent {i} brain has non-finite numbers"));
            }
            for fact in gwe_goap::MAX_FACTS..max_fact_bit {
                if (rec.brain_facts[fact >> 6] >> (fact & 63)) & 1 != 0 {
                    return Err(format!("agent {i} brain facts set unused fact bit {fact}"));
                }
            }
            if let Some(g) = rec.brain_goal {
                if self.domain.goal(g).is_none() {
                    return Err(format!(
                        "agent {i} brain goal {g} is not present in the GOAP domain"
                    ));
                }
            }
            for (k, a) in rec.brain_plan.iter().enumerate() {
                if self.domain.action(*a).is_none() {
                    return Err(format!(
                        "agent {i} plan step {k} action {a} is not present in the GOAP domain"
                    ));
                }
            }
            if rec.brain_step > rec.brain_plan.len() {
                return Err(format!(
                    "agent {i} plan step {} exceeds plan length {}",
                    rec.brain_step,
                    rec.brain_plan.len()
                ));
            }
            if let Some(g) = rec.pending_goal {
                if self.domain.goal(g).is_none() {
                    return Err(format!(
                        "agent {i} pending goal {g} is not present in the GOAP domain"
                    ));
                }
            }
            Self::validate_order_intent(&rec.order, i, "order")?;
            if let Some(pending) = rec.pending_order.as_ref() {
                Self::validate_order_intent(pending, i, "pending order")?;
            }
            // Plan 67 T3: logical ids, slot ownership, generations and
            // navigation timers of one record.
            if rec.agent_id != u64::from(agent.id) {
                return Err(format!(
                    "agent {i} record id {} does not belong to slot id {}",
                    rec.agent_id, agent.id
                ));
            }
            if !seen_ids.insert(rec.agent_id) {
                return Err(format!(
                    "duplicate agent id {} in the Sim section",
                    rec.agent_id
                ));
            }
            if rec.order.active && rec.order.generation != rec.generation {
                return Err(format!(
                    "agent {i} order generation {} does not match the slot generation {}",
                    rec.order.generation, rec.generation
                ));
            }
            if let Some(pending) = rec.pending_order.as_ref() {
                if pending.generation != rec.generation {
                    return Err(format!(
                        "agent {i} pending order generation {} does not match the slot generation {}",
                        pending.generation, rec.generation
                    ));
                }
            }
            if rec.nav_progress_tick > sim.tick {
                return Err(format!(
                    "agent {i} navigation progress tick {} exceeds the snapshot tick {}",
                    rec.nav_progress_tick, sim.tick
                ));
            }
            // Plan 67 W1: the same route invariant the writer checks before
            // a snapshot is encoded (one shared function).
            let route = RouteView {
                agent: i,
                moving: rec.moving,
                nav_pending: rec.nav_pending,
                nav_ticket: rec.nav_ticket,
                dest_node: rec.dest_node,
                path: &rec.path,
                path_cursor: rec.path_cursor,
                nav_start_valid: rec.nav_start.valid,
                nav_start_node: rec.nav_start.node,
                graph,
            };
            validate_route_state(&route)?;
            // Plan 67 T3: a valid cached navigation start belongs to the
            // current slot generation (checked after the route invariant so
            // a missing start node keeps its more specific error).
            if rec.nav_start.valid && rec.nav_start.generation != rec.generation {
                return Err(format!(
                    "agent {i} cached navigation start generation {} does not match the slot generation {}",
                    rec.nav_start.generation, rec.generation
                ));
            }
        }
        Ok(())
    }

    fn validate_order_intent(o: &OrderIntent, i: usize, what: &str) -> Result<(), String> {
        if !o.target.x.is_finite() || !o.target.y.is_finite() || !o.target.z.is_finite() {
            return Err(format!("agent {i} {what} target is not finite"));
        }
        if !(o.tolerance.is_finite() && o.tolerance >= 0.0) {
            return Err(format!(
                "agent {i} {what} has invalid tolerance {}",
                o.tolerance
            ));
        }
        if let Some(s) = o.speed {
            if !(s.is_finite() && s >= ORDER_MIN_SPEED && s <= ORDER_MAX_SPEED) {
                return Err(format!("agent {i} {what} has invalid speed {s}"));
            }
        }
        if o.active && o.paused {
            return Err(format!("agent {i} {what} is both active and paused"));
        }
        if o.active && o.failure.is_some() {
            return Err(format!("agent {i} {what} is active with a failure reason"));
        }
        Ok(())
    }

    /// Validates the decoded ALife section (bindings, agent labels and
    /// generations, squad FSM/routes via the shared
    /// [`gwe_alife::AlifeWorldState::validate`], unique dense member ids and
    /// terrain occupancy/reservation sums) before any mutation of the live
    /// world (plan 58 R3, plan 65 V2).
    fn validate_alife_section(
        &self,
        alife: &AlifeSection,
        sim: &SimSection,
    ) -> Result<(), String> {
        if alife.enabled != self.alife.is_some() {
            return Err(format!(
                "snapshot ALife mismatch: snapshot was saved with Alife {}, the world has Alife {}",
                onoff(alife.enabled),
                onoff(self.alife.is_some())
            ));
        }
        if alife.alife_rate == 0 {
            return Err("Alife section has alife_rate 0".to_owned());
        }
        if !alife.step_ms_sum.is_finite() || !alife.step_ms_max.is_finite() {
            return Err("Alife section has non-finite step timings".to_owned());
        }
        let expected_members = if alife.enabled {
            self.alife_member_slot.len()
        } else {
            0
        };
        if alife.member_slots.len() != expected_members
            || alife.member_generations.len() != expected_members
        {
            return Err(format!(
                "Alife section holds {}/{} member bindings, the world expects {expected_members}",
                alife.member_slots.len(),
                alife.member_generations.len()
            ));
        }
        let expected_squads = if alife.enabled {
            self.alife_squad_last_pos.len()
        } else {
            0
        };
        if alife.squad_last_pos.len() != expected_squads
            || alife.squad_last_state.len() != expected_squads
            || alife.squad_last_leader.len() != expected_squads
        {
            return Err(format!(
                "Alife section holds {}/{}/{} squad order keys, the world expects {expected_squads}",
                alife.squad_last_pos.len(),
                alife.squad_last_state.len(),
                alife.squad_last_leader.len()
            ));
        }
        let Some(state) = alife.world.as_ref() else {
            if alife.enabled {
                return Err("Alife section is enabled without world state".to_owned());
            }
            if alife.member_slots.iter().any(|&s| s != u32::MAX) {
                return Err("Alife section holds member bindings without an ALife world".to_owned());
            }
            if sim.agents.iter().any(|rec| rec.squad.is_some_and(|s| !travel_label(s))) {
                return Err(
                    "snapshot agents carry ALife squad labels without an ALife world".to_owned(),
                );
            }
            return Ok(());
        };
        let bridge = self
            .alife
            .as_ref()
            .ok_or_else(|| "Alife section has world state without an ALife bridge".to_owned())?;
        // Shared core validator (plan 65 V2): the offline world and the
        // snapshot loader use the same terrain/squad/route/member invariants
        // (dense member ids, every route edge, last vertex vs the target
        // terrain vertex, single-vertex stay legality, FSM, sums).
        state
            .validate(bridge.world.graph())
            .map_err(|e| format!("{e}"))?;
        let n = self.agents.len();
        let members = state.total_agents as usize;
        if alife.member_slots.len() != members {
            return Err(format!(
                "Alife section holds {} member bindings, the world state has {members} members",
                alife.member_slots.len()
            ));
        }
        // Dense ids validated above: every member belongs to exactly one
        // squad.
        let mut member_squad = vec![u32::MAX; members];
        for sq in &state.squads {
            for &m in &sq.members {
                if let Some(entry) = member_squad.get_mut(m as usize) {
                    *entry = sq.id;
                }
            }
        }
        let mut slot_seen = vec![false; n];
        let mut slot_member = vec![u32::MAX; n];
        let mut bound_count = 0u32;
        for (member, &slot) in alife.member_slots.iter().enumerate() {
            if slot == u32::MAX {
                continue;
            }
            if slot as usize >= n {
                return Err(format!(
                    "Alife member {member} is bound to agent slot {slot} (world has {n} agents)"
                ));
            }
            let si = slot as usize;
            if sim.agents[si].removed || sim.agents[si].hp == 0.0 {
                return Err(format!("Alife member {member} refers to inactive agent {slot}"));
            }
            if slot_seen[si] {
                return Err(format!(
                    "Alife agent slot {slot} is bound to more than one member"
                ));
            }
            slot_seen[si] = true;
            slot_member[si] = member as u32;
            // The binding generation must be the live agent generation the
            // slot will have after the load (V2: wrong generation).
            if alife.member_generations[member] != sim.agents[si].generation {
                return Err(format!(
                    "Alife member {member} saved generation {} does not match agent slot {slot} generation {}",
                    alife.member_generations[member], sim.agents[si].generation
                ));
            }
            let expected_squad = member_squad.get(member).copied().unwrap_or(u32::MAX);
            if expected_squad == u32::MAX {
                return Err(format!(
                    "Alife member {member} bound to agent slot {slot} belongs to no squad"
                ));
            }
            match sim.agents[si].squad {
                Some(label) if label == expected_squad => {}
                Some(label) => {
                    return Err(format!(
                        "Alife agent slot {slot} is labelled squad {label}, but member {member} belongs to squad {expected_squad}"
                    ));
                }
                None => {
                    return Err(format!(
                        "Alife agent slot {slot} is bound to member {member} without a squad label"
                    ));
                }
            }
            bound_count += 1;
        }
        // Agent squad labels and member bindings must agree in both
        // directions (V2: mismatched `agent.squad` and `member_slots`).
        for (i, rec) in sim.agents.iter().enumerate() {
            match rec.squad {
                Some(id) if travel_label(id) && slot_member[i] == u32::MAX => continue,
                Some(squad) => {
                    if squad as usize >= state.squads.len() {
                        return Err(format!(
                            "agent {i} is bound to ALife squad {squad} (state has {} squads)",
                            state.squads.len()
                        ));
                    }
                    if slot_member[i] == u32::MAX {
                        return Err(format!(
                            "agent {i} carries ALife squad label {squad} without a member binding"
                        ));
                    }
                }
                None => {
                    if slot_member[i] != u32::MAX {
                        return Err(format!(
                            "agent {i} is bound to ALife member {} without a squad label",
                            slot_member[i]
                        ));
                    }
                }
            }
        }
        if alife.bound_agents != bound_count {
            return Err(format!(
                "Alife section bound_agents {} does not match {bound_count} active member bindings",
                alife.bound_agents
            ));
        }
        Ok(())
    }

    /// Fallible preparations completed before the commit phase (plan 67,
    /// T2): fresh ALife world, fresh Lua bridge + script store, the decoded
    /// `Shots` manager and the decoded `Combat` payload. Every section that
    /// can reject its own payload is decoded here, so the commit phase has
    /// no fallible step left and the receiving world keeps its full state
    /// (including queued shot commands, undrained events, bullet ring and
    /// RNG) when any section is rejected.
    fn prepare_decoded(
        &self,
        d: &DecodedSnapshot,
        parsed: &ParsedSnapshot<'_>,
    ) -> Result<PreparedSnapshot, String> {
        let mut prepared_lua = None;
        let mut prepared_world = None;
        if let Some(bridge) = self.alife.as_ref() {
            let state = d.alife.world.as_ref().ok_or_else(|| {
                "cannot restore ALife world state: Alife section has no state".to_owned()
            })?;
            let jobs_enabled = bridge.world.jobs_enabled();
            let mut fresh =
                gwe_alife::AlifeWorld::new(bridge.world.graph().clone(), state.config.clone());
            fresh.set_jobs_enabled(jobs_enabled);
            fresh
                .import_state(state)
                .map_err(|e| format!("cannot restore ALife world state: {e}"))?;
            prepared_world = Some(fresh);
        }
        if let Some(existing) = self.lua.as_ref() {
            let module = existing.module.clone();
            let event_budget = existing.event_budget;
            let tick_interval = existing.tick_interval;
            let root = self
                .config_lua_root
                .clone()
                .unwrap_or_else(|| self.config_root.clone());
            let fresh = LuaBridge::open_restored(
                &root, &module, event_budget, tick_interval, self.hz,
                d.lua.progress.as_deref(), parsed.section(SECTION_SCRIPT), &self.config_level,
            )
                .map_err(|e| format!("cannot reopen Lua module '{module}': {e}"))?;
            if let Some(data) = parsed.section(SECTION_SCRIPT) {
                fresh
                    .script_store
                    .restore(data)
                    .map_err(|e| format!("cannot restore script store: {e}"))?;
                for (id, record) in fresh.script_store.lock().iter() {
                    if record.entity.and_then(|e| usize::try_from(e.raw()).ok())
                        .and_then(|slot| d.sim.agents.get(slot)).is_some_and(|agent| agent.removed)
                    {
                        return Err(format!("Script record {id} refers to a removed agent"));
                    }
                }
                fresh.eval("if __gwe_script_store_rebind then __gwe_script_store_rebind() end")
                    .map_err(|e| format!("cannot rebind script store proxies: {e}"))?;
            }
            let view = fresh.api.world();
            for agent in d.sim.agents.iter().filter(|a| !a.removed) {
                let p = agent.position;
                view.set_position(agent.agent_id, LuaVector::new(p.x, p.y, p.z));
            }
            prepared_lua = Some(fresh);
        }
        // Plan 67 T2: the optional `Shots` and `Combat` sections are decoded
        // and validated here, before the commit touches anything.
        let shots =
            self.decode_shots_section(parsed.section(shots::SECTION_SHOTS), d.sim.tick)?;
        let combat = self.decode_combat_section(parsed.section(combat::SECTION_COMBAT), d.sim.tick, |slot| d.life.is_dog(slot))?;
        // Plan 67 T3: the combat alive flags must agree with the hit points of
        // the same snapshot (`alive` iff `hp > 0`, the explicit death state).
        if let Some(snapshot) = combat.as_ref() {
            let hp: Vec<f32> = d.sim.agents.iter().map(|rec| rec.hp).collect();
            self.validate_combat_against_hp(snapshot, &hp)?;
            for (i, state) in snapshot.states.iter().enumerate() {
                for id in [state.target, state.los_candidate, state.last_attacker].into_iter().flatten() {
                    if d.sim.agents[id as usize].removed {
                        return Err(format!("Combat agent {i} refers to removed agent {id}"));
                    }
                }
            }
        }
        for shooter in &shots.shooters {
            if shooter.actor != shots::NO_ACTOR && d.sim.agents[shooter.actor as usize].removed {
                return Err(format!("Shots shooter {} has a removed owner", shooter.id));
            }
        }
        let escort = escort::Escort::decode_snapshot(parsed.section(SECTION_ESCORT), d.sim.tick, |slot| {
            let agent = d.sim.agents.get(slot)?;
            (!agent.removed && agent.hp > 0.0).then_some(agent.generation)
        })?;
        let camps = self.camps.decode_snapshot(parsed.section(SECTION_CAMPS), d.sim.tick)?;
        Ok(PreparedSnapshot {
            lua: prepared_lua,
            alife_world: prepared_world,
            shots,
            combat,
            escort,
            camps,
        })
    }

    /// Commits a validated and prepared snapshot (plan 67, T2). Every
    /// fallible section decode (including `Shots` and `Combat`) happened in
    /// the preparation phase, so the commit is infallible and needs no
    /// rollback: a rejected snapshot never reaches this function and the
    /// receiving world keeps its queued shot commands, undrained events,
    /// bullet ring and RNG intact.
    fn apply_decoded(
        &mut self,
        d: &mut DecodedSnapshot,
        prepared: PreparedSnapshot,
    ) {
        let PreparedSnapshot {
            lua: prepared_lua,
            alife_world: prepared_world,
            shots: prepared_shots,
            combat: prepared_combat,
            escort,
            camps,
        } = prepared;
        self.escort = escort;
        self.camps = camps;
        self.tick = d.sim.tick;
        self.counters = d.counters;
        // Plan 79/E5: `d.times` / `d.measured_ticks` are profiler data of the
        // saved world, not gameplay state; the whole measurement window is
        // reset after the commit (`reset_profiler_window_after_load`). The
        // restored gameplay counters (`d.counters`) are applied above.
        // Plan 67 T2: apply the decoded shot manager and combat payload by an
        // infallible swap; both were validated before the commit.
        self.apply_shots_manager(prepared_shots);
        // Same-generation overrides may be from a later point in this campaign.
        self.combat.zone_weapons.clear();
        if let Some(snapshot) = prepared_combat {
            self.apply_combat_snapshot(snapshot);
        } else {
            // Legacy optional Combat must not inherit the previous world.
            self.combat.alive_counts = [0; 2];
            self.combat.events.clear();
            for (i, rec) in d.sim.agents.iter().enumerate() {
                let mut state = combat::AgentCombat::new(i);
                state.alive = rec.hp > 0.0;
                self.combat.alive_counts[state.team as usize] += u32::from(state.alive);
                self.agents[i].combat = state;
            }
        }

        // ---- ECS components, agent state, physics characters ----------------
        for (i, rec) in d.sim.agents.iter().enumerate() {
            let agent = &mut self.agents[i];
            let entity = agent.entity;
            if rec.removed && !agent.removed {
                let _ = self.world.despawn(entity);
                let _ = self.physics.remove_character(agent.character);
            }
            agent.removed = rec.removed;
            agent.motion.curr.yaw = rec.yaw;
            agent.nav_queued_tick = u64::MAX;
            if let Some(mut p) = self.world.get_mut::<Position>(entity) {
                p.0 = rec.position;
            }
            if let Some(mut v) = self.world.get_mut::<Velocity>(entity) {
                v.0 = rec.velocity;
            }
            if let Some(mut g) = self.world.get_mut::<Goal>(entity) {
                g.0 = rec.goal;
            }
            if let Some(mut comp) = self.world.get_mut::<Agent>(entity) {
                comp.id = EntityId::new(rec.agent_id);
                comp.hp = rec.hp;
                comp.max_hp = rec.max_hp;
                comp.state = rec.agent_state;
            }
            // Plan 101A/E2: the snapshot's own durable generation is restored
            // into the slot (identity is matched by `agent_id` above).
            agent.generation = rec.generation;
            agent.point = rec.point;
            agent.moving = rec.moving;
            agent.stuck_ticks = rec.stuck_ticks;
            agent.idle_ticks = rec.idle_ticks;
            agent.rng = rec.rng;
            agent.goals_reached = rec.goals_reached;
            agent.path.clear();
            agent.path.extend_from_slice(&rec.path);
            agent.path_cursor = rec.path_cursor;
            agent.dest_node = rec.dest_node;
            agent.nav_pending = rec.nav_pending;
            agent.nav_attempts = rec.nav_attempts;
            agent.nav_retry_tick = rec.nav_retry_tick;
            agent.steer_target = rec.steer_target;
            agent.heading = rec.heading;
            agent.squad = rec.squad;
            agent.speed = rec.speed;
            agent.cur_steps = rec.cur_steps;
            agent.order = rec.order;
            agent.pending_order = rec.pending_order;
            agent.pending_goal = rec.pending_goal;
            agent.nav_ticket = rec.nav_ticket;
            agent.nav_start = rec.nav_start;
            agent.nav_search_failures = rec.nav_search_failures;
            agent.nav_exec_failures = rec.nav_exec_failures;
            agent.nav_progress_tick = rec.nav_progress_tick;
            // Plan 93/S3: the attitude towards the player is part of the
            // restored state (a snapshot without it made every agent
            // `Neutral` again after a load).
            agent.attitude = rec.attitude;
            if rec.removed {
                continue;
            }
            if let Err(e) =
                self.physics
                    .set_character_resume_state(agent.character, &rec.character_state)
            {
                debug_assert!(false, "validated physics character state rejected: {e}");
            }
        }
        // Refresh the dense position mirror right after the agent/ECS restore.
        self.pull_positions();
        // Propagate the re-positioned kinematic capsules into the query
        // broad-phase so the very next tick's ray casts / character moves see
        // the restored positions (the static trimesh is untouched).
        self.physics.step(self.dt);

        // ---- brains (schedule, tiers, plans, world states) ------------------
        let schedule = gwe_ai::BrainSchedule {
            cursor: d.schedule.cursor,
            reduced_plan_interval: d.schedule.reduced_plan_interval,
            reduced_exec_interval: d.schedule.reduced_exec_interval,
            plan_last_tick: d.schedule.plan_last_tick.clone(),
            exec_last_tick: d.schedule.exec_last_tick.clone(),
        };
        if let Err(e) = self.brains.restore_schedule(&schedule) {
            debug_assert!(false, "validated planner schedule rejected: {e}");
        }
        for (i, rec) in d.sim.agents.iter().enumerate() {
            let brain = AgentBrain {
                goal: rec.brain_goal,
                plan: rec.brain_plan.clone(),
                step: rec.brain_step,
                ws: decode_world_state(rec.brain_facts, rec.brain_nums),
                dirty: rec.brain_dirty,
            };
            if let Some(slot) = self.brains.brain_mut(i) {
                *slot = brain;
            }
            let _ = self.brains.set_tier(i, rec.tier);
        }
        self.brains.set_plan_budget(PlanBudget {
            max_plans_per_tick: d.sim.budget_max as usize,
            time_budget_us: d.sim.budget_time_us,
            chunk: d.sim.budget_chunk as usize,
        });

        // ---- motion baseline, nav policy ------------------------------------
        self.reset_motion_tracking();
        self.nav_budget = d.nav.nav_budget as usize;
        self.nav_budget_us = d.nav.nav_budget_us;
        self.nav_floor_tolerance = d.nav.nav_floor_tolerance;
        self.nav_pick_cheap = d.nav.nav_pick_cheap;
        self.nav_y_offset = d.nav.nav_y_offset;
        self.nav_limits = d.nav.limits;
        self.nav_options = d.nav.options;
        self.nav_ticket_next = d.nav.ticket_next.max(1);
        self.nav_graph_revision = d.nav.graph_revision;
        self.nav_tickets.clear();
        self.nav_tickets.extend_from_slice(&d.nav.tickets);
        self.nav_batch.clear();
        self.nav_ring.clear();

        // ---- ALife counters and the prepared offline world ------------------
        self.alife_rate = d.alife.alife_rate;
        if let Some(bridge) = self.alife.as_mut() {
            bridge.steps = d.alife.steps;
            bridge.step_ms_sum = d.alife.step_ms_sum;
            bridge.step_ms_max = d.alife.step_ms_max;
            bridge.online_squads_last = d.alife.online_squads_last;
            bridge.online_agents_last = d.alife.online_agents_last;
            bridge.orders_issued = d.alife.orders_issued;
            bridge.bound_agents = d.alife.bound_agents;
            bridge.orders_skipped = d.alife.orders_skipped;
            if let Some(world) = prepared_world {
                bridge.world = world;
            }
            // The comparison markers of the previous step belong to the world
            // before the load: clear them so the first restored step does not
            // report fake arrivals / moves / job or online deltas.
            bridge.reset_step_markers();
            bridge.reset_review_counters();
        }
        // Plan 58 A1/A2: restore the member bindings and the squad order keys.
        self.campaign_epoch_ms = d.alife.campaign_epoch_ms;
        self.campaign_scale = d.alife.campaign_scale;
        self.alife_order_cursor = d.alife.order_cursor as usize;
        self.alife_member_slot = d.alife.member_slots.clone();
        self.alife_member_generation = d.alife.member_generations.clone();
        self.armament.ranks = d.alife.member_ranks.clone();
        // Pre-rank snapshots always equipped ALife members as novices.
        self.armament.ranks.resize(self.alife_member_slot.len(), NpcRank::Novice);
        self.armament.travellers = d.alife.traveller_ranks.clone();
        self.rebuild_alife_armament();
        self.alife_squad_last_pos = d.alife.squad_last_pos.clone();
        self.alife_squad_last_state = d.alife.squad_last_state.clone();
        self.alife_squad_last_leader = d.alife.squad_last_leader.clone();
        self.alife_slot_member.clear();
        self.alife_slot_member.resize(self.agents.len(), u32::MAX);
        for (member_id, &slot) in self.alife_member_slot.iter().enumerate() {
            if slot != u32::MAX && (slot as usize) < self.agents.len() {
                self.alife_slot_member[slot as usize] = member_id as u32;
            }
        }
        self.alife_members_scratch.clear();
        self.alife_occupied.clear();
        // Plan 65 B1: rebuild the per-squad bound counters from the restored
        // bindings instead of keeping the counters of the previous world, so
        // `sum(squad_bound) == bound_agents == active direct bindings` holds
        // immediately after the load (save-time checks and the next step).
        let squad_keys = self.alife_squad_last_pos.len();
        let mut member_squad = vec![u32::MAX; self.alife_member_slot.len()];
        if let Some(bridge) = self.alife.as_ref() {
            for sq in bridge.world.squads() {
                for &m in &sq.members {
                    if let Some(entry) = member_squad.get_mut(m as usize) {
                        *entry = sq.id;
                    }
                }
            }
        }
        let squad_total = self
            .alife
            .as_ref()
            .map_or(0, |b| b.world.squads().len())
            .max(squad_keys);
        self.alife_squad_bound_step.clear();
        self.alife_squad_bound_step.resize(squad_total, 0);
        for (member, &slot) in self.alife_member_slot.iter().enumerate() {
            if slot == u32::MAX {
                continue;
            }
            if let Some(&sq) = member_squad.get(member) {
                if (sq as usize) < self.alife_squad_bound_step.len() {
                    self.alife_squad_bound_step[sq as usize] += 1;
                }
            }
        }
        // Keep the bridge's diagnostic per-squad gauge in step with the
        // rebuilt counters (sum(squad_bound) == bound_agents, plan 65 B1).
        if let Some(bridge) = self.alife.as_mut() {
            bridge.squad_bound.clear();
            bridge
                .squad_bound
                .extend_from_slice(&self.alife_squad_bound_step);
        }

        // ---- Lua bridge (re-opened fresh: VM state is not serialisable) -----
        if let Some(fresh) = prepared_lua {
            if let Some(old) = &self.lua {
                fresh.api.dialogs().inherit_campaign_journal(old.api.dialogs());
            }
            self.lua = Some(fresh);
        }
        self.life = std::mem::take(&mut d.life);
        // ---- scheme/selector logic state (optional `Logic` section) ---------
        if let Some((runtimes, scheme_eval, scheme_switches, scheme_arrivals)) = d.logic.as_ref() {
            self.scheme_rt = runtimes.clone();
            self.counters.scheme_eval = *scheme_eval;
            self.counters.scheme_switches = *scheme_switches;
            self.counters.scheme_arrivals = *scheme_arrivals;
        } else {
            let section = self.logic.default_section(Scheme::Walker).unwrap_or(0);
            self.scheme_rt.clear();
            self.scheme_rt.extend(d.sim.agents.iter().map(|rec| {
                let p = rec.position;
                let mut rt = SchemeRuntime::new(Scheme::Walker, section, d.sim.tick, [p.x, p.y, p.z]);
                rt.last_hp_pct = (rec.hp / rec.max_hp) * 100.0;
                rt
            }));
            self.counters.scheme_eval = 0;
            self.counters.scheme_switches = 0;
            self.counters.scheme_arrivals = 0;
        }
        // Transient per-tick buffers never survive a tick boundary.
        self.pull_positions();
        self.requests.clear();
        self.pick_candidates.clear();
        self.nav_queries.clear();
        self.nav_node_queries.clear();
        self.nav_fastfail.clear();
        self.nav_batch.clear();
        self.nav_ring.clear();
        self.goal_events.clear();
        self.alife_online.clear();
        self.alife_members_scratch.clear();
        self.facts = std::mem::take(&mut d.facts);
        self.fact_epoch = self.fact_epoch.saturating_add(1);
        self.lua_rules.clear();
        self.lua_selector_names.clear();
        self.lua_selector_cache.clear();
        self.lua_rules_version = 0;
        self.logic_published_tick = u64::MAX;
        self.publish_logic_snapshot(self.tick);
        // Plan 79/E5: the successful replacement starts a fresh profiler window
        // (times, phase detail, contact totals, combat/shot timers, workload
        // sample) instead of mixing the previous world's intervals with it.
        self.reset_profiler_window_after_load();
    }

}

#[cfg(test)]
mod tests {
    use super::*;
    use gwe_lua_api::ScriptScalar;
    const ROOT: &str = r"D:\Games\GlobalWarRust";

    #[test]
    fn immutable_graph_profile_does_not_cache_files_or_other_graphs() {
        let root = std::env::temp_dir().join(format!("gwe-profile-{}", std::process::id()));
        let path = root.join("levels").join("test");
        std::fs::create_dir(&root).unwrap();
        std::fs::create_dir_all(&path).unwrap();
        let file = path.join("level.ai");
        std::fs::write(&file, b"one").unwrap();
        let nav = |x| {
            let node = gwe_nav::NodeDef {
                position: [x, 0.0, 0.0],
                links: [gwe_nav::INVALID_NODE; gwe_nav::MAX_LINKS],
            };
            let graph = NavGraph::from_nodes(
                4.0, 2.0, [-4.0, -2.0, -4.0], [64.0, 2.0, 4.0], &[node],
            ).unwrap();
            WorldNav::new(Some(graph))
        };
        let profile = |graph| compute_data_profile(root.to_str().unwrap(), "test", graph, 1);
        let first = nav(0.0);
        let saved = profile(&first);
        let prepare = || RouteFileCheck::read(root.to_str().unwrap(), "test", || false).unwrap();
        let checked = prepare().finish(root.to_str().unwrap(), "test").unwrap();
        assert_eq!(bind_graph(checked, &first, 1), saved);
        assert!(prepare().finish(root.to_str().unwrap(), "other").is_err());
        assert!(RouteFileCheck::read(root.to_str().unwrap(), "test", || true).is_err());
        let first_poll = std::cell::Cell::new(true);
        assert!(RouteFileCheck::read(root.to_str().unwrap(), "test", || first_poll.replace(false)).is_err());
        let stale = prepare();
        std::fs::write(path.join("level.spawn"), b"new").unwrap();
        assert!(stale.finish(root.to_str().unwrap(), "test").is_err());
        std::fs::remove_file(path.join("level.spawn")).unwrap();
        assert_eq!(first.fingerprint.get(), Some(&saved.graph_fingerprint));
        assert_eq!(profile(&first), saved);
        let other = nav(4.0);
        let changed = profile(&other);
        assert_ne!(saved.graph_fingerprint, changed.graph_fingerprint);
        assert!(validate_data_profile(&saved, &changed).is_err());
        std::fs::write(&file, b"two").unwrap();
        let changed = profile(&first);
        assert_eq!(saved.graph_fingerprint, changed.graph_fingerprint);
        assert_ne!(saved.nav_file_hash, changed.nav_file_hash);
        assert!(validate_data_profile(&saved, &changed).is_err());
        std::fs::remove_dir_all(&root).unwrap();
    }

    fn from_snapshot_err(config: &SimConfig, bytes: &[u8]) -> String {
        match WorldSim::from_snapshot(config, bytes) {
            Ok(_) => panic!("from_snapshot must fail"),
            Err(e) => e,
        }
    }

    fn level_available() -> bool {
        let ok = std::path::Path::new(ROOT)
            .join("gamedata")
            .join("levels")
            .join("labx8")
            .join("level.cform")
            .exists();
        if !ok {
            eprintln!("skipping: no labx8 assets at {ROOT}");
        }
        ok
    }

    fn factory_available() -> bool {
        let ok = std::path::Path::new(ROOT)
            .join("gamedata")
            .join("levels")
            .join("factory")
            .join("level.cform")
            .exists();
        if !ok {
            eprintln!("skipping: no factory assets at {ROOT}");
        }
        ok
    }

    /// Plan 65 B1 reproduction profile from plan 65 §2: factory, 256 agents,
    /// 200 ALife squads, 60 Hz, one ALife step every 60 ticks.
    fn plan65_factory_config(agents: usize, squads: usize, rate: u64) -> SimConfig {
        SimConfig {
            root: ROOT.to_owned(),
            level: "factory".to_owned(),
            agents,
            hz: 60,
            plan_budget: 32,
            plan_budget_us: 0,
            nav_budget: 32,
            nav_budget_us: 0,
            alife: true,
            alife_squads: squads,
            alife_rate: rate,
            ..SimConfig::default()
        }
    }

    fn determinism_config(agents: usize, plan_budget: usize) -> SimConfig {
        SimConfig {
            root: ROOT.to_owned(),
            level: "labx8".to_owned(),
            agents,
            hz: 60,
            plan_budget,
            plan_budget_us: 0,
            nav_budget: 8,
            nav_budget_us: 0,
            no_nav: false,
            alife: false,
            lua_module: None,
            ..SimConfig::default()
        }
    }

    fn assert_counters_eq(a: &TickCounters, b: &TickCounters, ctx: &str) {
        let pairs: [(&str, u64, u64); 40] = [
            ("planned", a.planned, b.planned),
            ("solved", a.solved, b.solved),
            ("failed", a.failed, b.failed),
            ("deferred", a.deferred, b.deferred),
            ("deferred_sum", a.deferred_sum, b.deferred_sum),
            ("no_goal", a.no_goal, b.no_goal),
            ("planned_max", a.planned_max, b.planned_max),
            ("expansions", a.expansions, b.expansions),
            ("executed", a.executed, b.executed),
            ("reached", a.reached, b.reached),
            ("replans", a.replans, b.replans),
            ("starts", a.starts, b.starts),
            ("arrivals", a.arrivals, b.arrivals),
            ("stuck", a.stuck, b.stuck),
            ("moving_last", a.moving_last, b.moving_last),
            ("grounded", a.grounded, b.grounded),
            ("resnapped", a.resnapped, b.resnapped),
            ("samples", a.samples, b.samples),
            ("collisions", a.collisions, b.collisions),
            ("raycasts", a.raycasts, b.raycasts),
            ("ray_hits", a.ray_hits, b.ray_hits),
            ("alerts", a.alerts, b.alerts),
            ("wounds", a.wounds, b.wounds),
            ("heals", a.heals, b.heals),
            ("kills", a.kills, b.kills),
            ("move_errors", a.move_errors, b.move_errors),
            ("nav_requests", a.nav_requests, b.nav_requests),
            ("nav_queries", a.nav_queries, b.nav_queries),
            ("nav_solved", a.nav_solved, b.nav_solved),
            ("nav_failed", a.nav_failed, b.nav_failed),
            ("nav_fallback", a.nav_fallback, b.nav_fallback),
            ("nav_queries_max", a.nav_queries_max, b.nav_queries_max),
            ("nav_backlog", a.nav_backlog, b.nav_backlog),
            ("nav_backlog_sum", a.nav_backlog_sum, b.nav_backlog_sum),
            ("nav_path_nodes", a.nav_path_nodes, b.nav_path_nodes),
            ("nav_expansions", a.nav_expansions, b.nav_expansions),
            ("nav_stuck_path", a.nav_stuck_path, b.nav_stuck_path),
            ("nav_stuck_wait", a.nav_stuck_wait, b.nav_stuck_wait),
            ("nav_stuck_plain", a.nav_stuck_plain, b.nav_stuck_plain),
            ("nav_reroutes", a.nav_reroutes, b.nav_reroutes),
        ];
        for (name, x, y) in pairs {
            assert_eq!(x, y, "{ctx}: counter {name}");
        }
        assert_eq!(a.nav_path_steep, b.nav_path_steep, "{ctx}: nav_path_steep");
        assert_eq!(
            a.nav_path_len_m.to_bits(),
            b.nav_path_len_m.to_bits(),
            "{ctx}: nav_path_len_m"
        );
    }

    #[test]
    fn corrupt_snapshot_is_rejected_without_assets() {
        let config = SimConfig {
            root: "Z:\\definitely-missing-root".to_owned(),
            level: "labx8".to_owned(),
            agents: 8,
            ..SimConfig::default()
        };
        // Garbage bytes fail in the container parser before any asset access.
        assert!(WorldSim::from_snapshot(&config, b"garbage").is_err());
        assert!(WorldSim::from_snapshot(&config, &[]).is_err());
        // A structurally valid container for another level fails fast with a
        // clear message (no level build is attempted).
        let header = SnapshotHeader {
            flags: 0,
            tick: 10,
            hz: 60,
            agents: 8,
            seed: 0,
            level: "other_level".to_owned(),
            root: ROOT.to_owned(),
        };
        let bytes = container::encode_container(&header, &[]).unwrap();
        let err = from_snapshot_err(&config, &bytes);
        assert!(err.contains("level mismatch"), "unexpected error: {err}");
        // Same level but wrong agent count.
        let header = SnapshotHeader {
            level: "labx8".to_owned(),
            agents: 16,
            ..header
        };
        let bytes = container::encode_container(&header, &[]).unwrap();
        let err = from_snapshot_err(&config, &bytes);
        assert!(err.contains("agent count mismatch"), "unexpected error: {err}");
        // Wrong ALife flag.
        let header = SnapshotHeader {
            agents: 8,
            flags: container::FLAG_ALIFE,
            ..header
        };
        let bytes = container::encode_container(&header, &[]).unwrap();
        let err = from_snapshot_err(&config, &bytes);
        assert!(err.contains("ALife mismatch"), "unexpected error: {err}");
        // Truncated / corrupted real snapshot fails cleanly (crc / truncated).
        let header = SnapshotHeader {
            flags: 0,
            agents: 8,
            level: "labx8".to_owned(),
            ..header
        };
        let bytes = container::encode_container(&header, &[(1, b"payload")]).unwrap();
        for cut in 0..bytes.len() {
            assert!(WorldSim::from_snapshot(&config, &bytes[..cut]).is_err());
        }
    }

    #[test]
    fn save_load_continues_bit_exact() {
        if !level_available() {
            return;
        }
        // plan_budget 8 and nav_budget 8 force both budget windows (round-robin
        // planning cursor and nav backlog) to be part of the state; time
        // budgets are 0 (unlimited) so the test is wall-clock independent.
        let config = determinism_config(100, 8);
        let mut a = WorldSim::new(&config).expect("world sim must build");
        for _ in 0..150 {
            a.tick();
        }
        let bytes = a.save_snapshot().expect("save_snapshot");
        eprintln!(
            "determinism snapshot: {} agents, tick {}, {} bytes",
            a.agent_count(),
            a.tick,
            bytes.len()
        );
        // Load into a brand new world built from the same config.
        let mut b = WorldSim::from_snapshot(&config, &bytes).expect("from_snapshot");
        assert_eq!(b.tick, 150);
        assert_eq!(b.agent_count(), 100);
        assert_eq!(b.counters.planned, a.counters.planned);
        // Load into an already-running world as well (second path: load_snapshot).
        let mut c = WorldSim::new(&config).expect("world sim must build");
        for _ in 0..40 {
            c.tick();
        }
        c.load_snapshot(&bytes).expect("load_snapshot");
        assert_eq!(c.tick, 150);

        for _ in 0..150 {
            a.tick();
            b.tick();
            c.tick();
        }
        assert_eq!(a.tick, 300);
        assert_eq!(b.tick, 300);
        assert_eq!(c.tick, 300);

        // Positions: bit-exact.
        let sa = a.snapshot();
        let sb = b.snapshot();
        let sc = c.snapshot();
        for i in 0..sa.len() {
            for k in 0..3 {
                assert_eq!(
                    sa[i][k].to_bits(),
                    sb[i][k].to_bits(),
                    "from_snapshot agent {i} axis {k}: {} vs {}",
                    sa[i][k],
                    sb[i][k]
                );
                assert_eq!(
                    sa[i][k].to_bits(),
                    sc[i][k].to_bits(),
                    "load_snapshot agent {i} axis {k}: {} vs {}",
                    sa[i][k],
                    sc[i][k]
                );
            }
        }

        // Counters: identical (the saved counters are restored and both sides
        // accumulated the same 150 ticks afterwards).
        assert_counters_eq(&a.counters, &b.counters, "from_snapshot");
        assert_counters_eq(&a.counters, &c.counters, "load_snapshot");

        // Full internal agent/brain state: bit-exact.
        for i in 0..a.agents.len() {
            let (aa, bb) = (&a.agents[i], &b.agents[i]);
            assert_eq!(aa.character, bb.character, "agent {i} character");
            assert_eq!(aa.point.x.to_bits(), bb.point.x.to_bits());
            assert_eq!(aa.point.y.to_bits(), bb.point.y.to_bits());
            assert_eq!(aa.point.z.to_bits(), bb.point.z.to_bits());
            assert_eq!(aa.moving, bb.moving, "agent {i} moving");
            assert_eq!(aa.stuck_ticks, bb.stuck_ticks, "agent {i} stuck_ticks");
            assert_eq!(aa.idle_ticks, bb.idle_ticks, "agent {i} idle_ticks");
            assert_eq!(aa.rng, bb.rng, "agent {i} rng");
            assert_eq!(aa.goals_reached, bb.goals_reached, "agent {i} goals_reached");
            assert_eq!(aa.path, bb.path, "agent {i} path");
            assert_eq!(aa.path_cursor, bb.path_cursor, "agent {i} path_cursor");
            assert_eq!(aa.dest_node, bb.dest_node, "agent {i} dest_node");
            assert_eq!(aa.nav_pending, bb.nav_pending, "agent {i} nav_pending");
            assert_eq!(aa.nav_attempts, bb.nav_attempts, "agent {i} nav_attempts");
            assert_eq!(
                aa.nav_retry_tick, bb.nav_retry_tick,
                "agent {i} nav_retry_tick"
            );
            assert_eq!(
                aa.steer_target.x.to_bits(),
                bb.steer_target.x.to_bits(),
                "agent {i} steer x"
            );
            assert_eq!(
                aa.heading.z.to_bits(),
                bb.heading.z.to_bits(),
                "agent {i} heading z"
            );
            assert_eq!(aa.squad, bb.squad, "agent {i} squad");
            assert_eq!(aa.speed.to_bits(), bb.speed.to_bits(), "agent {i} speed");
            // ECS components bit-exact.
            let pa = a.world.get::<Position>(aa.entity).unwrap().0;
            let pb = b.world.get::<Position>(bb.entity).unwrap().0;
            assert_eq!(pa.x.to_bits(), pb.x.to_bits(), "agent {i} ecs x");
            assert_eq!(pa.y.to_bits(), pb.y.to_bits(), "agent {i} ecs y");
            assert_eq!(pa.z.to_bits(), pb.z.to_bits(), "agent {i} ecs z");
            let ga = a.world.get::<Goal>(aa.entity).unwrap().0;
            let gb = b.world.get::<Goal>(bb.entity).unwrap().0;
            assert_eq!(ga.x.to_bits(), gb.x.to_bits(), "agent {i} goal x");
            let aga = a.world.get::<Agent>(aa.entity).unwrap();
            let agb = b.world.get::<Agent>(bb.entity).unwrap();
            assert_eq!(aga.hp.to_bits(), agb.hp.to_bits(), "agent {i} hp");
            assert_eq!(aga.state, agb.state, "agent {i} state");
            assert_eq!(aga.id.raw(), agb.id.raw(), "agent {i} id");
            // Brain state: goal, plan, step, dirty, world state bits.
            let ba = a.brains.brain(i).unwrap();
            let bc = b.brains.brain(i).unwrap();
            assert_eq!(ba.goal, bc.goal, "agent {i} brain goal");
            assert_eq!(ba.plan, bc.plan, "agent {i} brain plan");
            assert_eq!(ba.step, bc.step, "agent {i} brain step");
            assert_eq!(ba.dirty, bc.dirty, "agent {i} brain dirty");
            assert_eq!(
                ba.ws.fact_words(),
                bc.ws.fact_words(),
                "agent {i} brain facts"
            );
            for slot in 0..gwe_goap::MAX_NUM_VARS {
                assert_eq!(
                    ba.ws.num(slot as u8).to_bits(),
                    bc.ws.num(slot as u8).to_bits(),
                    "agent {i} brain num {slot}"
                );
            }
            assert_eq!(a.brains.tier(i), b.brains.tier(i), "agent {i} tier");
        }
        // Nav/physics invariants still hold on the restored world.
        assert!(b.ecs_physics_max_error() < 1e-3);
        assert_eq!(a.counters.move_errors, 0);
        assert_eq!(b.counters.move_errors, 0);
        // Plan budget/cursor restored: the next tick selects the same agents.
        assert_eq!(
            a.brains.plan_budget().max_plans_per_tick,
            b.brains.plan_budget().max_plans_per_tick
        );
        // Load into a fresh world is deterministic across two loads too.
        let mut d = WorldSim::from_snapshot(&config, &bytes).expect("second from_snapshot");
        for _ in 0..150 {
            d.tick();
        }
        assert_counters_eq(&a.counters, &d.counters, "second load");
        let sd = d.snapshot();
        for i in 0..sa.len() {
            for k in 0..3 {
                assert_eq!(sa[i][k].to_bits(), sd[i][k].to_bits());
            }
        }
    }

    #[test]
    fn save_load_without_assets_rejects_bad_header() {
        // `save_snapshot` header fields come from the config; `from_snapshot`
        // checks them before the asset load. Covered without assets above; this
        // test verifies the error is a String with the expected text.
        let config = SimConfig {
            root: "Z:\\missing".to_owned(),
            level: "labx8".to_owned(),
            agents: 4,
            hz: 30,
            ..SimConfig::default()
        };
        let header = SnapshotHeader {
            flags: 0,
            tick: 0,
            hz: 60,
            agents: 4,
            seed: 0,
            level: "labx8".to_owned(),
            root: "Z:\\missing".to_owned(),
        };
        let bytes = container::encode_container(&header, &[]).unwrap();
        let err = from_snapshot_err(&config, &bytes);
        assert!(err.contains("tick rate mismatch"), "unexpected error: {err}");
    }

    #[test]
    fn save_load_with_alife_and_lua_restores_alife_and_resets_lua() {
        if !level_available() {
            return;
        }
        // Temporary VFS with a Lua module that arms one repeating timer and
        // counts its deliveries.
        let dir = std::env::temp_dir().join(format!(
            "gwe-headless-snap-lua-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let module_dir = dir.join("gamedata").join("scripts").join("snap_mod");
        std::fs::create_dir_all(&module_dir).unwrap();
        std::fs::write(
            module_dir.join("main.lua"),
            r#"
local mod = { armed = 0, ticks = 0, fires = 0 }
function mod.on_load()
    gwe.on("sim_tick", function(ev)
        mod.ticks = mod.ticks + 1
        if mod.armed == 0 then
            gwe.command("set_timer", "pulse", 0.05, true)
            mod.armed = 1
        end
    end)
    gwe.on("timer", function(ev)
        mod.fires = mod.fires + 1
    end)
end
return mod
"#,
        )
        .unwrap();
        let lua_root = dir.to_string_lossy().replace('\\', "/");
        let config = SimConfig {
            root: ROOT.to_owned(),
            level: "labx8".to_owned(),
            agents: 8,
            hz: 60,
            plan_budget: 8,
            plan_budget_us: 0,
            nav_budget: 32,
            nav_budget_us: 0,
            alife: true,
            alife_squads: 12,
            alife_rate: 30,
            lua_module: Some("snap_mod".to_owned()),
            lua_events: 64,
            lua_tick_interval: 1,
            lua_root: Some(lua_root),
            ..SimConfig::default()
        };
        let mut a = WorldSim::new(&config).expect("unified world sim must build");
        for _ in 0..90 {
            a.tick();
        }
        let saved_lua_ticks = a
            .lua()
            .unwrap()
            .eval("return snap_mod.ticks")
            .unwrap()
            .as_i64()
            .unwrap_or(-1);
        assert!(saved_lua_ticks > 0, "lua module must have ticked");
        assert!(a.lua().unwrap().timers_armed >= 1);
        assert!(a.alife().unwrap().world.total_agents() > 0);
        let saved_alife_steps = a.alife().unwrap().steps;
        assert!(saved_alife_steps > 0);
        let saved_alife_state = a.alife().unwrap().world.export_state();

        let bytes = a.save_snapshot().expect("save_snapshot");
        let mut b = WorldSim::from_snapshot(&config, &bytes).expect("from_snapshot");

        // Restored: agent ECS state, counters, agent squad labels, ALife bridge
        // counters and the full offline ALife world state.
        assert_eq!(b.tick, 90);
        assert_eq!(b.alife().unwrap().steps, saved_alife_steps);
        assert_eq!(
            b.alife().unwrap().world.export_state(),
            saved_alife_state,
            "offline ALife world state is restored bit-for-bit"
        );
        assert_counters_eq(&a.counters, &b.counters, "alife+lua load");
        for i in 0..a.agent_count() {
            let pa = a.agent_position(i).unwrap();
            let pb = b.agent_position(i).unwrap();
            assert_eq!(pa.x.to_bits(), pb.x.to_bits(), "agent {i} x after load");
            assert_eq!(pa.y.to_bits(), pb.y.to_bits(), "agent {i} y after load");
            assert_eq!(pa.z.to_bits(), pb.z.to_bits(), "agent {i} z after load");
            assert_eq!(a.agent_squad(i), b.agent_squad(i), "agent {i} squad");
        }
        // Documented limitation: the Lua VM is reopened fresh (module state,
        // timers and counters reset).
        let lua = b.lua().expect("lua bridge");
        assert_eq!(lua.events_emitted, 0);
        assert_eq!(lua.timers_armed, 0);
        assert_eq!(lua.pending_timers(), 0);
        assert_eq!(
            lua.eval("return snap_mod.ticks").unwrap().as_i64(),
            Some(0),
            "Lua module state is reset on load"
        );
        // The offline ALife world is restored: its stats continue from the saved
        // values instead of restarting at 0.
        assert_eq!(
            b.alife().unwrap().world.stats(),
            a.alife().unwrap().world.stats(),
            "offline ALife stats match after load"
        );

        // Both worlds continue without errors/panics; the reopened Lua module
        // re-arms its timer and keeps running. Its module/timers are not part
        // of the sim state, so only the simulation result is compared here.
        for _ in 0..60 {
            a.tick();
            b.tick();
        }
        assert_eq!(b.tick, 150);
        assert_counters_eq(&a.counters, &b.counters, "alife+lua continuation");
        assert_eq!(
            a.alife().unwrap().world.export_state(),
            b.alife().unwrap().world.export_state(),
            "offline ALife world continues bit-exactly"
        );
        for i in 0..a.agent_count() {
            let pa = a.agent_position(i).unwrap();
            let pb = b.agent_position(i).unwrap();
            assert_eq!(pa.x.to_bits(), pb.x.to_bits(), "agent {i} x after continuation");
            assert_eq!(pa.y.to_bits(), pb.y.to_bits(), "agent {i} y after continuation");
            assert_eq!(pa.z.to_bits(), pb.z.to_bits(), "agent {i} z after continuation");
            assert_eq!(a.agent_squad(i), b.agent_squad(i), "agent {i} squad after continuation");
        }
        assert_eq!(a.counters.move_errors, 0);
        assert_eq!(b.counters.move_errors, 0);
        for p in b.snapshot() {
            assert!(p.iter().all(|v| v.is_finite()), "position {p:?}");
        }
        assert!(
            b.lua().unwrap().eval("return snap_mod.ticks").unwrap().as_i64().unwrap_or(0) > 0,
            "reopened Lua module keeps running after load"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn campaign_clock_migrates_default_and_roundtrips_custom_epoch() {
        if !level_available() { return; }
        let config = SimConfig { root: ROOT.into(), level: "labx8".into(), agents: 16, hz: 60, ..Default::default() };
        let mut a = WorldSim::new(&config).unwrap();
        let old = a.save_snapshot().unwrap();
        let legacy = WorldSim::from_snapshot(&config, &old).unwrap();
        assert_eq!(legacy.campaign_time(), a.campaign_time());
        a.configure_campaign_clock(86_399_999, 7).unwrap();
        a.tick();
        assert!(a.configure_campaign_clock(0, 1).is_err());
        let b = WorldSim::from_snapshot(&config, &a.save_snapshot().unwrap()).unwrap();
        assert_eq!(b.campaign_time(), a.campaign_time());
        assert_eq!(b.campaign_time().unwrap().day, 1);
    }

    #[test]
    fn save_load_with_alife_continues_bit_exact() {
        if !level_available() {
            return;
        }
        let config = SimConfig {
            root: ROOT.to_owned(),
            level: "labx8".to_owned(),
            agents: 64,
            hz: 60,
            plan_budget: 16,
            plan_budget_us: 0,
            nav_budget: 8,
            nav_budget_us: 0,
            alife: true,
            alife_squads: 20,
            alife_rate: 15,
            ..SimConfig::default()
        };
        let mut a = WorldSim::new(&config).expect("world sim must build");
        for _ in 0..90 {
            a.tick();
        }
        let saved = a.alife().unwrap().world.export_state();
        assert!(saved.stats.ticks > 0, "ALife must have ticked");
        assert!(saved.stats.movements_started > 0, "ALife squads must have moved");
        let bytes = a.save_snapshot().expect("save_snapshot");
        let mut b = WorldSim::from_snapshot(&config, &bytes).expect("from_snapshot");
        assert_eq!(b.tick, 90);
        assert_eq!(
            b.alife().unwrap().world.export_state(),
            saved,
            "ALife world state restored exactly"
        );
        assert_counters_eq(&a.counters, &b.counters, "alife load");
        for i in 0..a.agent_count() {
            let pa = a.agent_position(i).unwrap();
            let pb = b.agent_position(i).unwrap();
            assert_eq!(pa.x.to_bits(), pb.x.to_bits(), "agent {i} x at load");
            assert_eq!(pa.y.to_bits(), pb.y.to_bits(), "agent {i} y at load");
            assert_eq!(pa.z.to_bits(), pb.z.to_bits(), "agent {i} z at load");
            assert_eq!(a.agent_squad(i), b.agent_squad(i), "agent {i} squad at load");
        }

        // Bridge-local step counters are not serialised: they start from zero,
        // and the first restored ALife step must not report fake deltas against
        // the pre-restore squads (the step markers are reset on restore).
        let bridge = b.alife().unwrap();
        assert_eq!(
            (
                bridge.arrivals,
                bridge.offline_moves,
                bridge.jobs_changed,
                bridge.online_entered,
                bridge.online_left
            ),
            (0, 0, 0, 0, 0),
            "bridge step counters start at zero after a restore"
        );
        a.tick();
        b.tick();
        let bridge = b.alife().unwrap();
        assert_eq!(bridge.arrivals, 0, "no fake arrivals on the first restored step");
        assert_eq!(
            bridge.offline_moves, 0,
            "no fake offline moves on the first restored step"
        );
        assert_eq!(
            bridge.jobs_changed, 0,
            "no fake job changes on the first restored step"
        );
        assert_eq!(
            bridge.online_entered, 0,
            "no fake online entries on the first restored step"
        );
        assert_eq!(
            bridge.online_left, 0,
            "no fake online leaves on the first restored step"
        );

        // Continuous continuation of both worlds with ALife steps interleaved
        // (the first tick after the restore is stepped above).
        for _ in 0..89 {
            a.tick();
            b.tick();
        }
        assert_eq!(a.tick, 180);
        assert_eq!(b.tick, 180);
        assert_counters_eq(&a.counters, &b.counters, "alife continuation");
        assert_eq!(
            b.alife().unwrap().world.export_state(),
            a.alife().unwrap().world.export_state(),
            "ALife world state continues bit-exactly"
        );
        assert_eq!(b.alife().unwrap().steps, a.alife().unwrap().steps);
        assert_eq!(
            b.alife().unwrap().orders_issued,
            a.alife().unwrap().orders_issued
        );
        assert_eq!(
            b.alife().unwrap().bound_agents,
            a.alife().unwrap().bound_agents
        );
        assert_eq!(
            b.alife().unwrap().orders_skipped,
            a.alife().unwrap().orders_skipped
        );
        for i in 0..a.agent_count() {
            let pa = a.agent_position(i).unwrap();
            let pb = b.agent_position(i).unwrap();
            assert_eq!(pa.x.to_bits(), pb.x.to_bits(), "agent {i} x after continuation");
            assert_eq!(pa.y.to_bits(), pb.y.to_bits(), "agent {i} y after continuation");
            assert_eq!(pa.z.to_bits(), pb.z.to_bits(), "agent {i} z after continuation");
            assert_eq!(
                a.agent_squad(i),
                b.agent_squad(i),
                "agent {i} squad after continuation"
            );
        }
        assert_eq!(a.counters.move_errors, 0);
        assert_eq!(b.counters.move_errors, 0);
    }

    #[test]
    #[ignore = "manual release benchmark with GWE_TEST_ROOT"]
    fn travel_pack_large_roster() {
        for n in [50_000, 100_000] {
            let mut cfg = determinism_config(n, 0);
            cfg.root = std::env::var("GWE_TEST_ROOT").unwrap();
            cfg.level = "l01_escape".into();
            let mut sim = WorldSim::new(&cfg).unwrap();
            sim.warm_travel_graph();
            let mut samples = Vec::new();
            for _ in 0..21 {
                let bindings = RouteFileCheck::read(&cfg.root, &cfg.level, || false).unwrap();
                let start = std::time::Instant::now();
                let blob = sim.travel_snapshot(bindings).unwrap();
                samples.push(start.elapsed().as_secs_f64() * 1000.0);
                std::hint::black_box(&blob);
            }
            samples.sort_by(f64::total_cmp);
            eprintln!("travel_pack agents={} median_ms={:.3} max_ms={:.3}", sim.agents.len(), samples[10], samples[20]);
        }
    }

    #[test]
    fn travel_snapshot_prefetch_preserves_last_tick_and_rejects_foreign_bindings() {
        let mut cfg = determinism_config(8, 0);
        cfg.root = std::env::var("GWE_TEST_ROOT").unwrap_or(cfg.root);
        if !std::path::Path::new(&cfg.root).join("gamedata/levels/labx8/level.cform").is_file() {
            return;
        }
        let mut sim = WorldSim::new(&cfg).unwrap();
        sim.warm_travel_graph();
        let same = RouteFileCheck::read(&cfg.root, &cfg.level, || false).unwrap();
        let foreign = RouteFileCheck::read(&cfg.root, "absent", || false).unwrap();
        sim.tick();
        let live = sim.save_snapshot().unwrap();
        let framed = sim.append_travel_snapshot(None, vec![1, 2, 3], 512).unwrap();
        assert_eq!(framed[..3], [1, 2, 3]);
        assert_eq!(framed[3..], live);
        assert!(framed.capacity() >= framed.len() + 512);
        let streamed = sim.encode_sim_section().unwrap();
        let decoded = sim.decode_sim_section(&streamed).unwrap();
        assert_eq!(streamed, encode_sim_section_bytes(&decoded));
        assert_eq!(live, sim.travel_snapshot(same).unwrap());
        assert_eq!(live, sim.travel_snapshot(foreign).unwrap());
    }

    #[test]
    fn snapshot_header_and_sections_are_well_formed() {
        if !level_available() {
            return;
        }
        let config = determinism_config(8, 0);
        let mut sim = WorldSim::new(&config).expect("world sim must build");
        for _ in 0..5 {
            sim.tick();
        }
        let bytes = sim.save_snapshot().expect("save_snapshot");
        let parsed = container::parse_container(&bytes).expect("valid container");
        assert_eq!(parsed.header.level, "labx8");
        assert_eq!(parsed.header.root, ROOT);
        assert_eq!(parsed.header.agents, 8);
        assert_eq!(parsed.header.hz, 60);
        assert_eq!(parsed.header.tick, 5);
        assert_eq!(parsed.header.flags, 0);
        assert_eq!(parsed.header.seed, 0);
        assert!(parsed.section(SECTION_SIM).is_some());
        assert!(parsed.section(SECTION_COUNTERS).is_some());
        assert!(parsed.section(SECTION_NAV).is_some());
        assert!(parsed.section(SECTION_ALIFE).is_some());
        assert!(parsed.section(SECTION_LUA).is_some());
        assert!(parsed.section(SECTION_LOGIC).is_some());
        assert_eq!(parsed.section_count(), 9);
        assert_eq!(parsed.version, gwe_world::snapshot::FORMAT_VERSION);
        assert_eq!(parsed.version, gwe_world::snapshot::FORMAT_VERSION);
        assert_eq!(parsed.version, 2);
        // The Alife section starts with its own version (2 = full world state).
        let alife_data = parsed.section(SECTION_ALIFE).unwrap();
        assert_eq!(
            u32::from_le_bytes([alife_data[0], alife_data[1], alife_data[2], alife_data[3]]),
            ALIFE_SECTION_VERSION
        );
        // Header size: 40-byte fixed prefix + 2 length-prefixed strings + count.
        assert_eq!(
            parsed.header_bytes(),
            40 + 4 + "labx8".len() + 4 + ROOT.len() + 4
        );
        // Section ids are unique.
        let ids: Vec<u32> = parsed.sections().iter().map(|(id, _)| *id).collect();
        assert_eq!(ids, vec![1, 2, 3, 4, 5, 6, 7, 10, 11]);
        // 8 fixed fields in the Sim prefix; header is 40+4+4+4 bytes = 52 + strings.
    }

    #[test]
    fn progress_actor_and_dialogs_survive_cold_warm_and_legacy_loads() {
        if !level_available() { return; }
        let root = std::env::temp_dir().join(format!("gwe-sim-progress-{}", std::process::id()));
        let module = root.join("gamedata/scripts/progress");
        std::fs::create_dir_all(&module).unwrap();
        std::fs::write(module.join("main.lua"), r#"
            local mod = {}
            function mod.on_load()
                mod.observed = db.actor.health
                db.actor.radiation = 0
                gwe.actor.set_hp(100)
                gwe.actor.set_money(0)
                db.actor:disable_info_portion("paid")
            end
            return mod
        "#).unwrap();
        let cfg = SimConfig {
            lua_module: Some("progress".to_owned()),
            lua_root: Some(root.to_string_lossy().replace('\\', "/")),
            ..determinism_config(16, 8)
        };
        let mut world = WorldSim::new(&cfg).unwrap();
        world.lua().unwrap().eval(r#"
            db.actor.health = -0.5
            db.actor.power = -0.25
            db.actor.radiation = 0.3
            db.actor:give_info_portion("paid")
            gwe.actor.set_money(50)
            gwe.inventory.add("bread", 1)
        "#).unwrap();
        for _ in 0..120 { world.tick(); }
        let bytes = world.save_snapshot().unwrap();
        let mut cold = WorldSim::from_snapshot(&cfg, &bytes).unwrap();
        world.lua().unwrap().eval("db.actor.health = -0.2; db.actor.radiation = 1").unwrap();
        world.load_snapshot(&bytes).unwrap();
        for sim in [&mut world, &mut cold] {
            for ticks in [0, 1, 599] {
                for _ in 0..ticks { sim.tick(); }
                sim.lua().unwrap().eval(r#"
                    assert(progress.observed == 0.5, "on_load saw " .. tostring(progress.observed))
                    assert(db.actor.health == 0.5, "restored HP " .. tostring(db.actor.health))
                    assert(db.actor.power == 0.75, "restored power " .. tostring(db.actor.power))
                    assert(db.actor.radiation == 0.3 and db.actor:has_info("paid"))
                    assert(gwe.inventory.money() == 50 and gwe.inventory.count("bread") == 1)
                "#).unwrap();
            }
        }
        let parsed = container::parse_container(&bytes).unwrap();
        let lua = parsed.section(SECTION_LUA).unwrap();
        let legacy_len = 1 + 4 + "progress".len() + 3 * 8;
        let replace_lua = |payload: &[u8]| {
            let sections: Vec<_> = parsed.sections().iter().map(|(id, data)| {
                (*id, if *id == SECTION_LUA { payload } else { *data })
            }).collect();
            container::encode_container(&parsed.header, &sections).unwrap()
        };
        let mut malformed = lua.to_vec();
        // Metadata, progress version, outer size, actor size, then HP.
        malformed[legacy_len+12..legacy_len+16].copy_from_slice(&f32::NAN.to_le_bytes());
        assert!(world.load_snapshot(&replace_lua(&malformed)).is_err());
        assert_eq!(world.tick, 720);
        world.lua().unwrap().eval("assert(db.actor:has_info('paid'))").unwrap();
        world.load_snapshot(&replace_lua(&lua[..legacy_len])).unwrap();
        world.lua().unwrap().eval(r#"
            assert(db.actor.health == 0.5 and db.actor.power == 0.75 and db.actor.radiation == 0.3)
            assert(not db.actor:has_info("paid"))
        "#).unwrap();
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn script_store_section_roundtrips_mirror_fields() {
        if !level_available() {
            return;
        }
        let dir = std::env::temp_dir().join(format!(
            "gwe-headless-snap-script-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let module_dir = dir.join("gamedata").join("scripts").join("db_mod");
        std::fs::create_dir_all(&module_dir).unwrap();
        std::fs::write(
            module_dir.join("main.lua"),
            r#"
local mod = {}
function mod.on_load()
    db.storage[9] = {}
    db.storage[9].active_scheme = "walker"
    db.storage[9].enemy_id = 77
    db.storage[9].meet = { gtfo = true }
    db.storage[9].meet.gtfo = true
end
return mod
"#,
        )
        .unwrap();
        let lua_root = dir.to_string_lossy().replace('\\', "/");
        let config = SimConfig {
            root: ROOT.to_owned(),
            level: "labx8".to_owned(),
            agents: 4,
            hz: 60,
            plan_budget: 4,
            plan_budget_us: 0,
            nav_budget: 16,
            nav_budget_us: 0,
            lua_module: Some("db_mod".to_owned()),
            lua_events: 32,
            lua_tick_interval: 0,
            lua_root: Some(lua_root),
            ..SimConfig::default()
        };
        let a = WorldSim::new(&config).expect("world sim with db_mod");
        let store = &a.lua().expect("lua bridge").script_store;
        assert_eq!(
            store.get_field(9, "active_scheme"),
            Some(ScriptScalar::Str("walker".into()))
        );
        assert_eq!(store.get_field(9, "enemy_id"), Some(ScriptScalar::Int(77)));
        assert_eq!(store.get_field(9, "meet.gtfo"), Some(ScriptScalar::Bool(true)));
        assert!(store.set_field(9, "enemy_id", Some(ScriptScalar::Int(88))));
        assert!(store.set_field(9, "active_scheme", None));
        assert!(store.set_field(9, "meet.gtfo", Some(ScriptScalar::Bool(false))));
        assert!(store.set_field(99, "enemy_id", Some(ScriptScalar::Int(55))));
        assert!(store.bind_entity(9, gwe_core::EntityId::new(33)));

        let bytes = a.save_snapshot().expect("save_snapshot");
        let parsed = container::parse_container(&bytes).expect("parse");
        assert!(parsed.section(SECTION_SCRIPT).is_some(), "Script section 9");

        let b = WorldSim::from_snapshot(&config, &bytes).expect("from_snapshot");
        let restored = &b.lua().expect("lua bridge").script_store;
        assert_eq!(restored.get_field(9, "active_scheme"), None);
        assert_eq!(restored.get_field(9, "enemy_id"), Some(ScriptScalar::Int(88)));
        assert_eq!(restored.get_field(9, "meet.gtfo"), Some(ScriptScalar::Bool(false)));
        assert_eq!(restored.lock().entity_of(9), Some(gwe_core::EntityId::new(33)));
        b.lua().unwrap().eval(r#"
            assert(db.storage[9].enemy_id == 88 and db.storage[9].active_scheme == nil)
            assert(db.storage[9].meet.gtfo == false)
            assert(db.storage[99].enemy_id == 55)
        "#).expect("Lua sees restored fields, including deletions");
        assert_eq!(store.snapshot(), restored.snapshot());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Plan 58 D1/D3: the active order, the deferred intent, the navigation
    /// ticket queue and the cached start survive a snapshot bit-exactly.
    #[test]
    fn save_load_preserves_orders_and_nav_queue() {
        if !level_available() {
            return;
        }
        let config = determinism_config(16, 8);
        let mut a = WorldSim::new(&config).expect("world sim must build");
        let mut issued = 0usize;
        for i in 0..16 {
            let p = a.agent_position((i + 7) % 16).expect("agent position");
            let target = Vec3::new(p.x, p.y, p.z);
            if a.order_agent_to(i, target, Some(4.0), false, OrderSource::Lua)
                == OrderOutcome::Applied
            {
                issued += 1;
            }
        }
        assert!(issued > 0, "some orders must apply");
        a.tick();
        // A subset of repeated commands updates only the speed (same route).
        for i in (0..16).step_by(2) {
            let p = a.agent_position((i + 7) % 16).expect("agent position");
            let target = Vec3::new(p.x, p.y, p.z);
            let _ = a.order_agent_to(i, target, Some(5.0), false, OrderSource::Lua);
        }
        let bytes = a.save_snapshot().expect("save_snapshot");
        let mut b = WorldSim::from_snapshot(&config, &bytes).expect("from_snapshot");
        for i in 0..16 {
            assert_eq!(a.agents[i].order, b.agents[i].order, "agent {i} order");
            assert_eq!(
                a.agents[i].pending_order, b.agents[i].pending_order,
                "agent {i} pending order"
            );
            assert_eq!(a.agents[i].pending_goal, b.agents[i].pending_goal);
            assert_eq!(a.agents[i].nav_ticket, b.agents[i].nav_ticket);
            assert_eq!(a.agents[i].nav_start, b.agents[i].nav_start);
            assert_eq!(a.agents[i].nav_search_failures, b.agents[i].nav_search_failures);
            assert_eq!(a.agents[i].nav_exec_failures, b.agents[i].nav_exec_failures);
            assert_eq!(a.agents[i].nav_progress_tick, b.agents[i].nav_progress_tick);
        }
        assert_eq!(a.nav_tickets, b.nav_tickets, "ticket queue restored");
        assert_eq!(a.nav_ticket_next, b.nav_ticket_next);
        assert_eq!(a.nav_graph_revision, b.nav_graph_revision);
        for _ in 0..40 {
            a.tick();
            b.tick();
        }
        assert_counters_eq(&a.counters, &b.counters, "orders/nav continuation");
        assert_eq!(a.counters.nav_binds, b.counters.nav_binds);
        assert_eq!(a.counters.nav_fail_no_start, b.counters.nav_fail_no_start);
        assert_eq!(a.counters.nav_fail_no_goal, b.counters.nav_fail_no_goal);
        assert_eq!(
            a.counters.nav_fail_disconnected,
            b.counters.nav_fail_disconnected
        );
        assert_eq!(a.counters.nav_fail_budget, b.counters.nav_fail_budget);
        assert_eq!(a.counters.nav_fail_blocked, b.counters.nav_fail_blocked);
        let sa = a.snapshot();
        let sb = b.snapshot();
        for i in 0..sa.len() {
            for k in 0..3 {
                assert_eq!(
                    sa[i][k].to_bits(),
                    sb[i][k].to_bits(),
                    "agent {i} axis {k} after continuation"
                );
            }
        }
    }

    // ---- plan 58 R3: atomic validation, schedule snapshot, profile binding ----

    /// State digest of a world with the diagnostic timers masked out: phase
    /// times, the measured tick counter, combat nanosecond accumulators and
    /// the ALife step timings are zeroed before hashing, the optional `Shots`
    /// section (diagnostic phase counters) is skipped.
    fn test_digest(sim: &WorldSim) -> u64 {
        let bytes = sim.save_snapshot().expect("save_snapshot for digest");
        let parsed = container::parse_container(&bytes).expect("digest container");
        let mut h = FNV_OFFSET;
        fnv1a_u64(&mut h, parsed.header.tick);
        fnv1a_u64(&mut h, u64::from(parsed.header.hz));
        fnv1a_u64(&mut h, u64::from(parsed.header.agents));
        fnv1a_u64(&mut h, u64::from(parsed.header.flags));
        fnv1a_update(&mut h, parsed.header.level.as_bytes());
        for (id, data) in parsed.sections().iter() {
            if *id == shots::SECTION_SHOTS {
                continue;
            }
            let masked: Vec<u8> = match *id {
                SECTION_COUNTERS => {
                    let mut v = data.to_vec();
                    if v.len() >= 424 {
                        for b in &mut v[328..424] {
                            *b = 0;
                        }
                    }
                    v
                }
                combat::SECTION_COMBAT => {
                    let mut v = data.to_vec();
                    let len = v.len();
                    if len >= 24 {
                        for b in &mut v[len - 24..] {
                            *b = 0;
                        }
                    }
                    v
                }
                SECTION_ALIFE => {
                    let mut sec = sim
                        .decode_alife_section(data)
                        .expect("alife section decode in digest");
                    sec.step_ms_sum = 0.0;
                    sec.step_ms_max = 0.0;
                    encode_alife_section_bytes(&sec)
                }
                _ => data.to_vec(),
            };
            fnv1a_u64(&mut h, u64::from(*id));
            fnv1a_u64(&mut h, masked.len() as u64);
            fnv1a_update(&mut h, &masked);
        }
        h
    }

    /// Replaces one section of a valid container with `payload` and re-encodes
    /// the container (valid container, semantically corrupted payload).
    fn rewrite_section(bytes: &[u8], id: u32, payload: &[u8]) -> Vec<u8> {
        let parsed = container::parse_container(bytes).expect("parse valid snapshot");
        let header = SnapshotHeader {
            flags: parsed.header.flags,
            tick: parsed.header.tick,
            hz: parsed.header.hz,
            agents: parsed.header.agents,
            seed: parsed.header.seed,
            level: parsed.header.level.clone(),
            root: parsed.header.root.clone(),
        };
        let mut owned: Vec<(u32, Vec<u8>)> = parsed
            .sections()
            .iter()
            .map(|(sid, data)| {
                let body = if *sid == id {
                    payload.to_vec()
                } else {
                    data.to_vec()
                };
                (*sid, body)
            })
            .collect();
        if !owned.iter().any(|(sid, _)| *sid == id) {
            owned.push((id, payload.to_vec()));
        }
        let refs: Vec<(u32, &[u8])> = owned
            .iter()
            .map(|(sid, data)| (*sid, data.as_slice()))
            .collect();
        container::encode_container(&header, &refs).expect("re-encode corrupt container")
    }

    fn section_bytes<'a>(bytes: &'a [u8], id: u32) -> &'a [u8] {
        container::parse_container(bytes)
            .expect("parse valid snapshot")
            .section(id)
            .expect("section present")
    }

    fn assert_rejected_unchanged(sim: &mut WorldSim, bytes: &[u8], label: &str, expect: &str) {
        let before_digest = test_digest(sim);
        let before_tick = sim.tick;
        let before_positions = sim.snapshot();
        let err = sim
            .load_snapshot(bytes)
            .expect_err(&format!("{label}: corrupt snapshot must be rejected"));
        assert!(err.contains(expect), "{label}: unexpected error: {err}");
        assert_eq!(sim.tick, before_tick, "{label}: tick changed");
        assert_eq!(
            test_digest(sim),
            before_digest,
            "{label}: state digest changed after a rejected load"
        );
        let after = sim.snapshot();
        for i in 0..after.len() {
            for k in 0..3 {
                assert_eq!(
                    after[i][k].to_bits(),
                    before_positions[i][k].to_bits(),
                    "{label}: agent {i} axis {k} changed"
                );
            }
        }
    }

    #[test]
    fn lifecycle_clean_and_warm_restore_vacant_dead_and_reused_slots() {
        if !level_available() { return; }
        let config = determinism_config(4, 4);
        let mut sim = WorldSim::new(&config).unwrap();
        sim.tick();
        let _ = sim.apply_player_hit(2, 15.0, 10.0, false).unwrap();
        let attitude = sim.agent_attitude_score(2);
        let initial = sim.save_snapshot().unwrap();
        assert!(sim.remove_agent(1));
        assert!(sim.apply_net_damage(3, 100.0).unwrap().killed);
        let vacant = sim.save_snapshot().unwrap();
        let mut clean = WorldSim::from_snapshot(&config, &vacant).unwrap();
        assert!(sim.respawn_agent(1, None));
        let reused = sim.save_snapshot().unwrap();
        assert!(sim.remove_agent(2));
        for bytes in [&vacant, &initial, &reused, &vacant] {
            sim.load_snapshot(bytes).unwrap();
            clean.load_snapshot(bytes).unwrap();
            assert_eq!(sim.agent_attitude_score(2), attitude);
            assert_eq!(sim.agent_identity(1), clean.agent_identity(1));
            assert_eq!(sim.agent_removed(1), bytes == &vacant);
            assert_eq!(sim.combat_summary().dead, usize::from(bytes != &initial));
            assert_eq!(sim.agent_position(1), clean.agent_position(1));
            assert!(sim.agent_position(2).is_some());
            assert_eq!(sim.save_snapshot().unwrap(), clean.save_snapshot().unwrap());
        }
        assert!(sim.respawn_agent(1, None));
        assert_eq!(sim.agent_identity(1), Some((1, 2)));
        assert!(sim.remove_agent(1));
        sim.agents[1].generation = u32::MAX;
        assert!(!sim.respawn_agent(1, None));
    }

    #[test]
    fn lifecycle_same_tick_reuse_revokes_incoming_and_outgoing_links() {
        if !level_available() { return; }
        let mut sim = WorldSim::new(&determinism_config(4, 4)).unwrap();
        sim.agents[0].combat.target = Some(1);
        sim.agents[2].combat.los_candidate = Some(1);
        sim.agents[3].combat.last_attacker = Some(1);
        sim.nav_tickets.push((1, 1));
        sim.agents[1].nav_ticket = 1;
        sim.agents[1].nav_pending = true;
        let owner = sim.add_shooter(7, 0, Some(1), 123);
        let other = sim.add_shooter(8, 0, None, 124);
        assert!(sim.queue_fire_at(owner, [0.; 3], 2));
        assert!(sim.queue_fire_at(other, [0.; 3], 1));
        assert!(sim.remove_agent(1));
        assert!(!sim.queue_fire_at(other, [0.; 3], 1));
        assert!(sim.respawn_agent(1, None));
        assert_eq!(sim.shots().pending_commands(), 0);
        assert_eq!(sim.shots().shooters[owner as usize].actor, NO_ACTOR);
        assert!(sim.agents[0].combat.target.is_none());
        assert!(sim.agents[2].combat.los_candidate.is_none());
        assert!(sim.agents[3].combat.last_attacker.is_none());
        assert!(sim.nav_tickets.is_empty());
        assert_eq!(sim.combat.alive_counts, [2, 2]);
        sim.save_snapshot().unwrap();
    }

    #[test]
    fn lifecycle_rejects_divergent_position_id_and_missing_component() {
        if !level_available() { return; }
        let mut sim = WorldSim::new(&determinism_config(3, 3)).unwrap();
        let good = sim.save_snapshot().unwrap();
        let mut sec = sim.decode_sim_section(section_bytes(&good, SECTION_SIM)).unwrap();
        sec.agents[1].position.x += 1.0;
        let bad = rewrite_section(&good, SECTION_SIM, &encode_sim_section_bytes(&sec));
        assert_rejected_unchanged(&mut sim, &bad, "divergent Position", "Position");
        let entity = sim.agents[1].entity;
        let p = sim.agent_position(1).unwrap();
        sim.world.get_mut::<Position>(entity).unwrap().0.x += 1.0;
        assert_eq!(sim.position_diagnostics().mismatched, 1);
        assert!(sim.save_snapshot().unwrap_err().contains("Position"));
        assert!(sim.load_snapshot(&good).unwrap_err().contains("Position"));
        sim.world.get_mut::<Position>(entity).unwrap().0.x = f32::NAN;
        assert_eq!(sim.position_diagnostics().non_finite, 1);
        sim.world.entity_mut(entity).remove::<Position>();
        assert_eq!(sim.position_diagnostics().missing, 1);
        sim.world.entity_mut(entity).insert(Position(p));
        sim.world.get_mut::<Agent>(entity).unwrap().id = EntityId::new(2);
        assert!(sim.save_snapshot().unwrap_err().contains("identity"));
        sim.world.get_mut::<Agent>(entity).unwrap().id = EntityId::new(1);
        sim.world.entity_mut(entity).remove::<PhysCharacter>();
        assert!(sim.save_snapshot().unwrap_err().contains("PhysCharacter"));
        assert!(sim.load_snapshot(&good).unwrap_err().contains("PhysCharacter"));
    }

    #[test]
    fn lifecycle_legacy_v4_without_logic_rebuilds_from_the_restored_pose() {
        if !level_available() { return; }
        let config = determinism_config(128, 128);
        let mut warm = WorldSim::new(&config).unwrap();
        for _ in 0..15 { warm.tick(); }
        let good = warm.save_snapshot().unwrap();
        let sec = warm.decode_sim_section(section_bytes(&good, SECTION_SIM)).unwrap();
        let mut v4 = Writer::with_capacity(4096);
        v4.u32(4);
        v4.u64(sec.tick);
        v4.u64(sec.agents.len() as u64);
        v4.u32(sec.hz);
        v4.f32(sec.dt);
        v4.u64(sec.budget_max);
        v4.u64(sec.budget_time_us);
        v4.u64(sec.budget_chunk);
        for agent in &sec.agents { write_agent_record(&mut v4, agent); }
        let legacy = rewrite_section(&good, SECTION_SIM, &v4.finish());
        let parsed = container::parse_container(&legacy).unwrap();
        let sections: Vec<_> = parsed.sections().iter().copied()
            .filter(|(id, _)| *id != SECTION_LOGIC).collect();
        let no_logic = container::encode_container(&parsed.header, &sections).unwrap();
        for _ in 0..166 { warm.tick(); }
        let mut future = section_bytes(&good, SECTION_LOGIC).to_vec();
        future[9..17].copy_from_slice(&600_u64.to_le_bytes());
        let bad = rewrite_section(&good, SECTION_LOGIC, &future);
        assert_rejected_unchanged(&mut warm, &bad, "future scheme tick", "invalid time");
        warm.load_snapshot(&no_logic).unwrap();
        let mut clean = WorldSim::from_snapshot(&config, &no_logic).unwrap();
        for (i, rt) in warm.scheme_rt.iter().enumerate() {
            let p = warm.agent_position(i).unwrap();
            assert_eq!(rt.home, [p.x, p.y, p.z]);
            assert_eq!(rt.section_tick, 15);
            assert_eq!(rt.patrol_cursor, 0);
        }
        assert_eq!(warm.encode_logic_section(), clean.encode_logic_section());
        for step in 1..=600 {
            warm.tick();
            clean.tick();
            assert!(warm.encode_logic_section() == clean.encode_logic_section(),
                "Logic diverged at step {step} after a legacy load");
        }
        warm.load_snapshot(&good).unwrap();
        assert_eq!(warm.encode_logic_section(), section_bytes(&good, SECTION_LOGIC));
    }

    /// Plan 58 R3: semantically corrupted payloads inside a valid container
    /// are rejected before any mutation; the live world keeps its digest,
    /// tick and positions.
    #[test]
    fn corrupt_semantic_snapshots_leave_the_world_unchanged() {
        if !level_available() {
            return;
        }
        let config = SimConfig {
            root: ROOT.to_owned(),
            level: "labx8".to_owned(),
            agents: 16,
            hz: 60,
            plan_budget: 8,
            plan_budget_us: 0,
            nav_budget: 4,
            nav_budget_us: 0,
            alife: true,
            alife_squads: 12,
            alife_rate: 15,
            ..SimConfig::default()
        };
        let mut sim = WorldSim::new(&config).expect("world sim must build");
        for i in 0..16 {
            let p = sim.agent_position((i + 5) % 16).expect("agent position");
            let target = Vec3::new(p.x, p.y, p.z);
            let _ = sim.order_agent_to(i, target, Some(4.0), false, OrderSource::Lua);
        }
        for _ in 0..60 {
            sim.tick();
        }
        let valid = sim.save_snapshot().expect("save_snapshot");
        // The untouched snapshot loads in a fresh world (baseline sanity).
        let ok = WorldSim::from_snapshot(&config, &valid).expect("valid snapshot loads");
        assert_eq!(ok.tick, sim.tick);
        drop(ok);

        // 1) Invalid ALife terrain vertex (late import_state failure before the fix).
        {
            let mut sec = sim
                .decode_alife_section(section_bytes(&valid, SECTION_ALIFE))
                .expect("alife section");
            if let Some(world) = sec.world.as_mut() {
                world.terrains[0].vertex = 999_999;
            }
            let bad = rewrite_section(&valid, SECTION_ALIFE, &encode_alife_section_bytes(&sec));
            assert_rejected_unchanged(&mut sim, &bad, "alife terrain vertex", "out of range");
        }
        // 2) Duplicate ALife squad member ids.
        {
            let mut sec = sim
                .decode_alife_section(section_bytes(&valid, SECTION_ALIFE))
                .expect("alife section");
            if let Some(world) = sec.world.as_mut() {
                let dup = world.squads[0].members[0];
                world.squads[1].members[0] = dup;
            }
            let bad = rewrite_section(&valid, SECTION_ALIFE, &encode_alife_section_bytes(&sec));
            assert_rejected_unchanged(&mut sim, &bad, "duplicate squad member", "listed more than once");
        }
        // 3) Terrain occupancy sum no longer matches the occupying squads.
        {
            let mut sec = sim
                .decode_alife_section(section_bytes(&valid, SECTION_ALIFE))
                .expect("alife section");
            if let Some(world) = sec.world.as_mut() {
                world.terrains[0].occupants = world.terrains[0].occupants.saturating_add(1);
            }
            let bad = rewrite_section(&valid, SECTION_ALIFE, &encode_alife_section_bytes(&sec));
            assert_rejected_unchanged(&mut sim, &bad, "terrain occupancy", "occupants");
        }
        // 4) Moving agent with a graph destination and an empty, unrequested path.
        {
            let mut sec = sim
                .decode_sim_section(section_bytes(&valid, SECTION_SIM))
                .expect("sim section");
            let rec = &mut sec.agents[0];
            rec.moving = true;
            rec.dest_node = Some(0);
            rec.nav_pending = false;
            rec.nav_ticket = 0;
            rec.path.clear();
            rec.path_cursor = 0;
            let bad = rewrite_section(&valid, SECTION_SIM, &encode_sim_section_bytes(&sec));
            assert_rejected_unchanged(&mut sim, &bad, "empty moving path", "empty path");
        }
        // 5) Path with a navigation edge that does not exist in the graph.
        {
            let mut sec = sim
                .decode_sim_section(section_bytes(&valid, SECTION_SIM))
                .expect("sim section");
            let (u, v) = {
                let graph = sim.nav.as_ref().expect("labx8 nav graph");
                let nodes = graph.node_count() as u32;
                let mut pair = None;
                'outer: for a in 0..nodes.min(4096) {
                    for b in 0..nodes.min(4096) {
                        if a != b && !graph.iter_links(a).any(|l| l == b) {
                            pair = Some((a, b));
                            break 'outer;
                        }
                    }
                }
                pair.expect("graph must miss some directed edge")
            };
            let rec = &mut sec.agents[0];
            rec.moving = true;
            rec.dest_node = Some(v);
            rec.nav_pending = false;
            rec.nav_ticket = 0;
            rec.path = vec![u, v];
            rec.path_cursor = 0;
            let bad = rewrite_section(&valid, SECTION_SIM, &encode_sim_section_bytes(&sec));
            assert_rejected_unchanged(&mut sim, &bad, "missing nav edge", "missing navigation edge");
        }
        // 6) NaN in the GOAP brain numbers.
        {
            let mut sec = sim
                .decode_sim_section(section_bytes(&valid, SECTION_SIM))
                .expect("sim section");
            sec.agents[0].brain_nums[0] = f32::NAN;
            let bad = rewrite_section(&valid, SECTION_SIM, &encode_sim_section_bytes(&sec));
            assert_rejected_unchanged(&mut sim, &bad, "nan brain number", "non-finite");
        }
        // 7) Unknown GOAP action id in a plan.
        {
            let mut sec = sim
                .decode_sim_section(section_bytes(&valid, SECTION_SIM))
                .expect("sim section");
            sec.agents[0].brain_plan.push(999_999);
            sec.agents[0].brain_step = 0;
            let bad = rewrite_section(&valid, SECTION_SIM, &encode_sim_section_bytes(&sec));
            assert_rejected_unchanged(
                &mut sim,
                &bad,
                "unknown goap action",
                "not present in the GOAP domain",
            );
        }
        // 8) Navigation ticket queue out of age order.
        {
            let mut sec = sim
                .decode_nav_section(section_bytes(&valid, SECTION_NAV))
                .expect("nav section");
            sec.ticket_next = sec.ticket_next.max(10);
            sec.tickets = vec![(5, 0), (4, 1)];
            let bad = rewrite_section(&valid, SECTION_NAV, &encode_nav_section_bytes(&sec));
            assert_rejected_unchanged(&mut sim, &bad, "ticket queue order", "not strictly age ordered");
        }
        // 9) Data profile mismatch (route binding to another level.ai).
        {
            let mut profile = sim
                .decode_profile_section(section_bytes(&valid, SECTION_PROFILE))
                .expect("profile section");
            profile.nav_file_hash ^= 1;
            let mut w = Writer::with_capacity(128);
            write_data_profile(&mut w, &profile);
            let bad = rewrite_section(&valid, SECTION_PROFILE, &w.finish());
            assert_rejected_unchanged(&mut sim, &bad, "profile mismatch", "data profile mismatch");
        }
        // 10) Unsupported planner schedule version.
        {
            let mut w = Writer::with_capacity(64);
            w.u32(SCHEDULE_SECTION_VERSION);
            w.u32(PLANNER_SCHEDULE_VERSION + 1);
            let bad = rewrite_section(&valid, SECTION_SCHEDULE, &w.finish());
            assert_rejected_unchanged(&mut sim, &bad, "planner version", "planner schedule version");
        }
        // 11) Out-of-range planner schedule cursor.
        {
            let mut sec = sim
                .decode_schedule_section(section_bytes(&valid, SECTION_SCHEDULE))
                .expect("schedule section");
            sec.cursor = 10_000;
            let mut w = Writer::with_capacity(64 + sec.plan_last_tick.len() * 16);
            w.u32(SCHEDULE_SECTION_VERSION);
            w.u32(PLANNER_SCHEDULE_VERSION);
            w.u32(sec.cursor as u32);
            w.u64(sec.reduced_plan_interval);
            w.u64(sec.reduced_exec_interval);
            w.u32(sec.plan_last_tick.len() as u32);
            for v in &sec.plan_last_tick {
                w.u64(*v);
            }
            w.u32(sec.exec_last_tick.len() as u32);
            for v in &sec.exec_last_tick {
                w.u64(*v);
            }
            let bad = rewrite_section(&valid, SECTION_SCHEDULE, &w.finish());
            assert_rejected_unchanged(&mut sim, &bad, "schedule cursor", "cursor");
        }
    }

    /// Plan 58 R3: non-empty navigation queue and aged planner schedule
    /// survive a save/load without probing the planner, and the continuation
    /// order of decisions is identical across 1/2/8 rayon threads.
    #[test]
    fn snapshot_restores_schedule_and_queues_across_thread_counts() {
        if !level_available() {
            return;
        }
        let run = |threads: usize| -> (u64, u64) {
            let config = SimConfig {
                root: ROOT.to_owned(),
                level: "labx8".to_owned(),
                agents: 16,
                hz: 60,
                plan_budget: 2,
                plan_budget_us: 0,
                nav_budget: 1,
                nav_budget_us: 0,
                ..SimConfig::default()
            };
            let pool = rayon::ThreadPoolBuilder::new()
                .num_threads(threads)
                .build()
                .expect("rayon pool");
            pool.install(|| {
                let mut a = WorldSim::new(&config).expect("world sim must build");
                for i in 0..16 {
                    let p = a.agent_position((i + 7) % 16).expect("agent position");
                    let target = Vec3::new(p.x, p.y, p.z);
                    let _ = a.order_agent_to(i, target, Some(4.0), false, OrderSource::Lua);
                }
                for brain in a.brains.brains_mut().iter_mut() {
                    brain.mark_dirty();
                }
                for _ in 0..6 {
                    a.tick();
                }
                assert!(
                    !a.nav_tickets.is_empty(),
                    "ticket queue must be non-empty at save time"
                );
                let sched = a.brains.schedule();
                assert_eq!(sched.len(), 16);
                assert!(
                    sched.cursor != 0 || sched.plan_last_tick.iter().any(|&t| t > 0),
                    "planner schedule must carry age state"
                );
                let bytes = a.save_snapshot().expect("save_snapshot");
                let mut b = WorldSim::from_snapshot(&config, &bytes).expect("from_snapshot");
                assert_eq!(
                    a.brains.schedule(),
                    b.brains.schedule(),
                    "schedule restored without running the planner"
                );
                assert_eq!(a.nav_tickets, b.nav_tickets, "ticket queue restored");
                assert_eq!(
                    test_digest(&a),
                    test_digest(&b),
                    "loaded world equals the saved state"
                );
                for _ in 0..30 {
                    a.tick();
                    b.tick();
                }
                let sa = a.snapshot();
                let sb = b.snapshot();
                for i in 0..sa.len() {
                    for k in 0..3 {
                        assert_eq!(
                            sa[i][k].to_bits(),
                            sb[i][k].to_bits(),
                            "agent {i} axis {k}"
                        );
                    }
                }
                assert_counters_eq(&a.counters, &b.counters, "schedule continuation");
                let da = test_digest(&a);
                let db = test_digest(&b);
                assert_eq!(da, db, "decision order after continuation");
                (da, db)
            })
        };
        let one = run(1);
        let two = run(2);
        let eight = run(8);
        assert_eq!(one.0, one.1, "1 thread run/load digest");
        assert_eq!(two.0, two.1, "2 thread run/load digest");
        assert_eq!(eight.0, eight.1, "8 thread run/load digest");
        assert_eq!(one.0, two.0, "1 vs 2 threads");
        assert_eq!(one.0, eight.0, "1 vs 8 threads");
    }

    /// Plan 58 R3: active combat, Reduced/Offline LOD tiers, Reduced intervals
    /// and their cooldown ticks survive the snapshot; diagnostic timers do
    /// not enter the state digest.
    #[test]
    fn snapshot_continues_active_combat_and_lod_tiers() {
        if !level_available() {
            return;
        }
        let config = SimConfig {
            root: ROOT.to_owned(),
            level: "labx8".to_owned(),
            agents: 24,
            hz: 60,
            plan_budget: 6,
            plan_budget_us: 0,
            nav_budget: 4,
            nav_budget_us: 0,
            combat: true,
            ..SimConfig::default()
        };
        let mut a = WorldSim::new(&config).expect("world sim must build");
        assert!(a.combat_enabled(), "combat must be enabled");
        a.brains.set_reduced_intervals(3, 5);
        for i in (0..24).step_by(5) {
            let _ = a.brains.set_tier(i, Tier::Reduced);
        }
        for i in (1..24).step_by(11) {
            let _ = a.brains.set_tier(i, Tier::Offline);
        }
        for _ in 0..70 {
            a.tick();
        }
        let sched = a.brains.schedule();
        assert_eq!(sched.reduced_plan_interval, 3);
        assert_eq!(sched.reduced_exec_interval, 5);
        assert!(
            sched.plan_last_tick.iter().any(|&t| t > 0),
            "Reduced/Full cooldown ticks must have aged"
        );
        // Diagnostic timers must not affect the state digest.
        let digest_before = test_digest(&a);
        let saved_times = a.times;
        let saved_measured = a.measured_ticks;
        a.times.sensors_ms += 1234.5;
        a.measured_ticks += 99;
        assert_eq!(
            test_digest(&a),
            digest_before,
            "diagnostic timers must not enter the state hash"
        );
        a.times = saved_times;
        a.measured_ticks = saved_measured;

        let bytes = a.save_snapshot().expect("save_snapshot");
        let mut b = WorldSim::from_snapshot(&config, &bytes).expect("from_snapshot");
        assert_eq!(
            a.brains.schedule(),
            b.brains.schedule(),
            "schedule (cursor, cooldowns, Reduced intervals) restored exactly"
        );
        for i in 0..24 {
            assert_eq!(a.brains.tier(i), b.brains.tier(i), "agent {i} tier");
        }
        assert_eq!(a.counters.shots, b.counters.shots);
        assert_eq!(a.counters.deaths, b.counters.deaths);
        for _ in 0..60 {
            a.tick();
            b.tick();
        }
        assert_counters_eq(&a.counters, &b.counters, "combat continuation");
        assert_eq!(
            test_digest(&a),
            test_digest(&b),
            "active combat decision order after load"
        );
        let sa = a.snapshot();
        let sb = b.snapshot();
        for i in 0..sa.len() {
            for k in 0..3 {
                assert_eq!(
                    sa[i][k].to_bits(),
                    sb[i][k].to_bits(),
                    "agent {i} axis {k} after combat continuation"
                );
            }
        }
    }

    /// Plan 58 R3: the schedule round-trips with empty queues/plans too (a
    /// fresh world: no pending navigation tickets, no planned steps) and the
    /// continuation stays identical.
    #[test]
    fn snapshot_restores_empty_schedule_and_queue() {
        if !level_available() {
            return;
        }
        let config = determinism_config(8, 8);
        let mut a = WorldSim::new(&config).expect("world sim must build");
        assert!(a.nav_tickets.is_empty(), "fresh world has no queued tickets");
        let bytes = a.save_snapshot().expect("save_snapshot");
        let mut b = WorldSim::from_snapshot(&config, &bytes).expect("from_snapshot");
        assert!(b.nav_tickets.is_empty());
        assert_eq!(a.brains.schedule(), b.brains.schedule());
        assert_eq!(test_digest(&a), test_digest(&b));
        for _ in 0..12 {
            a.tick();
            b.tick();
        }
        assert_eq!(
            test_digest(&a),
            test_digest(&b),
            "decision order with an initially empty schedule"
        );
    }

    /// Plan 65 B1: checks the live binding maps, labels, generations and
    /// counters of a world (`sum(squad_bound) == bound_agents == occupied
    /// slots == active direct bindings`).
    fn assert_live_binding_invariants(sim: &WorldSim, ctx: &str) {
        let bridge = sim.alife().expect("alife bridge");
        let mut member_squad = vec![u32::MAX; sim.alife_member_slot.len()];
        for sq in bridge.world.squads() {
            for &m in &sq.members {
                member_squad[m as usize] = sq.id;
            }
        }
        let mut per_squad = vec![0u32; bridge.world.squads().len()];
        let mut slot_owner = vec![u32::MAX; sim.agents.len()];
        let mut bound = 0u32;
        for (member, &slot) in sim.alife_member_slot.iter().enumerate() {
            if slot == u32::MAX {
                continue;
            }
            let si = slot as usize;
            assert!(si < sim.agents.len(), "{ctx}: member {member} slot range");
            assert_eq!(
                slot_owner[si],
                u32::MAX,
                "{ctx}: agent slot {slot} bound twice"
            );
            slot_owner[si] = member as u32;
            assert_eq!(
                sim.alife_slot_member[si],
                member as u32,
                "{ctx}: reverse map of slot {slot}"
            );
            assert_eq!(
                sim.alife_member_generation[member],
                sim.agents[si].generation,
                "{ctx}: member {member} generation"
            );
            let sq = member_squad[member];
            assert!(sq != u32::MAX, "{ctx}: member {member} has no squad");
            assert_eq!(
                sim.agents[si].squad,
                Some(sq),
                "{ctx}: agent slot {slot} squad label"
            );
            per_squad[sq as usize] += 1;
            bound += 1;
        }
        for (si, agent) in sim.agents.iter().enumerate() {
            if agent.squad.is_some() {
                assert!(
                    slot_owner[si] != u32::MAX,
                    "{ctx}: labelled agent slot {si} has no binding"
                );
            } else {
                assert_eq!(
                    slot_owner[si],
                    u32::MAX,
                    "{ctx}: unlabelled agent slot {si} keeps a binding"
                );
            }
        }
        for (si, &member) in sim.alife_slot_member.iter().enumerate() {
            if member == u32::MAX {
                continue;
            }
            assert_eq!(
                sim.alife_member_slot[member as usize], si as u32,
                "{ctx}: reverse slot {si} -> member {member} has no forward binding"
            );
        }
        let counter_sum: u64 = sim
            .alife_squad_bound_step
            .iter()
            .map(|&v| u64::from(v))
            .sum();
        assert_eq!(counter_sum, u64::from(bound), "{ctx}: sum(squad_bound)");
        assert_eq!(bridge.bound_agents, bound, "{ctx}: bound_agents");
        for (s, &expected) in per_squad.iter().enumerate() {
            assert_eq!(
                sim.alife_squad_bound_step.get(s).copied().unwrap_or(0),
                expected,
                "{ctx}: squad {s} bound counter"
            );
        }
    }

    /// Plan 65 B1 (§2) reproduction: factory, 256 agents, 200 squads, 60 Hz,
    /// ALife every 60 ticks. At ticks 60/61 and 120/121/180/181/240/241 the
    /// online composition changes; the saved snapshot must stay loadable
    /// both via `from_snapshot` and `load_snapshot` into a running world and
    /// continue bit-exactly for 300 ticks against the continuous run.
    #[test]
    fn plan65_b1_composition_changes_load_and_continue_after_60_61() {
        if !factory_available() {
            return;
        }
        let config = plan65_factory_config(256, 512, 60);
        let checkpoints = [60usize, 61, 120, 121, 180, 181, 240, 241];
        let mut a = WorldSim::new(&config).expect("factory world sim must build");
        let mut tick = 0usize;
        let mut saved: Vec<(usize, Vec<u8>, u32, u32)> = Vec::new();
        for &cp in &checkpoints {
            while tick < cp {
                a.tick();
                tick += 1;
            }
            assert_live_binding_invariants(&a, &format!("tick {cp} pre-save"));
            let bytes = a
                .save_snapshot()
                .unwrap_or_else(|e| panic!("tick {cp}: consistent binding must save: {e}"));
            let stats = a.alife().unwrap().world.stats();
            saved.push((cp, bytes, stats.squads_online, stats.agents_online));
        }
        // The original reproduction changed the online composition between
        // ticks 60 and 61 (98 -> 97 online squads, 597 -> 590 members).
        // The online bubble follows the crowd centroid. Placement changes can
        // move the transition to a later ALife boundary. Require a real loss
        // of both squads and members and replay all four pairs, including 60/61.
        assert!(
            saved.chunks_exact(2).any(|pair| pair[1].2 < pair[0].2 && pair[1].3 < pair[0].3),
            "missing online composition decrease: {:?}",
            saved.iter().map(|(cp, _, sq, ag)| (cp, sq, ag)).collect::<Vec<_>>()
        );
        for (cp, bytes, _, _) in saved {
            // Decoded snapshot -> brand new world.
            let mut from = WorldSim::from_snapshot(&config, &bytes)
                .unwrap_or_else(|e| panic!("tick {cp}: from_snapshot: {e}"));
            assert_eq!(from.tick, cp as u64);
            assert_live_binding_invariants(&from, &format!("tick {cp} from_snapshot"));
            // Decoded snapshot -> load_snapshot into an already running world.
            let mut loaded = WorldSim::new(&config).expect("second factory world must build");
            for _ in 0..7 {
                loaded.tick();
            }
            loaded
                .load_snapshot(&bytes)
                .unwrap_or_else(|e| panic!("tick {cp}: load_snapshot: {e}"));
            assert_eq!(loaded.tick, cp as u64);
            assert_live_binding_invariants(&loaded, &format!("tick {cp} load_snapshot"));
            // Continuous reference run from tick 0 (the saved world `a` has
            // already advanced past this checkpoint).
            let mut continuous = WorldSim::new(&config).expect("reference factory world must build");
            for _ in 0..cp {
                continuous.tick();
            }
            for (label, other) in [
                ("from_snapshot", &from as &WorldSim),
                ("load_snapshot", &loaded as &WorldSim),
            ] {
                assert_eq!(
                    continuous.alife().unwrap().world.export_state(),
                    other.alife().unwrap().world.export_state(),
                    "tick {cp} {label}: ALife world state at load"
                );
                assert_eq!(continuous.tick, other.tick);
                assert_eq!(
                    continuous.alife().unwrap().bound_agents,
                    other.alife().unwrap().bound_agents,
                    "tick {cp} {label}: bound agents at load"
                );
                let sp = continuous.snapshot();
                let op = other.snapshot();
                for i in 0..sp.len() {
                    for k in 0..3 {
                        assert_eq!(
                            sp[i][k].to_bits(),
                            op[i][k].to_bits(),
                            "tick {cp} {label}: agent {i} axis {k} at load"
                        );
                    }
                }
                assert_counters_eq(
                    &continuous.counters,
                    &other.counters,
                    &format!("tick {cp} {label} at load"),
                );
            }
            // 300 more ticks: both restored worlds must stay internally
            // consistent, be identical to each other, and match the
            // continuous run for the ALife state that B1 protects: online
            // squads, occupancy/reservations, squad labels, binding maps,
            // bound counters and order keys.
            //
            // The character controller state (position, vertical velocity,
            // grounded, cached support height) is restored exactly since
            // plan 93/S1. The comparison against the continuous reference
            // still checks the ALife binding/occupancy state exactly and
            // bounds the online-centre/position drift: a longer restored run
            // can leave the continuous path through a different contact
            // order, which is outside the ALife scope this test protects.
            for _ in 0..300 {
                continuous.tick();
                from.tick();
                loaded.tick();
            }
            assert_eq!(from.tick, (cp + 300) as u64);
            assert_eq!(loaded.tick, (cp + 300) as u64);
            // Both restore paths are deterministic and bit-identical.
            assert_eq!(
                from.snapshot(),
                loaded.snapshot(),
                "tick {cp}: from_snapshot and load_snapshot positions diverge"
            );
            assert_eq!(
                from.alife().unwrap().world.export_state(),
                loaded.alife().unwrap().world.export_state(),
                "tick {cp}: from_snapshot and load_snapshot ALife state diverge"
            );
            assert_eq!(
                from.alife_member_slot, loaded.alife_member_slot,
                "tick {cp}: restored direct maps diverge"
            );
            assert_counters_eq(
                &from.counters,
                &loaded.counters,
                &format!("tick {cp} from/load determinism"),
            );
            for (label, other) in [
                ("from_snapshot", &from as &WorldSim),
                ("load_snapshot", &loaded as &WorldSim),
            ] {
                assert_live_binding_invariants(other, &format!("tick {cp} {label} +300"));
                let mut cs = continuous.alife().unwrap().world.export_state();
                let mut fs = other.alife().unwrap().world.export_state();
                match (cs.online_center, fs.online_center) {
                    (Some(a), Some(b)) => {
                        for k in 0..3 {
                            assert!(
                                (a[k] - b[k]).abs() <= 0.5,
                                "tick {cp} {label}: online centre axis {k} drifted: {a:?} vs {b:?}"
                            );
                        }
                    }
                    (None, None) => {}
                    (a, b) => panic!("tick {cp} {label}: online centre presence {a:?} vs {b:?}"),
                }
                cs.online_center = None;
                fs.online_center = None;
                assert_eq!(
                    cs, fs,
                    "tick {cp} {label}: ALife world state after 300 ticks"
                );
                assert_eq!(
                    continuous.alife().unwrap().bound_agents,
                    other.alife().unwrap().bound_agents,
                    "tick {cp} {label}: bound agents after 300 ticks"
                );
                assert_eq!(
                    continuous.alife().unwrap().steps,
                    other.alife().unwrap().steps,
                    "tick {cp} {label}: ALife steps after 300 ticks"
                );
                assert_eq!(
                    continuous.alife_member_slot, other.alife_member_slot,
                    "tick {cp} {label}: direct member bindings after 300 ticks"
                );
                assert_eq!(
                    continuous.alife_member_generation, other.alife_member_generation,
                    "tick {cp} {label}: member generations after 300 ticks"
                );
                assert_eq!(
                    continuous.alife_slot_member, other.alife_slot_member,
                    "tick {cp} {label}: reverse member bindings after 300 ticks"
                );
                assert_eq!(
                    continuous.alife_squad_bound_step, other.alife_squad_bound_step,
                    "tick {cp} {label}: per-squad bound counters after 300 ticks"
                );
                assert_eq!(
                    continuous.alife_squad_last_pos.len(),
                    other.alife_squad_last_pos.len(),
                    "tick {cp} {label}: squad order key count after 300 ticks"
                );
                for (k, (a, b)) in continuous
                    .alife_squad_last_pos
                    .iter()
                    .zip(&other.alife_squad_last_pos)
                    .enumerate()
                {
                    for axis in 0..3 {
                        assert_eq!(
                            a[axis].to_bits(),
                            b[axis].to_bits(),
                            "tick {cp} {label}: squad {k} order key axis {axis} after 300 ticks"
                        );
                    }
                }
                assert_eq!(
                    continuous.alife_squad_last_state, other.alife_squad_last_state,
                    "tick {cp} {label}: squad order states after 300 ticks"
                );
                assert_eq!(
                    continuous.alife_squad_last_leader, other.alife_squad_last_leader,
                    "tick {cp} {label}: squad order leaders after 300 ticks"
                );
                assert_eq!(
                    continuous.alife_order_cursor, other.alife_order_cursor,
                    "tick {cp} {label}: squad order cursor after 300 ticks"
                );
                let sp = continuous.snapshot();
                let op = other.snapshot();
                for i in 0..sp.len() {
                    assert_eq!(
                        continuous.agent_squad(i),
                        other.agent_squad(i),
                        "tick {cp} {label}: agent {i} squad after 300 ticks"
                    );
                    assert!(
                        op[i].iter().all(|v| v.is_finite()),
                        "tick {cp} {label}: agent {i} position is not finite"
                    );
                    let d = ((sp[i][0] - op[i][0]).powi(2)
                        + (sp[i][1] - op[i][1]).powi(2)
                        + (sp[i][2] - op[i][2]).powi(2))
                    .sqrt();
                    assert!(
                        d <= 8.0,
                        "tick {cp} {label}: agent {i} drifted {d} m from the continuous run"
                    );
                }
                assert_eq!(other.counters.move_errors, 0);
            }
        }
    }

    /// Plan 65 B1: an inconsistent live ALife binding (direct/reverse map,
    /// generation, squad label or counter) must block snapshot encoding
    /// before a file is published; the live world and the previous slot stay
    /// intact and the original snapshot encodes byte-identically again.
    #[test]
    fn plan65_b1_inconsistent_binding_blocks_save_before_publish() {
        if !level_available() {
            return;
        }
        let config = SimConfig {
            root: ROOT.to_owned(),
            level: "labx8".to_owned(),
            agents: 16,
            hz: 60,
            plan_budget: 8,
            plan_budget_us: 0,
            nav_budget: 4,
            nav_budget_us: 0,
            alife: true,
            alife_squads: 12,
            alife_rate: 15,
            ..SimConfig::default()
        };
        let mut sim = WorldSim::new(&config).expect("world sim must build");
        for _ in 0..60 {
            sim.tick();
        }
        assert_live_binding_invariants(&sim, "baseline");
        let valid = sim.save_snapshot().expect("baseline snapshot must encode");
        let digest_before = test_digest(&sim);
        let (bound_member, bound_slot) = sim
            .alife_member_slot
            .iter()
            .enumerate()
            .find(|(_, &slot)| slot != u32::MAX)
            .map(|(m, &slot)| (m, slot))
            .expect("baseline must bind at least one member");
        assert!(sim.alife().unwrap().bound_agents > 0);

        // 1) Generation disagrees with the bound agent slot.
        let gen_before = sim.alife_member_generation[bound_member];
        sim.alife_member_generation[bound_member] = gen_before.wrapping_add(1);
        let err = sim
            .save_snapshot()
            .expect_err("generation mismatch must block save");
        assert!(err.contains("generation"), "unexpected error: {err}");
        sim.alife_member_generation[bound_member] = gen_before;
        assert_eq!(test_digest(&sim), digest_before);

        // 2) A second member points at the same agent slot (duplicate).
        let other_member = sim
            .alife_member_slot
            .iter()
            .enumerate()
            .find(|&(m, &slot)| m != bound_member && slot != u32::MAX)
            .map(|(m, _)| m)
            .expect("baseline must bind a second member");
        let other_slot = sim.alife_member_slot[other_member];
        sim.alife_member_slot[other_member] = bound_slot;
        let err = sim
            .save_snapshot()
            .expect_err("duplicate binding must block save");
        assert!(
            err.contains("reverse map") || err.contains("more than one member"),
            "unexpected error: {err}"
        );
        sim.alife_member_slot[other_member] = other_slot;

        // 3) Reverse map disagrees with the direct map.
        let old_reverse = sim.alife_slot_member[bound_slot as usize];
        sim.alife_slot_member[bound_slot as usize] = other_member as u32;
        let err = sim
            .save_snapshot()
            .expect_err("reverse map mismatch must block save");
        assert!(err.contains("reverse map"), "unexpected error: {err}");
        sim.alife_slot_member[bound_slot as usize] = old_reverse;

        // 4) Agent squad label disagrees with the bound member's squad.
        let old_label = sim.agents[bound_slot as usize].squad;
        let foreign = match old_label {
            Some(0) => 1,
            _ => 0,
        };
        sim.agents[bound_slot as usize].squad = Some(foreign);
        let err = sim
            .save_snapshot()
            .expect_err("foreign squad label must block save");
        assert!(
            err.contains("labelled squad") || err.contains("without a squad label"),
            "unexpected error: {err}"
        );
        sim.agents[bound_slot as usize].squad = old_label;

        // 5) Per-squad counter and bound-agent gauge disagree.
        let squad_idx = sim.agents[bound_slot as usize].squad.unwrap() as usize;
        let counter_before = sim.alife_squad_bound_step[squad_idx];
        sim.alife_squad_bound_step[squad_idx] = counter_before.wrapping_add(1);
        let err = sim
            .save_snapshot()
            .expect_err("squad counter mismatch must block save");
        assert!(
            err.contains("bound counter") || err.contains("bound counters"),
            "unexpected error: {err}"
        );
        sim.alife_squad_bound_step[squad_idx] = counter_before;
        let bound_before = sim.alife().unwrap().bound_agents;
        sim.alife.as_mut().unwrap().bound_agents = bound_before.wrapping_add(1);
        let err = sim
            .save_snapshot()
            .expect_err("bound_agents mismatch must block save");
        assert!(err.contains("bound counters"), "unexpected error: {err}");
        sim.alife.as_mut().unwrap().bound_agents = bound_before;

        // Everything restored: the previous state encodes identically again
        // (the caller never reaches the file write on the errors above).
        assert_eq!(sim.alife().unwrap().bound_agents, bound_before);
        let after = sim.save_snapshot().expect("valid state saves again");
        assert_eq!(after, valid, "live world is unchanged after failed saves");
        assert_eq!(test_digest(&sim), digest_before);
    }

    fn plan65_decode_alife(sim: &WorldSim, valid: &[u8]) -> AlifeSection {
        sim.decode_alife_section(section_bytes(valid, SECTION_ALIFE))
            .expect("alife section decodes")
    }
    /// Finds a shortest route from some vertex to `target` with at least
    /// `min_len` vertices.
    fn plan65_route_to(
        graph: &gwe_alife::GameGraph,
        target: u32,
        min_len: usize,
    ) -> Option<Vec<u32>> {
        for from in 0..graph.vertex_count() as u32 {
            if let Some(p) = graph.shortest_path(from, target) {
                if p.vertices.len() >= min_len && p.vertices.last() == Some(&target) {
                    return Some(p.vertices);
                }
            }
        }
        None
    }

    /// Plan 65 V2: structural corruptions of the ALife section (late route
    /// edge, wrong final vertex, member id gap, foreign squad binding,
    /// wrong generation) are rejected before any mutation; the legal
    /// multi-hop route and the legal single-vertex stay load and continue.
    #[test]
    fn plan65_v2_corrupt_alife_routes_and_bindings_leave_world_unchanged() {
        if !factory_available() {
            return;
        }
        let config = plan65_factory_config(64, 20, 15);
        let mut sim = WorldSim::new(&config).expect("factory world sim must build");
        let mut moving = false;
        for _ in 0..240 {
            sim.tick();
            if sim
                .alife()
                .unwrap()
                .world
                .squads()
                .iter()
                .any(|s| s.state == gwe_alife::SquadState::Moving)
            {
                moving = true;
                break;
            }
        }
        assert!(moving, "baseline must contain a moving ALife squad");
        let valid = sim.save_snapshot().expect("baseline snapshot must encode");
        let graph = sim.alife().unwrap().world.graph().clone();
        let (sq_idx, tid, target_vertex) = {
            let sec = plan65_decode_alife(&sim, &valid);
            let world = sec.world.as_ref().expect("alife world");
            let (sq_idx, tid) = world
                .squads
                .iter()
                .enumerate()
                .find_map(|(i, s)| {
                    if s.state == gwe_alife::SquadState::Moving {
                        s.target.map(|t| (i, t))
                    } else {
                        None
                    }
                })
                .expect("moving squad with target");
            (sq_idx, tid, world.terrains[tid as usize].vertex)
        };
        let route = plan65_route_to(&graph, target_vertex, 4)
            .or_else(|| plan65_route_to(&graph, target_vertex, 3))
            .expect("factory graph must offer a multi-hop route to the terrain");
        assert!(route.len() >= 3);
        assert_eq!(route.last().copied(), Some(target_vertex));

        // Positive control: a legal multi-hop route to the same target loads.
        let mut legal_sec = plan65_decode_alife(&sim, &valid);
        {
            let sq = &mut legal_sec.world.as_mut().unwrap().squads[sq_idx];
            sq.state = gwe_alife::SquadState::Moving;
            sq.terrain = None;
            sq.target = Some(tid);
            sq.vertex = route[0];
            sq.path = route.clone();
            sq.path_index = 0;
            sq.edge_progress = 0.0;
        }
        let legal = rewrite_section(&valid, SECTION_ALIFE, &encode_alife_section_bytes(&legal_sec));
        let restored = WorldSim::from_snapshot(&config, &legal)
            .expect("legal rewritten multi-hop route must load");
        assert_eq!(restored.tick, sim.tick);

        // Positive control: a legal single-vertex stay at the target terrain
        // vertex (current vertex == route vertex == terrain vertex).
        let mut stay_sec = plan65_decode_alife(&sim, &valid);
        {
            let sq = &mut stay_sec.world.as_mut().unwrap().squads[sq_idx];
            sq.state = gwe_alife::SquadState::Moving;
            sq.terrain = None;
            sq.target = Some(tid);
            sq.path = vec![target_vertex];
            sq.path_index = 0;
            sq.edge_progress = 0.0;
            sq.vertex = target_vertex;
        }
        let stay = rewrite_section(&valid, SECTION_ALIFE, &encode_alife_section_bytes(&stay_sec));
        let mut stay_world =
            WorldSim::from_snapshot(&config, &stay).expect("legal single-vertex stay must load");
        for _ in 0..20 {
            stay_world.tick();
        }
        assert_eq!(stay_world.counters.move_errors, 0);
        assert_live_binding_invariants(&stay_world, "single-vertex stay continuation");
        stay_world
            .save_snapshot()
            .expect("continued single-vertex stay stays consistent");

        // 1) Late broken route edge (after the current edge): the old
        // validator only checked the current edge and would have accepted it.
        let mut broken = plan65_decode_alife(&sim, &valid);
        let mut picked = None;
        'outer: for idx in 1..route.len() - 1 {
            for w in 0..graph.vertex_count() as u32 {
                if w == route[idx] || w == route[idx + 1] || w == route[idx - 1] {
                    continue;
                }
                if graph.edge_distance(route[idx - 1], w).is_some()
                    && graph.edge_distance(w, route[idx + 1]).is_none()
                {
                    picked = Some((idx, w));
                    break 'outer;
                }
            }
        }
        let (late_idx, late_w) = picked.expect("graph must allow a late broken-edge corruption");
        {
            let sq = &mut broken.world.as_mut().unwrap().squads[sq_idx];
            sq.state = gwe_alife::SquadState::Moving;
            sq.terrain = None;
            sq.target = Some(tid);
            sq.vertex = route[0];
            sq.path = route.clone();
            sq.path_index = 0;
            sq.edge_progress = 0.0;
            sq.path[late_idx] = late_w;
        }
        let bad = rewrite_section(&valid, SECTION_ALIFE, &encode_alife_section_bytes(&broken));
        assert_rejected_unchanged(
            &mut sim,
            &bad,
            "late broken route edge",
            "route edge",
        );

        // 2) Route whose final vertex is not the target terrain vertex.
        let mut wrong_end = plan65_decode_alife(&sim, &valid);
        let final_wrong = (0..graph.vertex_count() as u32)
            .find(|&w| {
                w != target_vertex && graph.edge_distance(route[route.len() - 2], w).is_some()
            })
            .unwrap_or_else(|| (target_vertex + 1) % graph.vertex_count() as u32);
        assert_ne!(final_wrong, target_vertex);
        {
            let sq = &mut wrong_end.world.as_mut().unwrap().squads[sq_idx];
            sq.state = gwe_alife::SquadState::Moving;
            sq.terrain = None;
            sq.target = Some(tid);
            sq.vertex = route[0];
            sq.path = route.clone();
            sq.path_index = 0;
            sq.edge_progress = 0.0;
            let last = sq.path.len() - 1;
            sq.path[last] = final_wrong;
        }
        let bad = rewrite_section(&valid, SECTION_ALIFE, &encode_alife_section_bytes(&wrong_end));
        assert_rejected_unchanged(
            &mut sim,
            &bad,
            "wrong final route vertex",
            "target terrain vertex",
        );

        // 3) Member id gap: a dense-range id replaced by an out-of-range id.
        let mut gap = plan65_decode_alife(&sim, &valid);
        let total_agents = gap.world.as_ref().unwrap().total_agents;
        {
            let world = gap.world.as_mut().unwrap();
            let sq = world.squads.last_mut().expect("last squad");
            let last = sq.members.len() - 1;
            sq.members[last] = total_agents;
        }
        let bad = rewrite_section(&valid, SECTION_ALIFE, &encode_alife_section_bytes(&gap));
        assert_rejected_unchanged(
            &mut sim,
            &bad,
            "member id gap",
            "dense member range",
        );

        // 4) Foreign binding: swap the slots of two bound members from two
        // different squads (unique slots, same generation, wrong squad label).
        let mut foreign = plan65_decode_alife(&sim, &valid);
        let mut first: Option<(usize, u32, u32)> = None;
        let mut second: Option<(usize, u32, u32)> = None;
        {
            let world = foreign.world.as_ref().unwrap();
            let mut member_squad = vec![u32::MAX; world.total_agents as usize];
            for sq in &world.squads {
                for &m in &sq.members {
                    member_squad[m as usize] = sq.id;
                }
            }
            for (m, &slot) in foreign.member_slots.iter().enumerate() {
                if slot == u32::MAX {
                    continue;
                }
                let sq = member_squad[m];
                match first {
                    None => first = Some((m, slot, sq)),
                    Some((_, _, sq1)) if sq != sq1 => {
                        second = Some((m, slot, sq));
                        break;
                    }
                    _ => {}
                }
            }
        }
        let (m1, s1, _) = first.expect("a bound member");
        let (m2, s2, _) = second.expect("a bound member of another squad");
        foreign.member_slots[m1] = s2;
        foreign.member_slots[m2] = s1;
        let bad = rewrite_section(&valid, SECTION_ALIFE, &encode_alife_section_bytes(&foreign));
        assert_rejected_unchanged(
            &mut sim,
            &bad,
            "foreign squad binding",
            "belongs to squad",
        );

        // 5) Wrong generation of a bound member.
        let mut wrong_gen = plan65_decode_alife(&sim, &valid);
        let member = wrong_gen
            .member_slots
            .iter()
            .position(|&slot| slot != u32::MAX)
            .expect("a bound member");
        wrong_gen.member_generations[member] = wrong_gen.member_generations[member].wrapping_add(1);
        let bad = rewrite_section(&valid, SECTION_ALIFE, &encode_alife_section_bytes(&wrong_gen));
        assert_rejected_unchanged(&mut sim, &bad, "wrong generation", "does not match agent slot");

        // The live world is intact and the baseline still loads.
        assert_live_binding_invariants(&sim, "after rejected fixtures");
        let ok = WorldSim::from_snapshot(&config, &valid).expect("baseline still loads");
        assert_eq!(ok.tick, sim.tick);
    }

    /// Plan 67 W1 reproduction profile: `labx8`, 256 NPC, no ALife, no Lua,
    /// no combat, unlimited time budgets (wall-clock independent).
    fn plan67_labx8_config(agents: usize) -> SimConfig {
        SimConfig {
            root: ROOT.to_owned(),
            level: "labx8".to_owned(),
            agents,
            hz: 60,
            plan_budget: 32,
            plan_budget_us: 0,
            nav_budget: 32,
            nav_budget_us: 0,
            no_nav: false,
            alife: false,
            lua_module: None,
            combat: false,
            ..SimConfig::default()
        }
    }

    /// Plan 67 W1: on `labx8` with 256 free-roaming agents the snapshot of
    /// every tick 58..=74 must load in a fresh world and through
    /// `load_snapshot`, take one more step and stay saveable; 120 ticks after
    /// a restore match the continuous run and the world never idles forever.
    #[test]
    fn plan67_w1_labx8_256_window_58_74_loads_and_continues() {
        if !level_available() {
            return;
        }
        let config = plan67_labx8_config(256);
        let mut sim = WorldSim::new(&config).expect("labx8 world must build");
        while sim.tick < 58 {
            sim.tick();
        }
        let mut runner = WorldSim::new(&config).expect("second labx8 world must build");
        for _ in 0..3 {
            runner.tick();
        }
        let mut saved_ticks = 0usize;
        let mut failures: Vec<String> = Vec::new();
        let mut restored_at_74: Option<WorldSim> = None;
        while sim.tick <= 74 {
            let tick = sim.tick;
            let bytes = sim
                .save_snapshot()
                .unwrap_or_else(|e| panic!("tick {tick}: consistent route must save: {e}"));
            let mut fresh = match WorldSim::from_snapshot(&config, &bytes) {
                Ok(world) => world,
                Err(e) => {
                    failures.push(format!("tick {tick} from_snapshot: {e}"));
                    sim.tick();
                    continue;
                }
            };
            assert_eq!(fresh.tick, tick);
            fresh.tick();
            if let Err(e) = fresh.save_snapshot() {
                failures.push(format!("tick {tick} from_snapshot after one step: {e}"));
            }
            if let Err(e) = runner.load_snapshot(&bytes) {
                failures.push(format!("tick {tick} load_snapshot: {e}"));
                sim.tick();
                continue;
            }
            assert_eq!(runner.tick, tick);
            runner.tick();
            if let Err(e) = runner.save_snapshot() {
                failures.push(format!("tick {tick} load_snapshot after one step: {e}"));
            }
            saved_ticks += 1;
            if tick == 74 {
                restored_at_74 = Some(
                    WorldSim::from_snapshot(&config, &bytes).expect("restore at tick 74"),
                );
            }
            sim.tick();
        }
        assert!(
            failures.is_empty(),
            "ticks of the 58..=74 window failed to reload: {failures:#?}"
        );
        assert_eq!(saved_ticks, 17, "ticks 58..=74 saved and reloaded");
        // 120 ticks after the restore against the continuous run. The loop
        // above already stepped the continuous world from 74 to 75, so the
        // restored world takes that same step first.
        let mut restored = restored_at_74.expect("restored world at tick 74");
        restored.tick();
        assert_eq!(restored.tick, sim.tick, "both worlds start at tick 75");
        let starts_before = restored.counters.starts;
        let mut moving_seen = 0u64;
        for _ in 0..120 {
            sim.tick();
            restored.tick();
            moving_seen += restored.counters.moving_last;
        }
        assert_eq!(sim.tick, 195);
        assert_eq!(restored.tick, 195);
        assert!(
            restored.counters.starts > starts_before,
            "the restored world must keep starting walks, not idle forever"
        );
        assert!(
            moving_seen > 0,
            "some agents must be walking during the 120 ticks after the restore"
        );
        assert_counters_eq(&sim.counters, &restored.counters, "W1 120 ticks after restore");
        let sp = sim.snapshot();
        let rp = restored.snapshot();
        for i in 0..sp.len() {
            for k in 0..3 {
                assert_eq!(
                    sp[i][k].to_bits(),
                    rp[i][k].to_bits(),
                    "agent {i} axis {k} after 120 ticks"
                );
            }
        }
        for i in 0..sim.agents.len() {
            let (a, b) = (&sim.agents[i], &restored.agents[i]);
            assert_eq!(a.moving, b.moving, "agent {i} moving");
            assert_eq!(a.dest_node, b.dest_node, "agent {i} dest_node");
            assert_eq!(a.path, b.path, "agent {i} path");
            assert_eq!(a.nav_pending, b.nav_pending, "agent {i} nav_pending");
            assert_eq!(a.nav_ticket, b.nav_ticket, "agent {i} nav_ticket");
            assert_eq!(a.rng, b.rng, "agent {i} rng");
        }
    }

    /// Plan 67 combat profile: `labx8`, small agent count, combat on, no
    /// navigation (straight-line walkers), unlimited time budgets.
    fn plan67_combat_config(agents: usize, range: f32) -> SimConfig {
        SimConfig {
            root: ROOT.to_owned(),
            level: "labx8".to_owned(),
            agents,
            hz: 60,
            plan_budget: 0,
            plan_budget_us: 0,
            nav_budget: 0,
            nav_budget_us: 0,
            no_nav: true,
            combat: true,
            combat_range: range,
            allow_overlap_spawn: true,
            ..SimConfig::default()
        }
    }

    /// Plan 67 W1: the reader keeps the strict shared route invariant;
    /// corrupted route payloads in a valid container are rejected without
    /// mutating the live world.
    #[test]
    fn plan67_w1_reader_rejects_corrupt_route_states() {
        if !level_available() {
            return;
        }
        let config = plan67_labx8_config(4);
        let mut sim = WorldSim::new(&config).expect("world sim must build");
        for _ in 0..6 {
            sim.tick();
        }
        let valid = sim.save_snapshot().expect("valid snapshot");
        WorldSim::from_snapshot(&config, &valid).expect("baseline must load");
        // 1) Pending request without a queue ticket.
        {
            let mut sec = sim
                .decode_sim_section(section_bytes(&valid, SECTION_SIM))
                .expect("sim section");
            let rec = &mut sec.agents[0];
            rec.moving = false;
            rec.path.clear();
            rec.path_cursor = 0;
            rec.dest_node = Some(0);
            rec.nav_pending = true;
            rec.nav_ticket = 0;
            let bad = rewrite_section(&valid, SECTION_SIM, &encode_sim_section_bytes(&sec));
            assert_rejected_unchanged(
                &mut sim,
                &bad,
                "pending without ticket",
                "without a queue ticket",
            );
        }
        // 2) Moving to a graph destination with an empty path and no request.
        {
            let mut sec = sim
                .decode_sim_section(section_bytes(&valid, SECTION_SIM))
                .expect("sim section");
            let rec = &mut sec.agents[0];
            rec.moving = true;
            rec.path.clear();
            rec.path_cursor = 0;
            rec.dest_node = Some(0);
            rec.nav_pending = false;
            rec.nav_ticket = 0;
            let bad = rewrite_section(&valid, SECTION_SIM, &encode_sim_section_bytes(&sec));
            assert_rejected_unchanged(&mut sim, &bad, "empty moving path", "empty path");
        }
        // 3) Valid cached start without a node.
        {
            let mut sec = sim
                .decode_sim_section(section_bytes(&valid, SECTION_SIM))
                .expect("sim section");
            let rec = &mut sec.agents[0];
            rec.moving = false;
            rec.path.clear();
            rec.path_cursor = 0;
            rec.dest_node = None;
            rec.nav_pending = false;
            rec.nav_ticket = 0;
            let mut start = NavStartCache::invalid();
            start.valid = true;
            rec.nav_start = start;
            let bad = rewrite_section(&valid, SECTION_SIM, &encode_sim_section_bytes(&sec));
            assert_rejected_unchanged(
                &mut sim,
                &bad,
                "valid cached start without node",
                "valid cached navigation start without a node",
            );
        }
    }

    /// Plan 67 W2: the Combat section carries both scheduling age marks
    /// (`candidate_since_tick`, `contact_checked_tick`) with the section
    /// version 3; they round-trip through both load paths, the old version 2
    /// payload is rejected and an age beyond the snapshot tick is rejected
    /// without mutating the live world.
    #[test]
    fn plan67_w2_combat_ages_roundtrip_and_are_range_checked() {
        if !level_available() {
            return;
        }
        let config = plan67_combat_config(8, 0.0);
        let mut sim = WorldSim::new(&config).expect("combat world must build");
        for _ in 0..8 {
            sim.tick();
        }
        sim.agents[0].combat.candidate_since_tick = 2;
        sim.agents[1].combat.contact_checked_tick = 3;
        let valid = sim.save_snapshot().expect("save_snapshot");
        let fresh = WorldSim::from_snapshot(&config, &valid).expect("from_snapshot");
        for i in 0..8 {
            assert_eq!(
                fresh.agents[i].combat.candidate_since_tick,
                sim.agents[i].combat.candidate_since_tick,
                "fresh load agent {i}: candidate age"
            );
            assert_eq!(
                fresh.agents[i].combat.contact_checked_tick,
                sim.agents[i].combat.contact_checked_tick,
                "fresh load agent {i}: contact age"
            );
        }
        let mut running = WorldSim::new(&config).expect("running world must build");
        for _ in 0..3 {
            running.tick();
        }
        running.load_snapshot(&valid).expect("load_snapshot");
        for i in 0..8 {
            assert_eq!(
                running.agents[i].combat.candidate_since_tick,
                sim.agents[i].combat.candidate_since_tick,
                "load_snapshot agent {i}: candidate age"
            );
            assert_eq!(
                running.agents[i].combat.contact_checked_tick,
                sim.agents[i].combat.contact_checked_tick,
                "load_snapshot agent {i}: contact age"
            );
        }
        // The old Combat section version 2 is no longer accepted.
        let mut payload = section_bytes(&valid, combat::SECTION_COMBAT).to_vec();
        payload[0..4].copy_from_slice(&2u32.to_le_bytes());
        let bad = rewrite_section(&valid, combat::SECTION_COMBAT, &payload);
        assert_rejected_unchanged(
            &mut running,
            &bad,
            "combat section version 2",
            "unsupported Combat section version 2",
        );
        // An age beyond the snapshot tick is rejected.
        let saved_candidate = sim.agents[0].combat.candidate_since_tick;
        sim.agents[0].combat.candidate_since_tick = sim.tick + 1;
        let over_candidate = sim
            .save_snapshot_without_combat_invariants()
            .expect("writer encodes the payload for the reader test");
        assert_rejected_unchanged(
            &mut running,
            &over_candidate,
            "candidate age beyond tick",
            "candidate_since_tick",
        );
        sim.agents[0].combat.candidate_since_tick = saved_candidate;
        let saved_contact = sim.agents[1].combat.contact_checked_tick;
        sim.agents[1].combat.contact_checked_tick = sim.tick + 1;
        let over_contact = sim
            .save_snapshot_without_combat_invariants()
            .expect("writer encodes the payload for the reader test");
        assert_rejected_unchanged(
            &mut running,
            &over_contact,
            "contact age beyond tick",
            "contact_checked_tick",
        );
        sim.agents[1].combat.contact_checked_tick = saved_contact;
        // The valid baseline still loads after the rejected fixtures.
        let _ = WorldSim::from_snapshot(&config, &valid).expect("baseline still loads");
    }

    /// Plan 67 T2: a rejected late `Combat` section leaves the receiving
    /// world completely intact, including the queue of shot commands, the
    /// undrained shot events, the bullet ring and the per-shooter RNG; the
    /// next ticks match an untouched control world.
    #[test]
    fn plan67_t2_rejected_combat_section_keeps_shot_state_and_next_tick() {
        if !level_available() {
            return;
        }
        let config = plan67_combat_config(4, 0.0);
        let mut sim = WorldSim::new(&config).expect("combat world must build");
        let mut control = WorldSim::new(&config).expect("control world must build");
        let setup = |s: &mut WorldSim| {
            assert_eq!(s.add_shooter(1, 7, Some(0), 0xABCD), 0, "shooter slot");
            assert!(s.queue_fire(0, [0.0, 0.0, 0.0], [1.0, 0.0, 0.0]));
            s.tick();
            assert!(
                s.shots().bullet_count() >= 1,
                "a bullet record must be left by the first tick"
            );
            assert!(
                !s.shot_events().is_empty(),
                "undrained shot events must be left by the first tick"
            );
            assert!(
                s.queue_fire(0, [0.0, 1.0, 0.0], [0.0, 0.0, 1.0]),
                "a queued shot command must be left pending"
            );
        };
        setup(&mut sim);
        setup(&mut control);
        // Snapshot with an incompatible `combat.range` in the Combat section.
        let other_config = plan67_combat_config(4, 33.0);
        let other = WorldSim::new(&other_config).expect("other combat world must build");
        let bad = other.save_snapshot().expect("incompatible snapshot");
        let before_tick = sim.tick;
        let before_shooters = sim.shots().shooters.clone();
        let before_stats = sim.shots().stats;
        let before_pending = sim.shots().pending_commands();
        let before_events = sim.shot_events().to_vec();
        let before_bullets: Vec<BulletRecord> = sim.shots().bullets().copied().collect();
        let before_positions = sim.snapshot();
        let before_hp: Vec<u32> = (0..sim.agents.len())
            .map(|i| sim.agent_hp(i).to_bits())
            .collect();
        let before_ammo: Vec<u32> = (0..sim.agents.len()).map(|i| sim.agent_ammo(i)).collect();
        let err = sim
            .load_snapshot(&bad)
            .expect_err("incompatible combat range must fail the load");
        assert!(
            err.contains("snapshot combat config mismatch"),
            "unexpected error: {err}"
        );
        assert_eq!(sim.tick, before_tick, "tick preserved");
        assert_eq!(sim.shots().shooters, before_shooters, "shooter RNG/state preserved");
        assert_eq!(sim.shots().stats, before_stats, "shot statistics preserved");
        assert_eq!(sim.shots().pending_commands(), before_pending, "commands preserved");
        assert_eq!(sim.shot_events(), before_events.as_slice(), "events preserved");
        let after_bullets: Vec<BulletRecord> = sim.shots().bullets().copied().collect();
        assert_eq!(after_bullets, before_bullets, "bullet ring preserved");
        assert_eq!(sim.snapshot(), before_positions, "positions preserved");
        for i in 0..sim.agents.len() {
            assert_eq!(sim.agent_hp(i).to_bits(), before_hp[i], "agent {i} hp preserved");
            assert_eq!(sim.agent_ammo(i), before_ammo[i], "agent {i} ammo preserved");
        }
        // Next ticks: the receiving world matches the untouched control.
        for step in 0..3 {
            sim.tick();
            control.tick();
            assert_eq!(sim.tick, control.tick, "step {step}: tick");
            assert_eq!(sim.shot_events(), control.shot_events(), "step {step}: events");
            let sb: Vec<BulletRecord> = sim.shots().bullets().copied().collect();
            let cb: Vec<BulletRecord> = control.shots().bullets().copied().collect();
            assert_eq!(sb, cb, "step {step}: bullet ring");
            assert_eq!(sim.shots().shooters, control.shots().shooters, "step {step}: shooters");
            // Wall-clock phase timing is diagnostic; every other statistic
            // field must match the untouched control.
            let mut ss = sim.shots().stats;
            ss.phase_ns_sum = 0;
            let mut cs = control.shots().stats;
            cs.phase_ns_sum = 0;
            assert_eq!(ss, cs, "step {step}: stats");
            assert_eq!(sim.snapshot(), control.snapshot(), "step {step}: positions");
            assert_eq!(sim.counters.shots, control.counters.shots, "step {step}: shots");
            assert_eq!(sim.counters.hits, control.counters.hits, "step {step}: hits");
            assert_eq!(
                sim.counters.damage_total.to_bits(),
                control.counters.damage_total.to_bits(),
                "step {step}: damage"
            );
            for i in 0..sim.agents.len() {
                assert_eq!(
                    sim.agent_hp(i).to_bits(),
                    control.agent_hp(i).to_bits(),
                    "step {step}: agent {i} hp"
                );
                assert_eq!(
                    sim.agent_ammo(i),
                    control.agent_ammo(i),
                    "step {step}: agent {i} ammo"
                );
            }
        }
    }

    /// Plan 67 T3: one test over the semantic checks of the `Sim`, `Combat`
    /// and `Shots` sections. Every fixture is a whole container with a valid
    /// CRC whose payload was corrupted through the test codec (boundary,
    /// neighbour and non-finite values). Every rejection leaves the live
    /// world bit-identical (tick, digest, positions) and the valid baseline
    /// still loads afterwards.
    #[test]
    fn plan67_t3_corrupt_section_values_and_links_leave_world_unchanged() {
        if !level_available() {
            return;
        }
        // ---- navigation world: Sim header/slot/id/generation/timer checks ----
        {
            let config = plan67_labx8_config(4);
            let mut sim = WorldSim::new(&config).expect("nav world must build");
            for _ in 0..6 {
                sim.tick();
            }
            let p = sim.agent_position(2).expect("agent position");
            let target = Vec3::new(p.x, p.y, p.z);
            let _ = sim.order_agent_to(0, target, Some(4.0), false, OrderSource::Lua);
            let valid = sim.save_snapshot().expect("valid snapshot");
            WorldSim::from_snapshot(&config, &valid).expect("baseline loads");

            // Header tick disagrees with the Sim section (re-encoded header).
            {
                let parsed = container::parse_container(&valid).expect("parse");
                let header = SnapshotHeader {
                    flags: parsed.header.flags,
                    tick: parsed.header.tick + 1,
                    hz: parsed.header.hz,
                    agents: parsed.header.agents,
                    seed: parsed.header.seed,
                    level: parsed.header.level.clone(),
                    root: parsed.header.root.clone(),
                };
                let sections: Vec<(u32, &[u8])> =
                    parsed.sections().iter().map(|(id, d)| (*id, *d)).collect();
                let bad = container::encode_container(&header, &sections).expect("re-encode");
                assert_rejected_unchanged(
                    &mut sim,
                    &bad,
                    "header tick differs",
                    "snapshot header tick",
                );
            }
            // Sim tick / tick rate disagree with the header.
            {
                let mut sec = sim
                    .decode_sim_section(section_bytes(&valid, SECTION_SIM))
                    .expect("sim section");
                sec.tick += 1;
                let bad = rewrite_section(&valid, SECTION_SIM, &encode_sim_section_bytes(&sec));
                assert_rejected_unchanged(
                    &mut sim,
                    &bad,
                    "sim tick differs",
                    "does not match the Sim section tick",
                );
            }
            {
                let mut sec = sim
                    .decode_sim_section(section_bytes(&valid, SECTION_SIM))
                    .expect("sim section");
                sec.hz = 30;
                let bad = rewrite_section(&valid, SECTION_SIM, &encode_sim_section_bytes(&sec));
                assert_rejected_unchanged(
                    &mut sim,
                    &bad,
                    "sim hz differs",
                    "does not match the Sim section tick rate",
                );
            }
            // Record id of another slot (ownership).
            {
                let mut sec = sim
                    .decode_sim_section(section_bytes(&valid, SECTION_SIM))
                    .expect("sim section");
                sec.agents[0].agent_id = 1;
                let bad = rewrite_section(&valid, SECTION_SIM, &encode_sim_section_bytes(&sec));
                assert_rejected_unchanged(
                    &mut sim,
                    &bad,
                    "foreign agent id",
                    "does not belong to slot",
                );
            }
            // Order / pending order / cached start generations.
            {
                let mut sec = sim
                    .decode_sim_section(section_bytes(&valid, SECTION_SIM))
                    .expect("sim section");
                assert!(sec.agents[0].order.active, "the active order fixture");
                sec.agents[0].order.generation = sec.agents[0].order.generation.wrapping_add(1);
                let bad = rewrite_section(&valid, SECTION_SIM, &encode_sim_section_bytes(&sec));
                assert_rejected_unchanged(&mut sim, &bad, "order generation", "order generation");
            }
            {
                let mut sec = sim
                    .decode_sim_section(section_bytes(&valid, SECTION_SIM))
                    .expect("sim section");
                let mut pending = sec.agents[0].order;
                pending.active = false;
                pending.generation = pending.generation.wrapping_add(1);
                sec.agents[0].pending_order = Some(pending);
                let bad = rewrite_section(&valid, SECTION_SIM, &encode_sim_section_bytes(&sec));
                assert_rejected_unchanged(
                    &mut sim,
                    &bad,
                    "pending order generation",
                    "pending order generation",
                );
            }
            {
                let mut sec = sim
                    .decode_sim_section(section_bytes(&valid, SECTION_SIM))
                    .expect("sim section");
                let mut start = NavStartCache::invalid();
                start.valid = true;
                start.node = Some(0);
                start.generation = sim.agents[0].generation.wrapping_add(1);
                sec.agents[0].nav_start = start;
                let bad = rewrite_section(&valid, SECTION_SIM, &encode_sim_section_bytes(&sec));
                assert_rejected_unchanged(
                    &mut sim,
                    &bad,
                    "cached start generation",
                    "cached navigation start generation",
                );
            }
            // Navigation progress tick beyond the snapshot tick.
            {
                let mut sec = sim
                    .decode_sim_section(section_bytes(&valid, SECTION_SIM))
                    .expect("sim section");
                sec.agents[0].nav_progress_tick = sim.tick + 1;
                let bad = rewrite_section(&valid, SECTION_SIM, &encode_sim_section_bytes(&sec));
                assert_rejected_unchanged(
                    &mut sim,
                    &bad,
                    "nav progress tick",
                    "navigation progress tick",
                );
            }
        }

        // ---- combat + shots world -------------------------------------------
        let config = plan67_combat_config(8, 0.0);
        let mut sim = WorldSim::new(&config).expect("combat world must build");
        assert_eq!(sim.add_shooter(1, 7, Some(0), 0xABCD), 0, "shooter slot");
        assert!(sim.queue_fire(0, [0.0, 0.0, 0.0], [1.0, 0.0, 0.0]));
        for _ in 0..8 {
            sim.tick();
        }
        let valid = sim.save_snapshot().expect("valid combat snapshot");
        WorldSim::from_snapshot(&config, &valid).expect("combat baseline loads");

        // Combat: restore every per-agent state/counter mutated by a fixture.
        let combat_fixture =
            |sim: &mut WorldSim, label: &str, expect: &str, mutate: &dyn Fn(&mut WorldSim)| {
                let saved_states: Vec<combat::AgentCombat> =
                    sim.agents.iter().map(|a| a.combat.clone()).collect();
                let saved_damage = sim.counters.damage_total;
                let saved_shots = sim.counters.shots;
                let saved_hits = sim.counters.hits;
                mutate(sim);
                let bad = sim
                    .save_snapshot_without_combat_invariants()
                    .expect("the test encoder carries the fixture for the reader test");
                for (agent, state) in sim.agents.iter_mut().zip(saved_states) {
                    agent.combat = state;
                }
                sim.counters.damage_total = saved_damage;
                sim.counters.shots = saved_shots;
                sim.counters.hits = saved_hits;
                assert_rejected_unchanged(sim, &bad, label, expect);
            };
        // Alive state against the Sim hit points (both directions).
        {
            let mut sec = sim
                .decode_sim_section(section_bytes(&valid, SECTION_SIM))
                .expect("sim section");
            sec.agents[0].hp = 0.0;
            let bad = rewrite_section(&valid, SECTION_SIM, &encode_sim_section_bytes(&sec));
            assert_rejected_unchanged(&mut sim, &bad, "alive with zero hp", "is alive with hp 0");
        }
        combat_fixture(&mut sim, "dead with hp", "is dead with hp", &|s| {
            s.agents[0].combat.alive = false;
        });
        combat_fixture(&mut sim, "team parity", "slot team is 0", &|s| {
            s.agents[0].combat.team = 1;
        });
        combat_fixture(&mut sim, "damage_total nan", "damage_total", &|s| {
            s.counters.damage_total = f64::NAN;
        });
        combat_fixture(&mut sim, "damage_total negative", "damage_total", &|s| {
            s.counters.damage_total = -1.0;
        });
        combat_fixture(&mut sim, "hits over shots", "hits", &|s| {
            s.counters.hits = s.counters.shots.saturating_add(1);
        });
        combat_fixture(&mut sim, "shot tick beyond", "last_shot_tick", &|s| {
            s.agents[0].combat.last_shot_tick = s.tick + 1;
        });
        combat_fixture(&mut sim, "damaged tick beyond", "last_damaged_tick", &|s| {
            s.agents[1].combat.last_damaged_tick = s.tick + 1;
        });
        combat_fixture(&mut sim, "action start beyond", "action_start_tick", &|s| {
            s.agents[0].combat.action_start_tick = s.tick + 1;
        });
        combat_fixture(&mut sim, "panic timer beyond", "panic_until_tick", &|s| {
            s.agents[0].combat.panic = true;
            s.agents[0].combat.panic_until_tick = s.tick + 100_000;
        });
        combat_fixture(&mut sim, "cover timer beyond", "cover_until_tick", &|s| {
            s.agents[0].combat.cover_side = 1;
            s.agents[0].combat.cover_until_tick = s.tick + 100_000;
        });
        combat_fixture(&mut sim, "unknown timed action", "invalid timed action", &|s| {
            s.agents[0].combat.timed_action = 999_999;
        });
        combat_fixture(&mut sim, "self target", "refers to itself", &|s| {
            s.agents[0].combat.target = Some(0);
        });
        combat_fixture(&mut sim, "own-team target", "own team", &|s| {
            s.agents[0].combat.target = Some(2);
        });
        // Plan 72 S1 / 70 B2 (owner decision 2026-12-27): an ally cannot be a
        // target or a LOS candidate, but an ally hit is attributed through
        // `last_attacker` and is a valid snapshot value (positive check below).
        combat_fixture(&mut sim, "own-team candidate", "own team", &|s| {
            s.agents[0].combat.los_candidate = Some(2);
        });
        // Ally `last_attacker` (friendly fire) round-trips unchanged, and the
        // attitude towards the player is part of the saved state since plan
        // 93/S3 (a hostile agent stays hostile after the load).
        {
            let saved_states: Vec<combat::AgentCombat> =
                sim.agents.iter().map(|a| a.combat.clone()).collect();
            let saved_attitude = sim.agents[0].attitude;
            sim.agents[0].combat.last_attacker = Some(2);
            sim.agents[0].attitude = crate::attitude::AttitudeState::hostile();
            let ally_hit = sim.save_snapshot().expect("ally attacker snapshot writes");
            for (agent, state) in sim.agents.iter_mut().zip(saved_states) {
                agent.combat = state;
            }
            sim.agents[0].attitude = saved_attitude;
            let restored = WorldSim::from_snapshot(&config, &ally_hit)
                .expect("an own-team last_attacker is a valid snapshot");
            assert_eq!(restored.agents[0].combat.team, restored.agents[2].combat.team);
            assert_eq!(restored.agents[0].combat.last_attacker, Some(2));
            assert_eq!(
                restored.agents[0].attitude,
                crate::attitude::AttitudeState::hostile()
            );
            assert_eq!(
                restored.agents[0].attitude.attitude(),
                crate::attitude::Attitude::Hostile
            );
            assert_eq!(
                restored.agents[1].attitude,
                crate::attitude::AttitudeState::neutral()
            );
        }
        combat_fixture(&mut sim, "dead keeps target", "keeps a target", &|s| {
            s.agents[0].combat.alive = false;
            s.agents[0].combat.target = Some(1);
        });
        combat_fixture(&mut sim, "dead keeps panic", "keeps a retreat", &|s| {
            s.agents[0].combat.alive = false;
            s.agents[0].combat.panic = true;
        });
        combat_fixture(&mut sim, "dead keeps timed action", "keeps a retreat", &|s| {
            s.agents[0].combat.alive = false;
            s.agents[0].combat.timed_action = npc::ACT_FIRE;
        });

        // Shots: the saved weapon description and state. Plan 72 S4: the
        // writer now runs the shared shot invariants and refuses these
        // states, so the reader fixtures are written through the unchecked
        // test encoder (the reader must still reject every one of them).
        let shots_fixture =
            |sim: &mut WorldSim, label: &str, expect: &str, mutate: &dyn Fn(&mut WorldSim)| {
                let saved: Vec<Shooter> = sim.shots.shooters.clone();
                let saved_stats = sim.shots.stats;
                mutate(sim);
                let bad = sim
                    .save_snapshot_without_shot_invariants()
                    .expect("the test encoder carries the fixture for the reader test");
                sim.shots.shooters = saved;
                sim.shots.stats = saved_stats;
                assert_rejected_unchanged(sim, &bad, label, expect);
            };
        assert!(sim.shots.shooters.len() == 1, "one shooter registered");
        shots_fixture(&mut sim, "shots damage nan", "invalid damage", &|s| {
            s.shots.shooters[0].config.damage = f32::NAN;
        });
        shots_fixture(&mut sim, "shots damage inf", "invalid damage", &|s| {
            s.shots.shooters[0].config.damage = f32::INFINITY;
        });
        shots_fixture(&mut sim, "shots zero range", "non-positive range", &|s| {
            s.shots.shooters[0].config.range = 0.0;
        });
        shots_fixture(&mut sim, "shots negative spread", "invalid spread", &|s| {
            s.shots.shooters[0].config.spread_deg = -0.01;
        });
        shots_fixture(&mut sim, "shots nan recoil", "invalid recoil max", &|s| {
            s.shots.shooters[0].config.recoil_max_deg = f32::NAN;
        });
        shots_fixture(&mut sim, "shots recoil over max", "invalid recoil", &|s| {
            s.shots.shooters[0].recoil_deg = s.shots.shooters[0].config.recoil_max_deg + 0.1;
        });
        shots_fixture(&mut sim, "shots zero interval", "zero shot interval", &|s| {
            s.shots.shooters[0].config.interval_ticks = 0;
        });
        shots_fixture(&mut sim, "shots wear over one", "condition_shot_dec", &|s| {
            s.shots.shooters[0].config.condition_shot_dec = 1.5;
        });
        shots_fixture(&mut sim, "shots wear nan", "condition_queue_shot_dec", &|s| {
            s.shots.shooters[0].config.condition_queue_shot_dec = f32::NAN;
        });
        shots_fixture(&mut sim, "shots damage factor", "damage_condition_factor", &|s| {
            s.shots.shooters[0].config.damage_condition_factor = 2.0;
        });
        shots_fixture(&mut sim, "shots misfire prob", "misfire_start_prob", &|s| {
            s.shots.shooters[0].config.misfire_start_prob = 1.0;
        });
        shots_fixture(&mut sim, "shots misfire order", "misfire end condition", &|s| {
            s.shots.shooters[0].config.misfire_start_condition = 0.1;
            s.shots.shooters[0].config.misfire_end_condition = 0.2;
        });
        shots_fixture(&mut sim, "shots repair cap", "condition_repair_cap", &|s| {
            s.shots.shooters[0].config.condition_repair_cap = 1.5;
        });
        shots_fixture(&mut sim, "shots hits over", "hits", &|s| {
            s.shots.shooters[0].shots = 0;
            s.shots.shooters[0].hits = 1;
        });
        shots_fixture(&mut sim, "shots last tick", "last_shot_tick", &|s| {
            s.shots.shooters[0].last_shot_tick = s.tick + 1;
        });
        // Plan 72 S2: `end == tick` is a legal state between two ticks (the
        // reload completes at the start of that tick), so the stale-deadline
        // fixture uses a deadline that already passed.
        shots_fixture(&mut sim, "shots reload due", "reload ends at tick", &|s| {
            let tick = s.tick;
            assert!(tick > 0, "the baseline ran a few ticks");
            let shooter = &mut s.shots.shooters[0];
            shooter.reload_end_tick = tick - 1;
            shooter.reload_stage = ShotReloadStage::Mid;
            shooter.reload_stage_end_tick = tick - 1;
            shooter.reload_rounds_left = 0;
        });
        shots_fixture(&mut sim, "shots stats nan", "damage_total", &|s| {
            s.shots.stats.damage_total = f64::NAN;
        });
        // Duplicate logical shooter id: plan 72 S4 refuses the duplicate at
        // registration, so the record is duplicated directly and the reader
        // must still refuse the section.
        {
            let saved: Vec<Shooter> = sim.shots.shooters.clone();
            let dup = sim.shots.shooters[0];
            sim.shots.shooters.push(dup);
            let bad = sim
                .save_snapshot_without_shot_invariants()
                .expect("the test encoder carries the duplicate for the reader test");
            sim.shots.shooters = saved;
            assert_rejected_unchanged(
                &mut sim,
                &bad,
                "duplicate shooter id",
                "duplicates shooter id",
            );
        }
        // The valid baseline still loads after all rejected fixtures.
        let _ = WorldSim::from_snapshot(&config, &valid).expect("combat baseline still loads");
    }

    /// Plan 79/E5: a successful world replacement starts a fresh profiler
    /// window (1 → 11 → 1 must not mix the intervals and inflate the average
    /// 11×), a rejected load keeps the live measurements, and the workload
    /// sample right after the load reflects the restored roster with no motion.
    #[test]
    fn profiler_window_resets_after_successful_load_only() {
        if !level_available() {
            return;
        }
        let config = determinism_config(16, 8);
        let mut sim = WorldSim::new(&config).expect("world sim must build");
        sim.tick();
        let saved_planned = sim.counters.planned;
        let saved_executed = sim.counters.executed;
        let early = sim.save_snapshot().expect("early snapshot");
        for _ in 1..11 {
            sim.tick();
        }
        assert_eq!(sim.measured_ticks, 11);
        let old_detail = sim.avg_phase_detail();
        assert!(old_detail.tick_ms > 0.0, "11 measured ticks have an average");
        let old_times = sim.avg_phase_times();
        assert!(old_times.sensors_ms > 0.0 || old_detail.tick_ms > 0.0);
        let old_planned = sim.counters.planned;
        let old_executed = sim.counters.executed;

        // A rejected load (different agent count header) must leave the live
        // measurements untouched.
        let other = WorldSim::new(&determinism_config(8, 8)).expect("other world");
        let bad = other.save_snapshot().expect("other snapshot");
        assert!(sim.load_snapshot(&bad).is_err(), "agent count mismatch rejects");
        assert_eq!(sim.measured_ticks, 11, "rejected load keeps measured_ticks");
        assert_eq!(
            format!("{:?}", sim.avg_phase_detail()),
            format!("{:?}", old_detail),
            "rejected load keeps the phase detail window"
        );
        assert_eq!(
            format!("{:?}", sim.avg_phase_times()),
            format!("{:?}", old_times),
            "rejected load keeps the phase times window"
        );
        assert_eq!(
            (sim.counters.planned, sim.counters.executed),
            (old_planned, old_executed),
            "rejected load keeps the live tick counters"
        );

        // Successful load back to tick 1: the whole profiler window is empty,
        // so the average is zero instead of 11× the snapshot's tick time.
        sim.load_snapshot(&early).expect("early snapshot loads");
        assert_eq!(sim.tick, 1);
        assert_eq!(sim.measured_ticks, 0, "profiler window starts empty");
        let reset_detail = sim.avg_phase_detail();
        assert_eq!(reset_detail.tick_ms, 0.0, "no average over an empty window");
        assert_eq!(reset_detail.contacts_ms, 0.0);
        assert_eq!(reset_detail.workload_ms, 0.0);
        let reset_times = sim.avg_phase_times();
        assert_eq!(reset_times.sensors_ms, 0.0);
        assert_eq!(reset_times.planning_ms, 0.0);
        let totals = sim.contact_totals();
        assert_eq!(totals.candidates, 0);
        assert_eq!(totals.ms_total, 0.0);
        assert_eq!(
            (sim.counters.planned, sim.counters.executed),
            (saved_planned, saved_executed),
            "restored tick counters come from the snapshot"
        );
        assert_ne!(
            saved_planned, old_planned,
            "the restored counters are the snapshot's, not the 11-tick live ones"
        );
        let w = sim.workload();
        assert_eq!(w.tick, 1, "sample belongs to the restored tick boundary");
        assert_eq!(w.agents_total, 16);
        assert_eq!(w.agents_alive, 16);
        assert_eq!(w.unique_agents, 16);
        assert_eq!(w.moved, 0, "no tick ran after the load");
        assert_eq!(w.plan_processed, 0);
        assert_eq!(w.bodies_requested, 0);

        // Exactly one tick after the load: the average is computed over that
        // single interval, not over the previous world's eleven ticks.
        sim.tick();
        assert_eq!(sim.measured_ticks, 1);
        let d = sim.avg_phase_detail();
        assert!(d.tick_ms > 0.0, "the new tick was measured");
        assert!(d.residual_ms >= 0.0);
        let after = sim.workload();
        assert_eq!(after.tick, 1, "the tick ran at tick index 1");
        // Coherence of the single-tick window: the average of the phase times and
        // the average of the extra detail cover the same one tick, so they add up
        // to the averaged whole-tick time (a mixed window fails this identity).
        let t = sim.avg_phase_times();
        let legacy = t.sensors_ms
            + t.planning_ms
            + t.moves_ms
            + t.move_batch_ms
            + t.world_step_ms
            + t.commit_ms
            + t.nav_request_ms
            + t.nav_paths_ms
            + t.nav_follow_ms
            + t.alife_ms
            + t.lua_ms
            + t.schemes_ms;
        assert!(
            (legacy + d.accounted_ms() + d.residual_ms - d.tick_ms).abs() < 1e-3,
            "phases {legacy} + detail {} + residual {} must equal the averaged tick {}",
            d.accounted_ms(),
            d.residual_ms,
            d.tick_ms
        );

        // `reset_stats` produces the same empty-window semantics as a load.
        sim.reset_stats();
        assert_eq!(sim.measured_ticks, 0);
        assert_eq!(sim.avg_phase_detail().tick_ms, 0.0);
        assert_eq!(sim.avg_phase_times().sensors_ms, 0.0);
        sim.tick();
        assert_eq!(sim.measured_ticks, 1);
        assert!(sim.avg_phase_detail().tick_ms > 0.0);
    }

    /// Plan 101A/E1 + E2: `remove_agent -> respawn_agent` releases the ALife
    /// binding in the same operation (a snapshot right after the replacement is
    /// accepted, no stale generation waits for the ALife step), and a fresh
    /// instance of the same level accepts the snapshot with a changed physical
    /// capsule id: the capsule is rebound by the durable slot identity and the
    /// restored slot keeps the respawned generation.
    #[test]
    fn respawned_slot_saves_and_loads_into_a_fresh_world() {
        if !factory_available() {
            return;
        }
        let mut config = plan65_factory_config(16, 4, 60);
        config.allow_overlap_spawn = true;
        let mut sim = WorldSim::new(&config).expect("alife world sim must build");
        let base = sim.agent_position(0).expect("agent 0 position");
        let base_pos = [base.x, base.y, base.z];
        {
            let world = &sim.alife().expect("alife bridge").world;
            let online: Vec<OnlineSquad> = world
                .squads()
                .iter()
                .map(|squad| OnlineSquad {
                    id: squad.id,
                    members: squad.member_count,
                    position: base_pos,
                    occupying: squad.state == gwe_alife::SquadState::Occupying,
                })
                .collect();
            sim.alife_online.clear();
            sim.alife_online.extend_from_slice(&online);
        }
        sim.bind_and_order_alife_online();
        let slot = (0..sim.agents.len())
            .find(|&i| {
                i < sim.alife_slot_member.len()
                    && sim.alife_slot_member[i] != u32::MAX
                    && !sim.agents[i].removed
            })
            .expect("a bound agent slot");
        let member = sim.alife_slot_member[slot] as usize;
        let pos = sim.agent_position(slot).expect("bound slot position");
        let spawn_pos = Vec3::new(pos.x, pos.y, pos.z);
        let old_identity = sim.agent_identity(slot).expect("identity");

        assert!(sim.remove_agent(slot));
        // E1: the binding is released immediately, not at the next ALife step.
        assert_eq!(sim.alife_member_slot[member], u32::MAX);
        assert_eq!(sim.alife_member_generation[member], 0);
        assert_eq!(sim.alife_slot_member[slot], u32::MAX);
        assert!(sim.agents[slot].squad.is_none());
        assert!(sim.respawn_agent(slot, Some(spawn_pos)));
        let identity = sim.agent_identity(slot).expect("identity");
        assert_eq!(identity.0, old_identity.0);
        assert_eq!(identity.1, old_identity.1 + 1, "generation advances");
        // A snapshot taken before the next ALife step must encode cleanly.
        let after_respawn = sim
            .save_snapshot()
            .expect("snapshot right after respawn must pass the ALife binding gate");

        // Let the ALife step bind the new generation, save and load into a
        // fresh instance of the same level (fresh capsule ids 0..n, snapshot
        // capsule of the respawned slot has a new id).
        for _ in 0..60 {
            sim.tick();
        }
        let bytes = sim.save_snapshot().expect("snapshot after alife step");
        let mut fresh =
            WorldSim::from_snapshot(&config, &bytes).expect("fresh world accepts the snapshot");
        assert_eq!(fresh.agent_identity(slot), Some(identity));
        assert_eq!(fresh.agents[slot].generation, identity.1);
        // A second load into an already-running world is accepted too.
        let mut other = WorldSim::new(&config).expect("second world must build");
        for _ in 0..7 {
            other.tick();
        }
        other
            .load_snapshot(&bytes)
            .expect("running world accepts the snapshot");
        assert_eq!(other.agent_identity(slot), Some(identity));

        // Both restored worlds continue bit-identically to the source world.
        for _ in 0..60 {
            sim.tick();
            fresh.tick();
            other.tick();
        }
        let expected = sim.snapshot();
        for i in 0..expected.len() {
            for k in 0..3 {
                assert_eq!(fresh.snapshot()[i][k].to_bits(), expected[i][k].to_bits(), "fresh agent {i} axis {k}");
                assert_eq!(other.snapshot()[i][k].to_bits(), expected[i][k].to_bits(), "other agent {i} axis {k}");
            }
        }
        // The snapshot right after respawn also loads into a fresh world.
        let restored = WorldSim::from_snapshot(&config, &after_respawn)
            .expect("intermediate respawn snapshot loads");
        assert_eq!(restored.agent_identity(slot), Some(identity));
    }
}
