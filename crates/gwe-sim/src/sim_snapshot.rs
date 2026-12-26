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
//! | 1 | `Sim` | tick, agent count, hz, dt, GOAP plan budget, brain cursor, per-agent record |
//! | 2 | `Counters` | [`TickCounters`], [`PhaseTimes`], `measured_ticks`; the trailing `u64 resnapped` is optional for readers (older snapshots without it load as 0; older builds cannot read newer snapshots) |
//! | 3 | `Nav` | nav presence, budgets, floor tolerance, picker, y offset, `PathLimits`, `PathOptions` |
//! | 4 | `Alife` | ALife section version, bridge counters, `alife_rate`, full offline ALife world state |
//! | 5 | `Lua` | Lua presence and module name (VM state is not serializable) |
//! | 6 | `Combat` | real-combat state (`--combat`, wave 12) |
//! | 7 | `Logic` | scheme/selector logic state (wave 18A): per-agent scheme runtime and logic counters (optional on load: a snapshot without the section keeps the freshly built walker state) |
//! | 8 | `Shots` | shot/bullet manager state (optional: written only when the manager was used; absent in old snapshots) |
//! | 9 | `Script` | script store index + mirror fields (`gwe-sim::script_store::ScriptStore`, plan 50 §3.5): optional, written only when the store has records; Lua record tables (`db.storage[id]`, `pstor`) are still not serialised |
//!
//! A per-agent record holds the ECS components (`Position`, `Velocity`,
//! `Goal`, `Agent`), the physics character id and full
//! [`CharacterState`](gwe_physics::CharacterState) (position, accumulated
//! vertical velocity, grounded flag), the full [`AgentSim`] state (destination
//! point, walk/path state, RNG, squad label, speed, speed ramp step) and the
//! GOAP brain (goal, plan, step cursor, dirty flag, world state, LOD tier). All
//! floats are written as raw bit patterns so a load restores the exact bit state.
//!
//! # Known limitations (honest scope)
//!
//! * **Lua VM**: Lua state cannot be serialized. On load the module is opened
//!   fresh (`scripts/<module>/main.lua`): module variables, armed timers and
//!   bridge counters are reset. Events queued by the previous tick are gone.
//! * **Physics characters**: the full character state exposed by the physics
//!   contract (`position`, `vertical_velocity`, `grounded`) is stored and
//!   restored through `set_character_state`; on a backend without that method
//!   the trait fallback degrades to `set_character_position` (loses vertical
//!   velocity / grounded). Dynamic rigid bodies / ragdolls are not part of the
//!   world sim; only the static level trimesh and the kinematic character
//!   capsules exist.
//! * **`SimConfig` root path** is stored in the header for diagnostics only;
//!   the level name, agent count, tick rate and ALife/Lua flags are checked on
//!   load and a mismatch is an error.
//! * **Offline ALife world**: full state (config, terrains, squads, member
//!   ids, online centre, stats) is stored in the `Alife` section and imported
//!   into the freshly built `AlifeWorld` (same routing graph from the level
//!   assets); the bridge build diagnostics are informational and keep the
//!   values of the freshly built world.

use gwe_alife::{AlifeConfig, AlifeStats, AlifeWorldState, SmartTerrain, Squad, SquadState};
use gwe_physics::CharacterState;
use gwe_world::snapshot::{
    self as container, ParsedSnapshot, Reader, SnapshotError, SnapshotHeader, Writer,
};
use gwe_world::AgentState;

use super::*;
use gwe_goap::WorldState;
use gwe_goap::{ActionId, GoalId};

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
/// Version of the `Alife` section payload (version 2 added the full offline
/// world state, version 3 the plan 58 A1/A2 member bindings and order keys;
/// container format version 2).
pub const ALIFE_SECTION_VERSION: u32 = 3;

/// Fixed prefix of the `Sim` section (before the per-agent records).
// Fixed prefix of the `Sim` section: tick u64, count u64, hz u32, dt f32,
// max_plans_per_tick u64, time_budget_us u64, chunk u64, brain_cursor u64.

/// Decoded per-agent state of one `Sim` record.
struct AgentRecord {
    position: CVec3,
    velocity: CVec3,
    goal: CVec3,
    agent_id: u64,
    hp: f32,
    max_hp: f32,
    agent_state: AgentState,
    character: u32,
    character_state: CharacterState,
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
}

/// Decoded `Sim` section.
struct SimSection {
    tick: u64,
    hz: u32,
    dt: f32,
    budget_max: u64,
    budget_time_us: u64,
    budget_chunk: u64,
    brain_cursor: u64,
    agents: Vec<AgentRecord>,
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
    squad_last_pos: Vec<[f32; 3]>,
    squad_last_state: Vec<u8>,
    squad_last_leader: Vec<(u32, u32)>,
}

/// Decoded `Lua` section.
struct LuaSection {
    present: bool,
    module: String,
    event_budget: u64,
    tick_interval: u64,
    command_budget: u64,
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
    fn write_snapshot_record(
        &self,
        w: &mut Writer,
        ecs: (CVec3, CVec3, CVec3, u64, f32, f32, AgentState),
        char_state: CharacterState,
        brain: &AgentBrain,
        tier: Tier,
    ) {
        let (position, velocity, goal, agent_id, hp, max_hp, agent_state) = ecs;
        w.f32(position.x);
        w.f32(position.y);
        w.f32(position.z);
        w.f32(velocity.x);
        w.f32(velocity.y);
        w.f32(velocity.z);
        w.f32(goal.x);
        w.f32(goal.y);
        w.f32(goal.z);
        w.u64(agent_id);
        w.f32(hp);
        w.f32(max_hp);
        w.u8(match agent_state {
            AgentState::Idle => 0,
            AgentState::Patrol => 1,
            AgentState::Combat => 2,
            AgentState::Flee => 3,
        });
        w.u32(self.character.0);
        write_vec3(w, char_state.position);
        w.f32(char_state.vertical_velocity);
        w.bool(char_state.grounded);
        write_vec3(w, self.point);
        w.bool(self.moving);
        w.u32(self.stuck_ticks);
        w.u32(self.idle_ticks);
        w.u64(self.rng);
        w.u32(self.goals_reached);
        w.u32(self.path.len() as u32);
        for node in &self.path {
            w.u32(*node);
        }
        w.u32(self.path_cursor as u32);
        match self.dest_node {
            Some(node) => {
                w.bool(true);
                w.u32(node);
            }
            None => {
                w.bool(false);
                w.u32(0);
            }
        }
        w.bool(self.nav_pending);
        w.u32(self.nav_attempts);
        w.u64(self.nav_retry_tick);
        write_vec3(w, self.steer_target);
        write_vec3(w, self.heading);
        match self.squad {
            Some(squad) => {
                w.bool(true);
                w.u32(squad);
            }
            None => {
                w.bool(false);
                w.u32(0);
            }
        }
        w.f32(self.speed);
        w.u32(self.cur_steps);
        match brain.goal {
            Some(g) => {
                w.bool(true);
                w.u32(g);
            }
            None => {
                w.bool(false);
                w.u32(0);
            }
        }
        w.u32(brain.plan.len() as u32);
        for action in &brain.plan {
            w.u32(*action);
        }
        w.u32(brain.step as u32);
        w.bool(brain.dirty);
        for word in brain.ws.fact_words() {
            w.u64(*word);
        }
        for val in brain.ws.num_vals() {
            w.f32(*val);
        }
        w.u8(match tier {
            Tier::Full => 0,
            Tier::Reduced => 1,
            Tier::Offline => 2,
        });
        // Plan 58 D1/D2/D3 per-agent order and navigation state.
        write_order_intent(w, &self.order);
        let empty_order = OrderIntent::inactive();
        w.bool(self.pending_order.is_some());
        write_order_intent(w, self.pending_order.as_ref().unwrap_or(&empty_order));
        w.bool(self.pending_goal.is_some());
        w.u32(self.pending_goal.unwrap_or(0));
        w.u64(self.nav_ticket);
        {
            let s = &self.nav_start;
            w.bool(s.valid);
            w.bool(s.node.is_some());
            w.u32(s.node.unwrap_or(0));
            w.u32(s.generation);
            w.u32(s.revision);
            w.u64(s.graph_revision);
            write_vec3(w, s.pos);
        }
        w.u32(self.nav_search_failures);
        w.u32(self.nav_exec_failures);
        w.u64(self.nav_progress_tick);
    }
}

/// Reads the per-agent GOAP brain cursor out of a [`BrainSet`] using only its
/// public API: a clone with all brains forced to `Tier::Full`, an unlimited
/// candidate set (every brain dirty with a dummy goal) and a budget of one
/// plan per tick selects `candidates[cursor % n]` on its `plan_tick` call. The
/// internal cursor is always `< total <= n`, so the selected index is the exact
/// cursor.
fn probe_brain_cursor(brains: &BrainSet) -> Result<usize, String> {
    let n = brains.len();
    if n <= 1 {
        return Ok(0);
    }
    let mut clone = brains.clone();
    for i in 0..n {
        let _ = clone.set_tier(i, Tier::Full);
    }
    clone.set_plan_budget(PlanBudget {
        max_plans_per_tick: 1,
        time_budget_us: 0,
        chunk: 1,
    });
    let mut domain = gwe_goap::Domain::new();
    let goal = domain.add_goal(gwe_goap::GoalDef::new("snapshot_cursor_probe"));
    for brain in clone.brains_mut().iter_mut() {
        brain.goal = Some(goal);
        brain.plan.clear();
        brain.step = 0;
        brain.dirty = true;
    }
    let limits = gwe_goap::PlanLimits::default();
    let _ = clone.plan_tick(&domain, &limits, 0);
    let mut selected: Option<usize> = None;
    let mut count = 0usize;
    for (i, brain) in clone.brains().iter().enumerate() {
        if !brain.dirty {
            selected = Some(i);
            count += 1;
        }
    }
    if count != 1 {
        return Err(format!(
            "brain cursor probe selected {count} agents (expected exactly 1)"
        ));
    }
    selected.ok_or_else(|| "brain cursor probe selected no agent".to_owned())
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

impl WorldSim {
    /// Serialises the complete simulation state into a versioned `GWESNAP`
    /// container (see the module docs for the sections).
    ///
    /// This is an explicit call, not part of the tick: the hot path stays
    /// allocation-free.
    pub fn save_snapshot(&self) -> Result<Vec<u8>, String> {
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

        let sim = self
            .encode_sim_section()
            .map_err(|e| format!("cannot encode Sim section: {e}"))?;
        let counters = encode_counters(&self.counters, &self.times, self.measured_ticks);
        let nav = self.encode_nav_section();
        let alife = self.encode_alife_section();
        let lua = self.encode_lua_section();
        let combat = self
            .encode_combat_section()
            .map_err(|e| format!("cannot encode Combat section: {e}"))?;
        let logic = self.encode_logic_section();
        let shots_section = self.encode_shots_section();
        let mut sections: Vec<(u32, &[u8])> = vec![
            (SECTION_SIM, &sim),
            (SECTION_COUNTERS, &counters),
            (SECTION_NAV, &nav),
            (SECTION_ALIFE, &alife),
            (SECTION_LUA, &lua),
            (combat::SECTION_COMBAT, &combat),
            (SECTION_LOGIC, &logic),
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
        container::encode_container(&header, &sections)
            .map_err(|e| format!("cannot encode snapshot container: {e}"))
    }

    /// Restores a snapshot into this world. The world must have been built for
    /// the same level, agent count, tick rate and ALife/Lua layers as the
    /// snapshot (a mismatch returns a descriptive error and leaves the world
    /// untouched).
    ///
    /// The Lua module is re-opened fresh and the offline ALife world keeps its
    /// current state (see the module docs for the exact limitations).
    pub fn load_snapshot(&mut self, bytes: &[u8]) -> Result<(), String> {
        let parsed = container::parse_container(bytes)
            .map_err(|e| format!("cannot load snapshot: {e}"))?;
        self.restore_parsed(&parsed)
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
            config.agents,
            config.hz,
            config.alife,
            config.lua_module.is_some(),
        )?;
        let mut sim = Self::new(config)?;
        sim.restore_parsed(&parsed)?;
        Ok(sim)
    }

    fn encode_sim_section(&self) -> Result<Vec<u8>, SnapshotError> {
        let n = self.agents.len();
        let mut w = Writer::with_capacity(96 + n * 320);
        w.u64(self.tick);
        w.u64(n as u64);
        w.u32(self.hz);
        w.f32(self.dt);
        let budget = self.brains.plan_budget();
        w.u64(budget.max_plans_per_tick as u64);
        w.u64(budget.time_budget_us);
        w.u64(budget.chunk as u64);
        let cursor = probe_brain_cursor(&self.brains)
            .map_err(SnapshotError::InvalidData)?;
        w.u64(cursor as u64);
        for i in 0..n {
            let agent = &self.agents[i];
            let missing = |what: &str| {
                SnapshotError::InvalidData(format!("agent {i} has no {what} component"))
            };
            let pos = self
                .world
                .get::<Position>(agent.entity)
                .ok_or_else(|| missing("Position"))?
                .0;
            let vel = self
                .world
                .get::<Velocity>(agent.entity)
                .ok_or_else(|| missing("Velocity"))?
                .0;
            let goal = self
                .world
                .get::<Goal>(agent.entity)
                .ok_or_else(|| missing("Goal"))?
                .0;
            let comp = self
                .world
                .get::<Agent>(agent.entity)
                .ok_or_else(|| missing("Agent"))?;
            let char_state = self
                .physics
                .character_state(agent.character)
                .ok_or_else(|| {
                    SnapshotError::InvalidData(format!(
                        "agent {i} has no physics character {}",
                        agent.character.0
                    ))
                })?;
            let brain = self
                .brains
                .brain(i)
                .ok_or_else(|| SnapshotError::InvalidData(format!("agent {i} has no brain")))?;
            let tier = self.brains.tier(i).unwrap_or(Tier::Full);
            agent.write_snapshot_record(
                &mut w,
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
            );
        }
        Ok(w.finish())
    }

    fn encode_nav_section(&self) -> Vec<u8> {
        let mut w = Writer::with_capacity(96);
        w.bool(self.nav.is_some());
        w.u64(self.nav_budget as u64);
        w.u64(self.nav_budget_us);
        w.f32(self.nav_floor_tolerance);
        w.bool(self.nav_pick_cheap);
        w.f32(self.nav_y_offset);
        w.u32(self.nav_limits.max_expansions);
        w.u32(self.nav_limits.max_path_nodes);
        w.f32(self.nav_limits.heuristic_weight);
        w.f32(self.nav_limits.snap_distance);
        w.bool(self.nav_options.allow_steep);
        w.f32(self.nav_options.steep_penalty);
        w.f32(self.nav_options.steep.max_dy);
        w.f32(self.nav_options.steep.max_angle_deg);
        // Plan 58 D3: ticket counter, graph revision and the live ticket queue.
        w.u64(self.nav_ticket_next);
        w.u64(self.nav_graph_revision);
        w.u32(self.nav_tickets.len() as u32);
        for &(ticket, agent) in &self.nav_tickets {
            w.u64(ticket);
            w.u32(agent as u32);
        }
        w.finish()
    }

    fn encode_alife_section(&self) -> Vec<u8> {
        let mut w = Writer::with_capacity(512);
        w.u32(ALIFE_SECTION_VERSION);
        let bridge = self.alife.as_ref();
        w.bool(bridge.is_some());
        w.u64(bridge.map_or(0, |a| a.steps));
        w.f64(bridge.map_or(0.0, |a| a.step_ms_sum));
        w.f64(bridge.map_or(0.0, |a| a.step_ms_max));
        w.u32(bridge.map_or(0, |a| a.online_squads_last));
        w.u32(bridge.map_or(0, |a| a.online_agents_last));
        w.u64(bridge.map_or(0, |a| a.orders_issued));
        w.u32(bridge.map_or(0, |a| a.bound_agents));
        w.u64(bridge.map_or(0, |a| a.orders_skipped));
        w.u64(self.alife_rate);
        if let Some(bridge) = bridge {
            write_alife_state(&mut w, &bridge.world.export_state());
        }
        // Plan 58 A1/A2: member bindings and order dedupe/cursor state.
        w.u32(self.alife_order_cursor.min(u32::MAX as usize) as u32);
        let members = self.alife_member_slot.len();
        w.u32(members as u32);
        for k in 0..members {
            w.u32(self.alife_member_slot[k]);
            w.u32(self.alife_member_generation[k]);
        }
        let squads = self.alife_squad_last_pos.len();
        w.u32(squads as u32);
        for k in 0..squads {
            let p = self.alife_squad_last_pos[k];
            w.f32(p[0]);
            w.f32(p[1]);
            w.f32(p[2]);
            w.u8(
                self.alife_squad_last_state
                    .get(k)
                    .copied()
                    .unwrap_or(0xFF),
            );
            let (id, gen) = self
                .alife_squad_last_leader
                .get(k)
                .copied()
                .unwrap_or((u32::MAX, u32::MAX));
            w.u32(id);
            w.u32(gen);
        }
        w.finish()
    }

    fn encode_lua_section(&self) -> Vec<u8> {
        let mut w = Writer::with_capacity(64);
        let bridge = self.lua.as_ref();
        w.bool(bridge.is_some());
        w.str(bridge.map_or("", |l| l.module.as_str()));
        w.u64(bridge.map_or(0, |l| l.event_budget as u64));
        w.u64(bridge.map_or(0, |l| l.tick_interval));
        w.u64(bridge.map_or(0, |l| l.command_budget as u64));
        w.finish()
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
        let tick = r.u64()?;
        let agent_count = r.u64()? as usize;
        let hz = r.u32()?;
        let dt = r.f32()?;
        let budget_max = r.u64()?;
        let budget_time_us = r.u64()?;
        let budget_chunk = r.u64()?;
        let brain_cursor = r.u64()?;
        if agent_count != self.agents.len() {
            return Err(SnapshotError::InvalidData(format!(
                "Sim section holds {agent_count} agents, the world has {}",
                self.agents.len()
            )));
        }
        if brain_cursor >= agent_count as u64 && agent_count > 0 {
            return Err(SnapshotError::InvalidData(format!(
                "brain cursor {brain_cursor} is out of range for {agent_count} agents"
            )));
        }
        let nav_nodes = self.nav.as_ref().map(|g| g.node_count());
        let mut agents = Vec::with_capacity(agent_count);
        for i in 0..agent_count {
            let position = read_cvec3(&mut r, "agent position")?;
            let velocity = read_cvec3(&mut r, "agent velocity")?;
            let goal = read_cvec3(&mut r, "agent goal")?;
            let agent_id = r.u64()?;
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
            let character = r.u32()?;
            if character != self.agents[i].character.0 {
                return Err(SnapshotError::InvalidData(format!(
                    "agent {i} character id mismatch: snapshot {}, world {}",
                    character, self.agents[i].character.0
                )));
            }
            let character_position = read_vec3(&mut r, "character position")?;
            let character_vertical_velocity = read_finite(&mut r, "character vertical velocity")?;
            let character_grounded = r.bool()?;
            let character_state = CharacterState::new(
                character_position,
                character_vertical_velocity,
                character_grounded,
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
            agents.push(AgentRecord {
                position,
                velocity,
                goal,
                agent_id,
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
            });
        }
        if !r.is_empty() {
            return Err(SnapshotError::InvalidData(format!(
                "Sim section has {} trailing bytes",
                r.remaining()
            )));
        }
        Ok(SimSection {
            tick,
            hz,
            dt,
            budget_max,
            budget_time_us,
            budget_chunk,
            brain_cursor,
            agents,
        })
    }

    fn decode_nav_section(&self, data: &[u8]) -> Result<NavSection, SnapshotError> {
        let mut r = Reader::new(data);
        let nav_loaded = r.bool()?;
        let nav_budget = r.u64()?;
        let nav_budget_us = r.u64()?;
        let nav_floor_tolerance = r.f32()?;
        let nav_pick_cheap = r.bool()?;
        let nav_y_offset = r.f32()?;
        let limits = PathLimits::default()
            .max_expansions(r.u32()?)
            .max_path_nodes(r.u32()?)
            .heuristic_weight(r.f32()?)
            .snap_distance(r.f32()?);
        let options = PathOptions::new()
            .allow_steep(r.bool()?)
            .steep_penalty(r.f32()?)
            .steep_threshold(gwe_nav::SteepThreshold::new(r.f32()?, r.f32()?));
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
        if !r.is_empty() {
            return Err(SnapshotError::InvalidData(format!(
                "Alife section has {} trailing bytes",
                r.remaining()
            )));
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
            order_cursor,
            member_slots,
            member_generations,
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
            present,
            module,
            event_budget,
            tick_interval,
            command_budget,
        })
    }

    fn restore_parsed(&mut self, parsed: &ParsedSnapshot<'_>) -> Result<(), String> {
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
        let sim = self
            .decode_sim_section(section(SECTION_SIM, "Sim")?)
            .map_err(snap_err)?;
        let (counters, times, measured_ticks) =
            decode_counters(section(SECTION_COUNTERS, "Counters")?).map_err(snap_err)?;
        let nav = self
            .decode_nav_section(section(SECTION_NAV, "Nav")?)
            .map_err(snap_err)?;
        let alife = self
            .decode_alife_section(section(SECTION_ALIFE, "Alife")?)
            .map_err(snap_err)?;
        let lua = self
            .decode_lua_section(section(SECTION_LUA, "Lua")?)
            .map_err(snap_err)?;
        let logic_state = match parsed.section(SECTION_LOGIC) {
            Some(data) => Some(self.decode_logic_section(data).map_err(snap_err)?),
            None => None,
        };

        // Validate the remaining cross-field invariants before mutating self.
        if sim.hz != self.hz {
            return Err(format!(
                "snapshot tick rate mismatch inside Sim section: {} Hz vs world {} Hz",
                sim.hz, self.hz
            ));
        }
        if sim.dt.to_bits() != self.dt.to_bits() {
            return Err(format!(
                "snapshot step mismatch inside Sim section: dt {} vs world dt {}",
                sim.dt, self.dt
            ));
        }
        if let Some(existing) = self.lua.as_ref() {
            if lua.module != existing.module {
                return Err(format!(
                    "snapshot Lua module mismatch: snapshot is for module '{}', the world runs '{}'",
                    lua.module, existing.module
                ));
            }
        }
        let _ = (
            lua.event_budget,
            lua.tick_interval,
            lua.command_budget,
            alife.enabled,
            lua.present,
            nav.nav_loaded,
        );

        // ---- apply: ECS components, agent state, physics characters ----------
        for (i, rec) in sim.agents.iter().enumerate() {
            let agent = &mut self.agents[i];
            let entity = agent.entity;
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
            if rec.character != agent.character.0 {
                return Err(format!(
                    "cannot restore agent {i}: character id {} vs {}",
                    rec.character, agent.character.0
                ));
            }
            self.physics
                .set_character_state(agent.character, &rec.character_state)
                .map_err(|e| format!("cannot restore physics character {i}: {e}"))?;
        }
        // Refresh the dense position mirror right after the agent/ECS restore
        // loop: a later error in this function must not leave a stale mirror.
        self.pull_positions();
        // Propagate the re-positioned kinematic capsules into the query
        // broad-phase so the very next tick's ray casts / character moves see
        // the restored positions (the static trimesh is untouched).
        self.physics.step(self.dt);

        // ---- apply: brains (cursor, tiers, plans, world states) --------------
        self.set_brain_cursor(sim.brain_cursor as usize)?;
        for (i, rec) in sim.agents.iter().enumerate() {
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
            max_plans_per_tick: sim.budget_max as usize,
            time_budget_us: sim.budget_time_us,
            chunk: sim.budget_chunk as usize,
        });

        // ---- apply: tick, counters, nav policy --------------------------------
        self.tick = sim.tick;
        // Plan 57 T1/L2: the restored positions are a fresh motion baseline;
        // the epoch bump makes the presentation snap its interpolation pair
        // instead of interpolating across the load (F9).
        self.reset_motion_tracking();
        self.measured_ticks = measured_ticks;
        self.counters = counters;
        self.times = times;
        // ---- apply: real-combat state (optional `Combat` section, wave 12) ----
        // After the counters: the combat counters live in that section, not in `Counters`.
        self.restore_combat_section(parsed.section(combat::SECTION_COMBAT))?;
        // Optional `Shots` section (shot/bullet manager): absent in old snapshots.
        self.restore_shots_section(parsed.section(shots::SECTION_SHOTS))?;
        self.nav_budget = nav.nav_budget as usize;
        self.nav_budget_us = nav.nav_budget_us;
        self.nav_floor_tolerance = nav.nav_floor_tolerance;
        self.nav_pick_cheap = nav.nav_pick_cheap;
        self.nav_y_offset = nav.nav_y_offset;
        self.nav_limits = nav.limits;
        self.nav_options = nav.options;
        self.nav_ticket_next = nav.ticket_next.max(1);
        self.nav_graph_revision = nav.graph_revision;
        self.nav_tickets.clear();
        self.nav_tickets.extend_from_slice(&nav.tickets);
        self.nav_tickets_work.clear();
        self.nav_batch.clear();
        self.nav_ring.clear();

        // ---- apply: ALife counters and full offline world state --------------
        self.alife_rate = alife.alife_rate;
        if let Some(bridge) = self.alife.as_mut() {
            bridge.steps = alife.steps;
            bridge.step_ms_sum = alife.step_ms_sum;
            bridge.step_ms_max = alife.step_ms_max;
            bridge.online_squads_last = alife.online_squads_last;
            bridge.online_agents_last = alife.online_agents_last;
            bridge.orders_issued = alife.orders_issued;
            bridge.bound_agents = alife.bound_agents;
            bridge.orders_skipped = alife.orders_skipped;
            let state = alife.world.as_ref().ok_or_else(|| {
                "cannot restore ALife world state: Alife section has no state".to_owned()
            })?;
            bridge
                .world
                .import_state(state)
                .map_err(|e| format!("cannot restore ALife world state: {e}"))?;
            // The comparison markers of the previous step belong to the world
            // before the load: clear them so the first restored step does not
            // report fake arrivals / moves / job or online deltas.
            bridge.reset_step_markers();
            bridge.reset_review_counters();
        }
        // Plan 58 A1/A2: restore the member bindings and the squad order keys.
        self.alife_order_cursor = alife.order_cursor as usize;
        self.alife_member_slot = alife.member_slots;
        self.alife_member_generation = alife.member_generations;
        self.alife_squad_last_pos = alife.squad_last_pos;
        self.alife_squad_last_state = alife.squad_last_state;
        self.alife_squad_last_leader = alife.squad_last_leader;
        self.alife_slot_member.clear();
        self.alife_slot_member.resize(self.agents.len(), u32::MAX);
        for (member_id, &slot) in self.alife_member_slot.iter().enumerate() {
            if slot != u32::MAX && (slot as usize) < self.agents.len() {
                self.alife_slot_member[slot as usize] = member_id as u32;
            }
        }
        self.alife_members_scratch.clear();
        self.alife_occupied.clear();
        let squad_keys = self.alife_squad_last_pos.len();
        if self.alife_squad_bound_step.len() < squad_keys {
            self.alife_squad_bound_step.resize(squad_keys, 0);
        }

        // ---- apply: Lua bridge (re-opened fresh: VM state is not serialisable) -
        if let Some(existing) = self.lua.as_ref() {
            let module = existing.module.clone();
            let event_budget = existing.event_budget;
            let tick_interval = existing.tick_interval;
            let root = self
                .config_lua_root
                .clone()
                .unwrap_or_else(|| self.config_root.clone());
            let fresh = LuaBridge::open(&root, &module, event_budget, tick_interval, self.hz)
                .map_err(|e| format!("cannot reopen Lua module '{module}': {e}"))?;
            self.lua = Some(fresh);
        }

        // ---- apply: script store (`Script` section, optional) -----------------
        if let Some(data) = parsed.section(SECTION_SCRIPT) {
            if let Some(lua) = self.lua.as_ref() {
                lua.script_store
                    .restore(data)
                    .map_err(|e| format!("cannot restore script store: {e}"))?;
            }
        }
        // ---- apply: scheme/selector logic state (optional `Logic` section, wave 18A) ----
        if let Some((runtimes, scheme_eval, scheme_switches, scheme_arrivals)) = logic_state {
            self.scheme_rt = runtimes;
            self.counters.scheme_eval = scheme_eval;
            self.counters.scheme_switches = scheme_switches;
            self.counters.scheme_arrivals = scheme_arrivals;
        }
        // Transient per-tick buffers never survive a tick boundary.
        // The dense position mirror is re-primed from the restored ECS components.
        self.pull_positions();
        self.requests.clear();
        self.pick_candidates.clear();
        self.nav_queries.clear();
        self.nav_node_queries.clear();
        self.nav_fastfail.clear();
        self.nav_tickets_work.clear();
        self.nav_batch.clear();
        self.nav_ring.clear();
        self.goal_events.clear();
        self.alife_online.clear();
        self.alife_members_scratch.clear();
        // Scheme logic state is restored from the optional `Logic` section below when
        // present; the transient buffers are always reset.
        self.scheme_events.clear();
        self.lua_rules.clear();
        self.lua_selector_names.clear();
        self.lua_selector_cache.clear();
        self.lua_rules_version = 0;
        self.logic_published_tick = u64::MAX;
        Ok(())
    }

    /// Forces the internal GOAP plan cursor of [`BrainSet`] to `target`.
    ///
    /// `BrainSet` keeps its round-robin `cursor` private with no setter, so the
    /// cursor is restored through the public planning API: with every brain
    /// dirty, holding the same dummy goal and `max_plans_per_tick = delta`, one
    /// `plan_tick` advances the cursor by `delta (mod n)`. `delta` is chosen so
    /// the result equals `target`; the restored brains overwrite the dummy
    /// state right afterwards.
    fn set_brain_cursor(&mut self, target: usize) -> Result<(), String> {
        let n = self.brains.len();
        if n <= 1 {
            return if target == 0 {
                Ok(())
            } else {
                Err(format!(
                    "snapshot brain cursor {target} is out of range for {n} agents"
                ))
            };
        }
        if target >= n {
            return Err(format!(
                "snapshot brain cursor {target} is out of range for {n} agents"
            ));
        }
        let current = probe_brain_cursor(&self.brains)?;
        let delta = (target + n - current) % n;
        if delta == 0 {
            return Ok(());
        }
        for i in 0..n {
            let _ = self.brains.set_tier(i, Tier::Full);
        }
        let mut domain = gwe_goap::Domain::new();
        let goal = domain.add_goal(gwe_goap::GoalDef::new("snapshot_cursor_restore"));
        self.brains.set_plan_budget(PlanBudget {
            max_plans_per_tick: delta,
            time_budget_us: 0,
            chunk: 1,
        });
        for brain in self.brains.brains_mut().iter_mut() {
            brain.goal = Some(goal);
            brain.plan.clear();
            brain.step = 0;
            brain.dirty = true;
        }
        let limits = gwe_goap::PlanLimits::default();
        let _ = self.brains.plan_tick(&domain, &limits, 0);
        let reached = probe_brain_cursor(&self.brains)?;
        if reached != target {
            return Err(format!(
                "internal error: brain cursor restore reached {reached}, expected {target}"
            ));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gwe_lua_api::ScriptScalar;
    const ROOT: &str = r"D:\Games\GlobalWarRust";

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
        assert_eq!(parsed.section_count(), 7);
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
        assert_eq!(ids, vec![1, 2, 3, 4, 5, 6, 7]);
        // 8 fixed fields in the Sim prefix; header is 40+4+4+4 bytes = 52 + strings.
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
        assert!(store.bind_entity(9, gwe_core::EntityId::new(33)));

        let bytes = a.save_snapshot().expect("save_snapshot");
        let parsed = container::parse_container(&bytes).expect("parse");
        assert!(parsed.section(SECTION_SCRIPT).is_some(), "Script section 9");

        let b = WorldSim::from_snapshot(&config, &bytes).expect("from_snapshot");
        let restored = &b.lua().expect("lua bridge").script_store;
        assert_eq!(
            restored.get_field(9, "active_scheme"),
            Some(ScriptScalar::Str("walker".into()))
        );
        assert_eq!(restored.get_field(9, "enemy_id"), Some(ScriptScalar::Int(77)));
        assert_eq!(restored.get_field(9, "meet.gtfo"), Some(ScriptScalar::Bool(true)));
        assert_eq!(restored.lock().entity_of(9), Some(gwe_core::EntityId::new(33)));
        // The Lua VM is reopened fresh: the module `on_load` re-creates its Lua
        // records (enemy_id 77) and the Rust mirror is restored from the
        // snapshot (77); Lua record tables themselves are not serialised.
        let value = b
            .lua()
            .unwrap()
            .eval("return tostring(db.storage[9].enemy_id) .. '/' .. tostring(gwe.script.field_get(9, 'enemy_id'))")
            .expect("eval");
        assert_eq!(value.as_str(), Some("77/77"));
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
}
